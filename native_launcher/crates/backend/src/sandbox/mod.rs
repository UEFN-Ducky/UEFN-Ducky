//! Sandbox (`backend/sandbox/`): a private workspace per chat where an agent builds, runs
//! and studies programs without touching the person's projects or their real profile.
//!
//! Layout under `<data>/sandboxes/<chat id>/`: `work`, `downloads`, `logs`, `home`,
//! `appdata/Local`, `appdata/Roaming`, `temp` and `manifest.json`. The refusals
//! ([`policy`]) come before anything runs; the Allow card is asked in the agent's chat
//! before a call reaches here.
//!
//! [`call`] checks a call's name and chat, then [`dispatch`] routes it to its handler.
//! [`methods`] is this area's part of the route table; [`routes`] adds the test-only probe
//! (`/__rs/sandbox/<what>`).

pub mod actions;
pub mod apparmor;
pub mod backup;
pub mod builds;
pub mod capture;
pub mod changes;
pub mod check;
pub mod cleanup;
pub mod compose_preview;
pub mod containers;
pub mod dispatch;
pub mod events;
pub mod fetch;
pub mod gitops;
pub mod http;
pub mod image_archive;
pub mod inspect;
pub mod inventory;
pub mod keep;
pub mod kube_check;
pub mod launchers;
pub mod local_servers;
pub mod logs;
pub mod mcp;
pub mod network_view;
pub mod operations;
pub mod overview;
pub mod panel;
pub mod paths;
pub mod policy;
pub mod programs;
pub mod project_lifecycle;
pub mod project_services;
pub mod registry;
pub mod relay;
pub mod resource_control;
pub mod resources;
pub mod rows;
pub mod rules;
pub mod runtimes;
pub mod services;
pub mod settings;
pub mod stack_check;
pub mod stats;
pub mod stats_tool;
pub mod storage;
pub mod teardown;
pub mod tools;
pub mod vm;
pub mod volumes;
pub mod walls;
pub mod watchdog;
pub mod wsl;

// One file per feature: `tab` answers the panel, `agent` an agent's tool.
pub mod all_logs;
pub mod autostart;
pub mod backup_schedule;
pub mod bake;
pub mod base_update;
pub mod build_checks;
pub mod build_insight;
pub mod certs;
pub mod cleanup_schedule;
pub mod cli;
pub mod cluster_options;
pub mod compose_kube;
pub mod compose_watch;
pub mod container_life;
pub mod copy_in;
pub mod debug_shell;
pub mod devcontainer;
pub mod devices;
pub mod emulation;
pub mod engine_door;
pub mod env_store;
pub mod extra_folders;
pub mod extras;
pub mod file_edit;
pub mod file_sync;
pub mod git_identity;
pub mod gpu;
pub mod health_watch;
pub mod helm_view;
pub mod hub_search;
pub mod image_detail;
pub mod init_project;
pub mod key_gate;
pub mod kit;
pub mod label;
pub mod mirrors;
pub mod models;
pub mod names;
pub mod net_log;
pub mod net_rules;
pub mod notices;
pub mod own_distro;
pub mod own_machine;
pub mod place;
pub mod platform_notice;
pub mod proxy;
pub mod publish;
pub mod reset;
pub mod run_files;
pub mod run_line;
pub mod run_options;
pub mod sbom;
pub mod scan;
pub mod signatures;
pub mod slow_vm;
pub mod ssh_door;
pub mod stack_jobs;
mod sweep;
pub mod tab;
pub mod templates;
pub mod terms;
pub mod vm_disk;
pub mod vm_move;
pub mod volume_tools;
pub mod waiting; // an agent's next program waits for room in the memory budget

// Parts of this module itself: their items are named through it.
mod clearing;
mod row_jobs;
mod runs;

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use axum::extract::Path as UrlPath;
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{json, Map, Value};

use crate::api::{Api, Method, Reach};
use crate::terminals::manager::MANAGER;

pub(crate) use clearing::*;
pub(crate) use row_jobs::*;
pub use runs::*;
pub use sweep::start_sweeper;
pub(crate) use sweep::{disk, prune};

type Fields = Map<String, Value>;

const SIZE_TTL: Duration = Duration::from_secs(30);
const HTTP_MAX: usize = 200_000;
const OUTPUT_PAGE: usize = 20_000;
const MAX_BACKGROUND_RUNS: usize = 50;
/// Background runs still going, per chat and in all (apps: `programs.rs`' 8 and 24).
const MAX_RUNNING_PER_CHAT: usize = 8;
const MAX_RUNNING_ALL: usize = 24;
const DEFAULT_MEMORY_MB: f64 = 4096.0;
const CALLS: [&str; 17] = ["open", "run", "launch", "look", "stop", "clear", "http", "status", "fetch", "clone", "worktree", "setup", "mcp", "relaunch", "output", "ports", "allow_local"];

fn locked<T>(lock: &Mutex<T>) -> MutexGuard<'_, T> {
    lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

async fn blocking<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> Result<T, String> {
    tokio::task::spawn_blocking(work).await.map_err(|error| error.to_string())
}

fn fail(error: impl Into<String>) -> Value {
    json!({"ok": false, "error": error.into()})
}

/// `str(args[name] or "")`.
fn text(args: &Fields, name: &str) -> String {
    match args.get(name) {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    }
}

fn number(args: &Fields, name: &str, default: f64) -> f64 {
    match args.get(name) {
        Some(Value::String(text)) => text.trim().parse().unwrap_or(default),
        Some(value) => value.as_f64().unwrap_or(default),
        None => default,
    }
}

fn strings(value: Option<&Value>) -> Vec<String> {
    value.and_then(Value::as_array).into_iter().flatten().map(|item| item.as_str().map_or_else(|| item.to_string(), str::to_string)).collect()
}

fn mb(bytes: u64) -> f64 {
    ((bytes as f64 / (1024.0 * 1024.0)) * 10.0).round() / 10.0
}

static SIZES: LazyLock<Mutex<HashMap<String, (Instant, u64)>>> = LazyLock::new(Mutex::default);

/// The sandbox's size, measured at most every 30 s. Call from `spawn_blocking`.
fn size_of(conv_id: &str) -> u64 {
    if let Some((at, size)) = locked(&SIZES).get(conv_id) {
        if at.elapsed() < SIZE_TTL {
            return *size;
        }
    }
    let size = if paths::exists(conv_id) { paths::sandbox_dir(conv_id, false).map_or(0, |dir| paths::dir_size(&dir, 200_000)) } else { 0 };
    let mut sizes = locked(&SIZES);
    sizes.insert(conv_id.to_string(), (Instant::now(), size));
    if sizes.len() > 500 {
        if let Some(oldest) = sizes.iter().min_by_key(|(_, (at, _))| *at).map(|(id, _)| id.clone()) {
            sizes.remove(&oldest);
        }
    }
    size
}

fn forget_size(conv_id: &str) {
    locked(&SIZES).remove(conv_id);
}

/// The page's port (`panel_bind.panel_port`), one below the listener's.
/// ponytail: the same rule as `api/project_files/disk.rs`'s private `panel_port`.
#[allow(clippy::disallowed_methods)] // called in spawn_blocking
fn panel_port() -> i64 {
    let pinned = std::env::var("UEFN_DUCKY_PANEL_PORT").ok().and_then(|port| port.trim().parse::<i64>().ok()).filter(|port| *port != 0);
    let saved = || {
        let file: Value = std::fs::read(crate::app_data_dir().join("panel_port.json")).ok().and_then(|bytes| serde_json::from_slice(&bytes).ok())?;
        file["port"].as_i64().filter(|port| (1026..65535).contains(port))
    };
    pinned.or_else(saved).unwrap_or(4200) - 1
}

/// `build_chat_attachment_url`.
/// Signed (`known::signed_path`) so the window's `<img>` opens it where it can't send the
/// secret header; no secret file yet: the plain path.
pub(crate) fn attachment_url(conv_id: &str, picture: &str) -> String {
    attachment_url_with(panel_port(), conv_id, picture, crate::local_secret().as_deref())
}

fn attachment_url_with(port: i64, conv_id: &str, picture: &str, secret: Option<&str>) -> String {
    // The file's name after either separator, on every OS: `picture` can come from a stored
    // record, and `Path::file_name` on Linux and macOS keeps a whole `C:\box\shot.png`.
    let name = picture.trim_end_matches(['/', '\\']).rsplit(['/', '\\']).next().filter(|name| !matches!(*name, "." | "..")).unwrap_or_default();
    let file = format!("{conv_id}/{name}");
    // No chat: today's `/chat-attachments//<name>`, unsigned; two callers rewrite that text.
    let path = if conv_id.is_empty() { format!("/chat-attachments/{file}") } else { crate::sources::known::signed_path_with(secret, "chat-attachments", &file, &file) };
    format!("http://127.0.0.1:{port}{path}")
}

async fn rows(progs: &[Arc<programs::Program>]) -> Vec<Value> {
    if progs.is_empty() {
        return Vec::new();
    }
    let (procs, listening) = blocking(table_and_ports(progs.to_vec())).await.unwrap_or_default();
    progs.iter().map(|prog| prog.row(Some((&procs, &listening)))).collect()
}

/// The process table and the listening ports of `progs`' trees, for `blocking`.
fn table_and_ports(progs: Vec<Arc<programs::Program>>) -> impl FnOnce() -> (crate::proc::Table, BTreeMap<i64, Vec<u16>>) + Send + 'static {
    move || {
        let procs = crate::proc::table();
        let pids: Vec<i64> = progs.iter().flat_map(|prog| prog.tree(&procs)).collect();
        let listening = programs::listening(&pids);
        (procs, listening)
    }
}

// ── what an agent calls ─────────────────────────────────────────────────────

/// `sandbox_open` in `project`: a sandbox that is new starts from its project's default template
/// (`template` in the answer says how that went; one that can't be used leaves it empty).
async fn open_for(conv_id: &str, project: &str) -> Result<Value, String> {
    let (cid, project) = (conv_id.to_string(), project.to_string());
    let wanted = blocking(move || if paths::exists(&cid) { None } else { templates::for_open(&templates::Store::this_ducky(), &cid, &project, "") }).await?;
    let used = match wanted {
        Some(name) => Some(templates::use_in(conv_id, &name, false).await),
        None => None,
    };
    let mut out = open_sandbox(conv_id).await?;
    if let Some(used) = used {
        out["template"] = used;
    }
    Ok(out)
}

async fn open_sandbox(conv_id: &str) -> Result<Value, String> {
    let cid = conv_id.to_string();
    let mut out = blocking(move || {
        let sandbox = paths::sandbox_dir(&cid, true)?;
        let size = size_of(&cid);
        let env = paths::sandbox_env(&sandbox, &Map::new());
        let profile: Map<String, Value> = ["USERPROFILE", "APPDATA", "LOCALAPPDATA", "TEMP"].iter().map(|key| (key.to_string(), json!(env[*key]))).collect();
        Ok::<_, String>(with_images(&cid, json!({
            "ok": true, "path": sandbox.to_string_lossy(), "work": sandbox.join("work").to_string_lossy(),
            "downloads": sandbox.join("downloads").to_string_lossy(), "profile": profile, "size_mb": mb(size),
            "size_warning": size > paths::SIZE_WARN_BYTES, "runtimes": runtimes::installed(), "programs": [],
            "manifest": paths::summary(&sandbox, 10),
        })))
    })
    .await??;
    programs::reap().await;
    out["programs"] = programs::of(conv_id).iter().map(|prog| prog.row(None)).collect();
    // This sandbox's level: the PC's, or the VM for a sandbox set to a Linux box (OS11).
    let cid = conv_id.to_string();
    let (level, os) = blocking(move || (walls::level::level_for(&cid), walls::level::chosen_os(&cid))).await?;
    out["os"] = json!(os);
    out = with_walls(out, &level);
    match box_at_open(&level, &os) {
        // VM walls (S6.4): the chat's box runs from open on (wakes the machine; status never does).
        BoxAtOpen::Start => {
            let (cid, dir) = (conv_id.to_string(), PathBuf::from(crate::store::pyjson::pystr(&out["path"])));
            out["walls"] = json!("vm");
            match blocking(move || vm::start_box(&cid, &dir)).await? {
                Ok(vm::guest::BoxReady::Ready(_)) => {
                    out["box"] = json!("ready");
                    if let Some(remade) = vm::guest::take_remade(conv_id) {
                        add_hint(&mut out, remade);
                    }
                }
                Ok(vm::guest::BoxReady::SettingUp) => out["box"] = json!("setting_up"),
                Err(error) => out["box_error"] = json!(error),
            }
        }
        BoxAtOpen::Refused(fix) => out["box_error"] = json!(fix),
        BoxAtOpen::Nothing => {}
    }
    // Beside the answer: the caps level may ask a running machine once.
    let cid = conv_id.to_string();
    tokio::task::spawn_blocking(move || crate::api::usage_events::sandbox_walls(&cid, &level, vm::caps_level(&vm::machine_of(&cid))));
    Ok(out)
}

/// A run whose walls did not start is counted by its reason's one word.
fn count_walls(result: &Value) {
    let said = ["output_tail", "output", "error"].iter().filter_map(|key| result[*key].as_str()).find(|said| said.contains("sandbox walls:"));
    crate::api::usage_events::walls_failed(result["exit_code"].as_i64(), said.unwrap_or_default());
}

/// Where `sandbox_setup` installs a runtime for a sandbox at its level.
#[derive(Debug, PartialEq, Eq)]
enum SetupAt {
    /// Inside its Linux box (`vm::setup_in_box`).
    Box,
    /// No walls for it: the fix, nothing downloaded.
    Refused(String),
    /// A portable runtime on the PC, as before.
    Pc,
}

fn setup_at(level: &walls::level::Level) -> SetupAt {
    match level {
        walls::level::Level::Vm => SetupAt::Box,
        walls::level::Level::Missing(fix) => SetupAt::Refused(fix.clone()),
        _ => SetupAt::Pc,
    }
}

/// The publisher's terms the person has to agree to before `runtime` is downloaded for this
/// chat's sandbox. None: nothing to ask, or nothing to download.
pub(crate) async fn setup_terms(conv_id: &str, runtime: &str) -> Option<&'static terms::Terms> {
    let (cid, name) = (conv_id.to_string(), runtime.to_string());
    let due = blocking(move || {
        if setup_at(&walls::level::level_for(&cid)) != SetupAt::Pc {
            return None;
        }
        let sandbox = paths::sandbox_dir(&cid, false).ok();
        runtimes::languages::terms_due(sandbox.as_deref(), &name)
    });
    due.await.ok().flatten()
}

/// What `open` does with a sandbox's box.
#[derive(Debug, PartialEq, Eq)]
enum BoxAtOpen {
    Start,
    /// A sandbox set to a Linux box on a PC that can't run one: the fix, nothing started.
    Refused(String),
    Nothing,
}

/// `level` is [`walls::level::level_for`]'s, `os` the sandbox's chosen OS (`""` = this PC's).
fn box_at_open(level: &walls::level::Level, os: &str) -> BoxAtOpen {
    match level {
        walls::level::Level::Vm => BoxAtOpen::Start,
        walls::level::Level::Missing(fix) if !os.is_empty() => BoxAtOpen::Refused(fix.clone()),
        _ => BoxAtOpen::Nothing,
    }
}

/// The line a run sends: a new shell already starts in work/; a reused one goes back there, in
/// a Linux box by the box's path. The host's path there failed every reused box run (`bash:
/// cd: C:/ProgramData/.../work: No such file or directory`, S9.9 CI r13 vm-fallback-x64).
fn start_line(reused: bool, in_box: bool, shell: &str, started_in: &str, command: &str) -> String {
    match (reused, in_box) {
        (false, _) => command.to_string(),
        (true, true) => vm::shell::from_work_in_box(command),
        (true, false) => from_work(shell, started_in, command),
    }
}

/// Every sandbox run starts in work/: a reused shell is still wherever the last command cd'd.
fn from_work(shell: &str, work: &str, command: &str) -> String {
    if crate::terminals::shells::shell_label(shell) == "powershell" {
        return format!("Set-Location -LiteralPath '{}'; {command}", work.replace('\'', "''"));
    }
    format!("cd -- {} && {command}", crate::terminals::session::sh_quote(&work.replace('\\', "/")))
}

struct Background {
    conv_id: String,
    started: Instant,
    result: Option<Value>,
    output_full: String,
    /// Pre-chosen container name when this background run is an image run (`image-N`).
    container: Option<String>,
}

/// Background sandbox runs by terminal session, oldest first.
static BACKGROUND: LazyLock<Mutex<Vec<(String, Background)>>> = LazyLock::new(Mutex::default);

/// Why a new background run of `conv_id` must wait, or "": too many are still going. Only
/// finished runs are ever dropped from [`BACKGROUND`], so without this it grew with each one.
fn background_full(conv_id: &str) -> String {
    let runs = locked(&BACKGROUND);
    let running: Vec<&Background> = runs.iter().map(|(_, run)| run).filter(|run| run.result.is_none()).collect();
    let mine = running.iter().filter(|run| run.conv_id == conv_id).count();
    if mine >= MAX_RUNNING_PER_CHAT {
        return format!("This chat already has {mine} background sandbox runs going (the most is {MAX_RUNNING_PER_CHAT}). Read one with sandbox_output or stop one with sandbox_stop first.");
    }
    if running.len() >= MAX_RUNNING_ALL {
        return format!("{} background sandbox runs are going across all chats (the most is {MAX_RUNNING_ALL}). Wait for one to end, or stop one with sandbox_stop.", running.len());
    }
    String::new()
}

/// A background run of `conv_id` (`None`: of any chat) goes on, or waits for its turn.
fn runs_now(conv_id: Option<&str>) -> bool {
    locked(&BACKGROUND).iter().any(|(_, run)| run.result.is_none() && conv_id.is_none_or(|conv| run.conv_id == conv))
}

/// The run's whole kept output, between its begin and done markers.
fn live_output(session_id: &str) -> String {
    let Some(session) = MANAGER.get(session_id) else { return String::new() };
    let mut text = crate::terminals::output::plain_terminal_text(&session.tail(512 * 1024));
    let tag = session.run_tag();
    if !tag.is_empty() {
        let begin = format!("__DUCKY_BEGIN_{tag}__");
        if let Some(at) = text.rfind(&begin) {
            text = text[at + begin.len()..].to_string();
        }
        if let Some(at) = text.find(&format!("__DUCKY_DONE_{tag}__")) {
            text.truncate(at);
        }
    }
    text.trim_matches('\n').to_string()
}

/// A timed-out run's leftovers stopped, so its terminal is free again (`_stop_leftovers`).
async fn stop_leftovers(session_id: &str, mut result: Value) -> Value {
    if result["error"] != "command timed out" {
        return result;
    }
    let Some(session) = MANAGER.get(session_id) else { return result };
    let stopped = blocking(move || session.stop_left_running()).await.unwrap_or_default();
    if !stopped.is_empty() {
        result["hint"] = json!(format!(
            "It timed out, so what it left running ({stopped}) was stopped. Its output is above. For a program that may not exit by itself \
             (a headless browser), run it as `timeout 60 <command>`; for one that keeps running (a server), use sandbox_launch."
        ));
        result["stopped"] = json!(stopped);
    }
    result
}

/// The login hint (S3.10) when a walled git command failed to sign in; before the loopback hint.
fn add_login_hint(answer: &mut Value) {
    let hint = policy::login_hint(&said(answer));
    if !hint.is_empty() {
        add_hint(answer, hint);
    }
}

/// The certificate hint when a walled tool on a Mac failed checking one (the keychain's trust
/// service is closed inside the walls); after the login hint.
fn add_trust_hint(answer: &mut Value) {
    add_trust_hint_on(cfg!(target_os = "macos"), answer);
}

fn add_trust_hint_on(mac: bool, answer: &mut Value) {
    let text = said(answer);
    for hint in [walls::macos::trust_hint(mac, &text), walls::macos::chromium_hint(mac, &text)] {
        if !hint.is_empty() {
            add_hint(answer, hint);
        }
    }
}

/// What to use instead of the PC's Chrome or Edge when a run with one failed inside Windows'
/// native walls (its `command`, its output or what it left running names the browser).
fn add_browser_hint(native_windows: bool, command: &str, answer: &mut Value) {
    let failed = answer["ok"] == false || answer["exit_code"].as_i64().is_some_and(|code| code != 0);
    let text = format!("{command}\n{}\n{}", said(answer), answer["stopped"].as_str().unwrap_or_default());
    let hint = walls::windows::browser_hint(native_windows, failed, &text);
    if !hint.is_empty() {
        add_hint(answer, hint);
    }
}

/// The walls' hint ([`walls::denials::HINT`]) for a failed run inside Windows' native walls
/// whose output says access was denied: run again with `trace=true` and the answer names
/// what the walls blocked. Only there, since a trace elsewhere can't tell; never on a traced
/// run; once (`add_hint` keeps it from repeating).
fn add_denied_hint(walled: bool, trace: bool, answer: &mut Value) {
    // A terminal answer that worked may carry no exit code: `ok` says it ended well.
    let exit_code = answer["exit_code"].as_i64().and_then(|code| i32::try_from(code).ok()).or((answer["ok"] == true).then_some(0));
    if let Some(hint) = walls::denials::hint(walled, trace, exit_code, &said(answer)) {
        add_hint(answer, hint);
    }
}

/// Why Ducky's watchdog stopped what a terminal run started (the apps budget, S8.32), once:
/// otherwise the answer says only "exit code 143".
fn add_watchdog_reason(conv_id: &str, session: &str, answer: &mut Value) {
    if let Some(why) = watchdog::reason(&format!("{conv_id}/terminal-{session}")) {
        add_hint(answer, &why);
    }
}

/// What a run's answer says: its output (`output_tail` from a terminal run, `output`
/// elsewhere) and its error.
fn said(answer: &Value) -> String {
    ["output", "output_tail", "error"].iter().map(|key| crate::store::pyjson::pystr(&answer[*key])).collect::<Vec<_>>().join("\n")
}

/// `hint` added to an answer after any hint already there (a login hint stays first).
fn add_hint(answer: &mut Value, hint: &str) {
    let had = answer["hint"].as_str().unwrap_or_default().to_string();
    answer["hint"] = json!(if had.is_empty() { hint.to_string() } else if had.contains(hint) { had } else { format!("{had} {hint}") });
}

/// The loopback hint (S3.13b) for a walled command's answer, from its output and error.
/// Text only: it never switches local servers on and never raises an Allow card.
fn loopback_hint(conv_id: &str, answer: &mut Value) {
    loopback_hint_with(conv_id, answer, local_servers::hint);
}

fn loopback_hint_with(conv_id: &str, answer: &mut Value, hint: fn(&str, &str) -> Option<&'static str>) {
    let text = format!("{}\n{}", crate::store::pyjson::pystr(&answer["output"]), crate::store::pyjson::pystr(&answer["error"]));
    if let Some(found) = hint(conv_id, &text) {
        add_hint(answer, found);
    }
}

/// `local_servers::env_fixes()` for a walled command or launch on Windows native walls.
fn env_fixes_for(conv_id: &str, given: &mut Map<String, Value>) {
    if cfg!(windows) && matches!(relay::walls_of(conv_id), Ok(relay::Walls::Native { .. })) {
        add_env_fixes(given, local_servers::env_fixes());
    }
}

/// Each fix the caller didn't set itself (Windows names: case doesn't matter).
fn add_env_fixes(given: &mut Map<String, Value>, fixes: &[(&str, &str)]) {
    for (key, value) in fixes {
        if !given.keys().any(|own| own.eq_ignore_ascii_case(key)) {
            given.insert((*key).to_string(), json!(value));
        }
    }
}

/// Git's variables for this chat's runs.
pub(crate) async fn git_vars(conv_id: &str) -> Vec<(String, String)> {
    git_identity::for_run(conv_id).await
}

/// What the person saved for this chat's programs, added to what a start brings itself (which
/// wins): its variables, its keys and Git's name. Answers a sentence for each key the program
/// goes without. Blocks (files, the credential store, the walls' level).
pub(crate) fn add_saved(conv_id: &str, given: &mut Map<String, Value>, git: Vec<(String, String)>) -> Vec<String> {
    env_store::add_to(given, env_store::for_run(conv_id, ""));
    let keys = key_gate::for_run(conv_id);
    env_store::add_to(given, keys.env);
    env_store::add_to(given, git);
    keys.notes
}

/// At a run's end: what its new commits hold that runs by itself on the PC, and that they are
/// unsigned where the repo wants signatures. Each is said once.
async fn work_hints(conv_id: &str) -> Vec<String> {
    [run_files::hint(conv_id).await, git_identity::hint(conv_id).await].into_iter().flatten().collect()
}

/// `_took`.
fn took(secs: f64) -> String {
    let secs = secs.round() as i64;
    if secs >= 60 { format!("{} m {} s", secs / 60, secs % 60) } else { format!("{secs} s") }
}

/// A `sandbox_launch` file goes only where the walls let the program write itself (`work`,
/// `downloads`, `home`, `appdata`, `temp`): never `logs/` (the helper's pid files) or the
/// sandbox root (`manifest.json`, `worktrees.json`, `.last_used`), which Ducky trusts.
fn launch_file_allowed(box_dir: &Path, target: &Path) -> bool {
    paths::SUBDIRS.iter().filter(|sub| **sub != "logs").any(|sub| {
        let folder = box_dir.join(sub);
        paths::is_inside(target, &folder) && paths::norm(target) != paths::norm(&folder)
    })
}

/// Start an app or server with the sandbox's environment and free ports.
#[allow(clippy::too_many_arguments)]
async fn launch(conv_id: &str, program: &str, args: Vec<String>, cwd: &str, name: &str, ports: Vec<String>, env: Map<String, Value>, files: Map<String, Value>, memory_mb: i64) -> Result<Value, String> {
    let mut argv = vec![program.to_string()];
    argv.extend(args.iter().cloned());
    let why = policy::refusal(&argv.iter().map(|arg| crate::terminals::session::sh_quote(arg)).collect::<Vec<_>>().join(" "));
    if !why.is_empty() {
        return Ok(fail(why));
    }
    let cid = conv_id.to_string();
    let sandbox = blocking(move || paths::sandbox_dir(&cid, true)).await??;
    programs::reap().await;
    let (mine, all) = (programs::of(conv_id).len(), programs::all().len());
    if mine >= programs::MAX_PROGRAMS_PER_CHAT || all >= programs::MAX_PROGRAMS {
        return Ok(fail(format!("Too many sandbox programs running ({mine} here, {all} in all). Stop some with sandbox_stop first.")));
    }
    let launched = program.to_string();
    let (cid, program, cwd, name, box_dir) = (conv_id.to_string(), program.to_string(), cwd.to_string(), name.to_string(), sandbox.clone());
    let git = git_vars(conv_id).await;
    let started = blocking(move || -> Result<Result<(Arc<programs::Program>, Vec<String>), Value>, String> {
        let mut workdir = if cwd.is_empty() { box_dir.join("work") } else { PathBuf::from(&cwd) };
        if !workdir.is_absolute() {
            // Relative to the work folder ("app"), or to the sandbox itself ("work/app", "downloads/x").
            let rel = workdir.clone();
            workdir = box_dir.join("work").join(&rel);
            if !workdir.is_dir() && box_dir.join(&rel).is_dir() {
                workdir = box_dir.join(&rel);
            }
        }
        if !paths::is_sandbox_path(&workdir, &cid) || !workdir.is_dir() {
            return Ok(Err(fail(format!("cwd must be a folder inside this chat's sandbox: {}", workdir.to_string_lossy()))));
        }
        let exe = PathBuf::from(&program);
        if exe.is_absolute() || program.contains(std::path::MAIN_SEPARATOR) || program.contains('/') {
            let exe = if exe.is_absolute() { exe } else { workdir.join(exe) };
            if !exe.exists() {
                return Ok(Err(fail(format!("No such program: {}", exe.to_string_lossy()))));
            }
            argv[0] = exe.to_string_lossy().into_owned();
        }
        for (rel, content) in &files {
            let target = box_dir.join(rel);
            if !paths::is_sandbox_path(&target, &cid) || !launch_file_allowed(&box_dir, &target) {
                return Ok(Err(fail(format!("files go in the sandbox's work, downloads, home, appdata or temp folder: {rel}"))));
            }
            if let Some(folder) = target.parent() {
                std::fs::create_dir_all(folder).map_err(|error| error.to_string())?;
            }
            #[allow(clippy::disallowed_methods)] // inside spawn_blocking
            std::fs::write(&target, content.as_str().map_or_else(|| content.to_string(), str::to_string)).map_err(|error| error.to_string())?;
        }
        let port_map: Map<String, Value> = ports.iter().filter(|var| !var.trim().is_empty()).map(|var| (var.clone(), json!(paths::free_port()))).collect();
        let mut given = env.clone();
        for (key, port) in &port_map {
            given.insert(key.clone(), json!(port.to_string()));
        }
        env_fixes_for(&cid, &mut given);
        // Filled before the saved ones go in: an argument is recorded and shown, a key never is.
        for arg in argv.iter_mut().skip(1) {
            *arg = fill(arg, &given);
        }
        let notes = add_saved(&cid, &mut given, git);
        let run_env: BTreeMap<String, String> = paths::sandbox_env(&box_dir, &given);
        if !Path::new(&argv[0]).is_absolute() {
            // A bare name is looked up on the sandbox's PATH, not Ducky's own.
            let path = run_env.get("PATH").cloned().unwrap_or_default();
            match crate::terminals::shells::which_in(&argv[0], std::ffi::OsStr::new(&path)) {
                Some(found) => argv[0] = found.to_string_lossy().into_owned(),
                None => return Ok(Err(fail(format!("{program} isn't on the sandbox's PATH (sandbox_setup a runtime, or pass a path).")))),
            }
        }
        let shown = if name.is_empty() { Path::new(&argv[0]).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default() } else { name };
        let log_name = format!("{}.log", (paths::now() * 1000.0) as i64);
        let log = box_dir.join("logs").join(&log_name);
        let prog = match programs::start(&cid, &shown, argv.clone(), &workdir, &run_env, log, port_map.clone(), programs::memory_cap(memory_mb)) {
            Ok(prog) => prog,
            Err(error) => return Ok(Err(fail(format!("Could not start {program}: {error}")))),
        };
        // program/args/cwd/env too: the Apps menu runs it again later from this record.
        paths::record(
            &box_dir,
            "launch",
            json!({"pid": prog.pid, "name": shown, "log": log_name, "command": argv, "ports": port_map, "program": program, "args": args, "cwd": workdir.to_string_lossy(), "env": env}),
        );
        paths::touch(&box_dir);
        Ok(Ok((prog, notes)))
    })
    .await??;
    let (prog, notes) = match started {
        Ok(started) => started,
        Err(refused) => return Ok(refused),
    };
    tokio::time::sleep(Duration::from_secs(1)).await;
    let alive = prog.alive();
    let log = prog.log.clone();
    let tail = blocking(move || programs::read_tail(&log, 1500)).await.unwrap_or_default();
    let mut out = json!({"ok": alive, "pid": prog.pid, "name": prog.name, "ports": prog.ports, "log": prog.log.to_string_lossy(), "output": tail});
    if alive {
        let closed = matches!(relay::walls_of(conv_id), Ok(relay::Walls::Native { loopback_open: false }));
        out["next"] = json!(if cfg!(windows) && closed { NEXT_CLOSED } else { NEXT_OPEN });
    } else {
        let code = prog.exit_code();
        let tail_text = out["output"].as_str().unwrap_or_default().to_string();
        let oom = tail_text.to_ascii_lowercase().contains("memory allocation");
        programs::reap().await;
        if oom {
            let cid = conv_id.to_string();
            let pname = prog.name.clone();
            let ppid = prog.pid;
            let _ = blocking(move || {
                if let Ok(dir) = paths::sandbox_dir(&cid, false) {
                    paths::record(&dir, "stopped", json!({"pid": ppid, "name": pname, "reason": "memory cap"}));
                }
            })
            .await;
            out["error"] = json!(format!("{} Hit its memory cap.", exited_at_once(&prog.name, code, &tail_text)));
        } else {
            // Stopped by Ducky's own watchdog (no memory cgroup on this PC): its reason, not
            // "ended with no exit code and wrote nothing".
            let stopped = watchdog::reason(&format!("{conv_id}/{}", prog.name));
            out["error"] = json!(match stopped {
                Some(why) => format!("{} {why}", exited_at_once(&prog.name, code, &tail_text)),
                None => exited_at_once(&prog.name, code, &tail_text),
            });
        }
        let native = cfg!(windows) && matches!(relay::walls_of(conv_id), Ok(relay::Walls::Native { .. }));
        add_browser_hint(native, &launched, &mut out);
    }
    for note in &notes {
        add_hint(&mut out, note);
    }
    Ok(out)
}

/// What a launch that runs says to do next, where the sandbox's ports can be opened.
const NEXT_OPEN: &str = "sandbox_look(pid) shows its windows, output and listening ports (capture=true for a picture); a web app: \
    ducky_call_tool('browser_open', {'url': 'localhost:<port>'}), then browser_look / browser_type / browser_click / \
    browser_capture (width=375 for a phone) the same way; sandbox_http / sandbox_mcp talk to it.";
/// The same inside Windows' walls, whose ports nothing outside can open until the person allows it.
const NEXT_CLOSED: &str = "sandbox_look(pid) shows its windows, output and listening ports (capture=true for a picture). \
    A web server here can't be opened from outside its walls on Windows. To open one: run it in a container \
    (sandbox_stack_up with a published port), which browser_open and sandbox_http reach, or the person turns on \
    Allow local servers for this sandbox (Sandbox tab, weaker walls) and you launch it again.";

/// A launch that ended within its first second: the exit code and last words say why (inside
/// the walls that is the helper's or the OS's reason when the program never ran).
fn exited_at_once(name: &str, code: Option<i64>, output: &str) -> String {
    format!("It exited right away ({}). Its output is above.", crate::agent::cli::shared::ended_why(name, code, output))
}

/// How program `pid` ended, from the newest `exited` record `programs::reap` wrote for it.
fn ended_note(events: &[Value], pid: u32) -> Option<String> {
    let event = events.iter().rev().find(|event| event["kind"] == "exited" && event["pid"] == pid)?;
    let name = event["name"].as_str().filter(|name| !name.is_empty()).unwrap_or("It");
    Some(crate::agent::cli::shared::ended_why(name, event["exit_code"].as_i64(), event["said"].as_str().unwrap_or("")))
}

/// A program's state, output and windows; with `capture` (or a `hwnd`) a picture of one.
async fn look(api: &Arc<Api>, conv_id: &str, pid: u32, capture: bool, hwnd: i64, tail_chars: i64) -> Value {
    programs::reap().await;
    let mine = programs::of(conv_id);
    if pid == 0 {
        return json!({"ok": true, "programs": rows(&mine).await});
    }
    let Some(prog) = mine.into_iter().find(|prog| prog.pid == pid) else {
        let cid = conv_id.to_string();
        let events = blocking(move || paths::sandbox_dir(&cid, false).map(|dir| paths::events(&dir)).unwrap_or_default()).await.unwrap_or_default();
        return fail(match ended_note(&events, pid) {
            Some(why) => format!("Sandbox program {pid} is no longer running: {why}."),
            None => format!("No running sandbox program {pid} in this chat (it may have exited; see sandbox_open)."),
        });
    };
    let mut out = Map::from_iter([("ok".to_string(), json!(true))]);
    if let Value::Object(row) = rows(std::slice::from_ref(&prog)).await.remove(0) {
        out.extend(row);
    }
    let (log, chars) = (prog.log.clone(), usize::try_from(tail_chars.clamp(500, 20_000)).unwrap_or(4000));
    let output = blocking(move || programs::read_tail(&log, chars)).await.unwrap_or_default();
    if let Some(hint) = local_servers::hint(conv_id, &output) {
        out.insert("hint".into(), json!(hint));
    }
    out.insert("output".into(), json!(output));
    let held = Arc::clone(&prog);
    let windows = blocking(move || capture::windows_of(&held.tree(&crate::proc::table()))).await.unwrap_or_default();
    out.insert("windows".into(), windows.iter().map(capture::Window::row).collect());
    if capture || hwnd != 0 {
        let target = if hwnd != 0 { windows.iter().find(|win| win.hwnd == hwnd) } else { windows.first() };
        let shot = match target.cloned() {
            None => fail("It shows no window right now."),
            Some(win) => picture(api, conv_id, win).await,
        };
        if shot["ok"] == true {
            let (cid, path) = (conv_id.to_string(), shot["path"].clone());
            let _ = blocking(move || {
                if let Ok(dir) = paths::sandbox_dir(&cid, false) {
                    paths::record(&dir, "evidence", json!({"pid": pid, "picture": path}));
                }
            })
            .await;
        }
        out.insert("capture".into(), shot);
    }
    Value::Object(out)
}

/// A picture of `win`, saved in the chat (`capture.capture`).
async fn picture(api: &Arc<Api>, conv_id: &str, win: capture::Window) -> Value {
    let hwnd = win.hwnd;
    let shot = blocking(move || capture::capture(hwnd).map(|pic| (capture::png(&pic), pic.width, pic.height))).await;
    let (png, width, height) = match shot {
        Ok(Ok(shot)) => shot,
        Ok(Err(error)) | Err(error) => return fail(error),
    };
    let saved = capture::save_png(api, conv_id, "sandbox_window", png).await;
    if saved["ok"] != true {
        return saved;
    }
    json!({"ok": true, "hwnd": win.hwnd, "title": win.title, "path": saved["path"], "media_url": saved["media_url"], "width": width, "height": height})
}

/// Call a sandbox program's own local web API, through the relay (`http.rs`, S3.7).
use self::http::http;

/// What the chat panel's Sandbox section shows.
async fn status(conv_id: &str) -> Result<Value, String> {
    let cid = conv_id.to_string();
    if !blocking(move || paths::exists(&cid) && paths::sandbox_dir(&cid, false).is_ok_and(|dir| !paths::is_gone(&dir))).await? {
        return Ok(json!({"ok": true, "exists": false}));
    }
    programs::reap().await;
    let mut progs = rows(&programs::of(conv_id)).await;
    // The port that opens each app from this PC, as launch and look name it.
    for row in &mut progs {
        *row = launchers::with_open_ports(conv_id, row.take()).await;
    }
    let cid = conv_id.to_string();
    blocking(move || {
        let sandbox = paths::sandbox_dir(&cid, false)?;
        let events = paths::summary(&sandbox, 40);
        let pictures: Vec<Value> = events["recent"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|e| e["kind"] == "evidence" && crate::store::pyjson::truthy(&e["picture"]))
            .map(|e| {
                let picture = crate::store::pyjson::pystr(&e["picture"]);
                json!({"path": picture, "media_url": attachment_url(&cid, &picture)})
            })
            .collect();
        let size = size_of(&cid);
        let level = walls::level::level_for(&cid);
        let from = pictures.len().saturating_sub(8);
        let out = json!({
            "ok": true, "exists": true, "path": sandbox.to_string_lossy(), "size_mb": mb(size), "size_warning": size > paths::SIZE_WARN_BYTES,
            "programs": progs, "events": events, "pictures": pictures[from..],
        });
        Ok(with_local_servers(with_walls(with_images(&cid, out), &level), local_servers::allowed(&cid)))
    })
    .await?
}

/// The walls word on a row (`sandbox_rows`' native rows): `native`, `vm`, `off` or `none`.
pub fn walls_tag(level: &walls::level::Level) -> &'static str {
    match level {
        walls::level::Level::Native(_) => "native",
        walls::level::Level::Vm => "vm",
        walls::level::Level::Off => "off",
        walls::level::Level::Missing(_) => "none",
    }
}

/// `walls` (and `walls_backend` / `walls_why`) on a status or open answer, what the chat's
/// walls badge reads (S8.4): `native` with its backend, `vm`, `off`, or false with the fix.
pub fn with_walls(mut out: Value, level: &walls::level::Level) -> Value {
    match level {
        walls::level::Level::Native(backend) => {
            out["walls"] = json!("native");
            out["walls_backend"] = json!(backend);
        }
        walls::level::Level::Vm => out["walls"] = json!("vm"),
        walls::level::Level::Off => out["walls"] = json!("off"),
        walls::level::Level::Missing(fix) => {
            out["walls"] = json!(false);
            out["walls_why"] = json!(fix);
        }
    }
    out
}

/// `local_servers` on a status or walls answer; allowed: the weaker-walls reason (S3.13).
pub fn with_local_servers(mut out: Value, open: bool) -> Value {
    out["local_servers"] = json!(open);
    if open {
        out["walls_why"] = json!(local_servers::WHY_OPEN);
    }
    out
}

/// The one read of the person's Allow that the Windows rules (`win_rules(.., local_servers)`)
/// and the relay (`relay::Walls::Native`) both take, so the two can't disagree.
pub fn native_walls(conv_id: &str) -> (bool, relay::Walls) {
    native_walls_for(local_servers::allowed(conv_id))
}

fn native_walls_for(open: bool) -> (bool, relay::Walls) {
    (open, relay::Walls::Native { loopback_open: open })
}

/// The latest launch event of each app name, in the order the names first launched.
fn launches(events: &[Value]) -> Vec<(String, Value)> {
    let mut out: Vec<(String, Value)> = Vec::new();
    for event in events.iter().filter(|e| e["kind"] == "launch" && crate::store::pyjson::truthy(&e["name"])) {
        let name = crate::store::pyjson::pystr(&event["name"]);
        match out.iter_mut().find(|(known, _)| *known == name) {
            Some(row) => row.1 = event.clone(),
            None => out.push((name, event.clone())),
        }
    }
    out
}

/// A chat's title, "" when it can't be read (`sandbox_apps`' `chat`).
async fn chat_title(api: &Arc<Api>, conv_id: &str) -> String {
    // No chat: what the person's own programs made through the engine door.
    if conv_id == engine_door::OWNER {
        return "From your own tools".into();
    }
    let (Ok(chats), Ok(who)) = (api.repos.chats().await, api.repos.who().await) else { return String::new() };
    match chats.conv_get(who, conv_id.to_string(), None, false).await {
        Ok(Some(doc)) if crate::store::pyjson::truthy(&doc["title"]) => crate::store::pyjson::pystr(&doc["title"]),
        _ => String::new(),
    }
}

/// Every app a sandbox launched, in every chat: running ones first, then newest.
async fn apps(api: &Arc<Api>) -> Result<Value, String> {
    programs::reap().await;
    let running = programs::all();
    let (procs, listening) = if running.is_empty() { Default::default() } else { blocking(table_and_ports(running.clone())).await? };
    let mut out: Vec<Value> = blocking(move || {
        let mut out = Vec::new();
        for row in paths::list_sandboxes() {
            let conv = row["conv_id"].as_str().unwrap_or_default().to_string();
            let events = paths::events(Path::new(row["path"].as_str().unwrap_or_default()));
            let pics: Vec<String> = events.iter().filter(|e| e["kind"] == "evidence" && crate::store::pyjson::truthy(&e["picture"])).map(|e| crate::store::pyjson::pystr(&e["picture"])).collect();
            let picture = pics.last().map(|pic| attachment_url(&conv, pic)).unwrap_or_default();
            for (name, event) in launches(&events) {
                let hit = running.iter().find(|prog| prog.conv_id == conv && prog.name == name);
                let mut ports: Vec<i64> = hit.map(|prog| prog.ports.values().filter_map(Value::as_i64).collect()).unwrap_or_default();
                if let Some(prog) = hit {
                    ports.extend(prog.tree(&procs).iter().flat_map(|pid| listening.get(pid).cloned().unwrap_or_default()).map(i64::from));
                }
                ports.sort_unstable();
                ports.dedup();
                let launched = if event["at"].is_null() { json!(0) } else { event["at"].clone() };
                out.push(json!({"conv_id": conv, "name": name, "running": hit.is_some(), "pid": hit.map_or(0, |prog| prog.pid), "ports": ports, "launched": launched, "picture": picture, "chat": ""}));
            }
        }
        out
    })
    .await?;
    out.sort_by(|a, b| {
        let key = |app: &Value| (app["running"] != true, -app["launched"].as_f64().unwrap_or_default());
        key(a).partial_cmp(&key(b)).unwrap_or(std::cmp::Ordering::Equal)
    });
    // The chats' containers, stacks, pods and clusters too (from the shared cache, no Podman
    // run): the menu listed launched apps only, so a service `sandbox_container_create` made
    // had no row and no "Logs of" there (S9.23).
    let rows = inventory::shared().map(|inv| rows::chat_rows(&inv)).unwrap_or_default();
    let mut titles: HashMap<String, String> = HashMap::new();
    for conv in out.iter().chain(&rows).map(|row| row["conv_id"].as_str().unwrap_or_default().to_string()) {
        if let std::collections::hash_map::Entry::Vacant(slot) = titles.entry(conv) {
            let title = chat_title(api, slot.key()).await;
            slot.insert(title);
        }
    }
    for app in &mut out {
        app["chat"] = json!(titles[app["conv_id"].as_str().unwrap_or_default()]);
    }
    let out = rows::merge_apps(out, rows, |conv| titles.get(conv).cloned().unwrap_or_default());
    Ok(json!({"ok": true, "apps": out}))
}

/// Start an app again the way its last launch did (already running: that one).
async fn relaunch(conv_id: &str, name: &str) -> Result<Value, String> {
    if let Some(prog) = programs::of(conv_id).into_iter().find(|prog| prog.name == name) {
        return Ok(json!({"ok": true, "pid": prog.pid, "name": name, "ports": prog.ports, "already_running": true}));
    }
    let (cid, wanted) = (conv_id.to_string(), name.to_string());
    let event = blocking(move || {
        if !paths::exists(&cid) {
            return None;
        }
        let events = paths::events(&paths::sandbox_dir(&cid, false).ok()?);
        launches(&events).into_iter().find(|(known, _)| *known == wanted).map(|(_, event)| event)
    })
    .await?;
    let Some(event) = event else { return Ok(fail(format!("No app named '{name}' was launched in this sandbox."))) };
    let (mut program, mut args) = (crate::store::pyjson::pystr(&event["program"]), strings(event.get("args")));
    if !crate::store::pyjson::truthy(&event["program"]) {
        // Launched before the record kept program/args.
        let command = strings(event.get("command"));
        let Some((first, rest)) = command.split_first() else { return Ok(fail(format!("{name} has no recorded command."))) };
        (program, args) = (first.clone(), rest.to_vec());
    }
    // ponytail: manifest fields are cut at 600 chars / 40 items; a longer command won't replay.
    let ports = strings(event.get("ports"));
    // ponytail: the record keeps env names only (never values), so a relaunch starts without
    // them and says so; the agent launches again with its env when the app needs it.
    let unset = strings(event.get("env"));
    let mut answer = launch(conv_id, &program, args, event["cwd"].as_str().unwrap_or_default(), name, ports, Map::new(), Map::new(), DEFAULT_MEMORY_MB as i64).await?;
    if !unset.is_empty() && answer["ok"] == true {
        answer["env_not_set"] = json!(unset);
        answer["note"] = json!(format!("Started without its env ({}): Ducky never keeps env values. Launch it again with env if it needs them.", unset.join(", ")));
    }
    Ok(answer)
}

/// One sandbox call by name (`service.call`; the panel's `sandbox_call` lands here).
pub async fn call(api: &Arc<Api>, name: &str, args: &Fields) -> Value {
    if !CALLS.contains(&name) {
        // A listed agent tool by its short name (the bridge's tool server): it checks itself.
        if let Some(out) = dispatch::agent_tool(name, args).await {
            return out;
        }
        return fail(format!("unknown sandbox call '{name}'"));
    }
    let conv_id = match paths::valid_conv(&text(args, "conv_id")) {
        Ok(cid) => cid,
        Err(error) => return fail(error),
    };
    sweep::now_and_then(api).await;
    let cid = conv_id.clone();
    match blocking(move || walls::level::level_for(&cid)).await {
        Ok(level) => {
            if let Some(no) = refused_without_walls(name, &level) {
                return no;
            }
        }
        Err(error) => return fail(error),
    }
    dispatch::route(api, name, &conv_id, args).await
}

/// What still answers with no walls on this PC: everything else would run a program.
const OPEN_WITHOUT_WALLS: [&str; 4] = ["status", "setup", "clear", "open"];

/// No walls (`Missing`): every call but [`OPEN_WITHOUT_WALLS`] is refused with the fix.
fn refused_without_walls(name: &str, level: &walls::level::Level) -> Option<Value> {
    match level {
        walls::level::Level::Missing(fix) if !OPEN_WITHOUT_WALLS.contains(&name) => Some(json!({"ok": false, "error": fix, "refused_by": "walls"})),
        _ => None,
    }
}

/// Download `url` into the sandbox's downloads folder (`service.fetch`).
async fn fetch_into(conv_id: &str, url: &str, name: &str, sha256: &str, max_mb: f64) -> Result<Value, String> {
    let cid = conv_id.to_string();
    let sandbox = blocking(move || paths::sandbox_dir(&cid, true)).await??;
    let dest = sandbox.join("downloads").join(fetch::safe_name(if name.is_empty() { url } else { name }));
    let max_bytes = (max_mb as i64).clamp(1, 800) as u64 * 1024 * 1024;
    let got = match fetch::download(url, &dest, max_bytes, sha256, 3600.0).await {
        Ok(got) => got,
        Err(error) => return Ok(fail(error)),
    };
    let fields = json!({"url": url, "path": got["path"], "sha256": got["sha256"], "bytes": got["bytes"]});
    blocking(move || paths::record(&sandbox, "download", fields)).await?;
    forget_size(conv_id);
    let mut out = Map::from_iter([("ok".to_string(), json!(true))]);
    out.extend(got.as_object().cloned().unwrap_or_default());
    Ok(Value::Object(out))
}

/// A portable runtime made ready, noted in the sandbox that asked (`service._setup`).
async fn setup(conv_id: &str, runtime: &str) -> Result<Value, String> {
    let cid = conv_id.to_string();
    match setup_at(&blocking(move || walls::level::level_for(&cid)).await?) {
        // A sandbox that runs as a Linux box (OS19): its OS's packages inside the box, nothing
        // downloaded to the PC. An Err is the person's sentence (USE_PIP, SETTING_UP...).
        SetupAt::Box => {
            let (cid, name) = (conv_id.to_string(), runtime.to_string());
            return blocking(move || {
                let dir = paths::sandbox_dir(&cid, true)?;
                let out = match vm::setup_in_box(&cid, &dir, &name) {
                    Ok(out) => out,
                    Err(error) => return Ok(fail(error)),
                };
                if out["ok"] == true {
                    paths::record(&dir, "setup", json!({"runtime": name, "in_box": true}));
                }
                Ok::<_, String>(out)
            })
            .await?;
        }
        SetupAt::Refused(fix) => return Ok(fail(fix)),
        SetupAt::Pc => {}
    }
    // The folder first: a version file in it says which version the project wants.
    let cid = conv_id.to_string();
    let sandbox_dir = blocking(move || paths::sandbox_dir(&cid, true)).await??;
    let out = runtimes::setup_in(Some(&sandbox_dir), runtime).await;
    if out["ok"] == true {
        let (cid, fields) = (conv_id.to_string(), json!({"runtime": runtime, "path": out["path"], "version": out.get("version").cloned().unwrap_or(Value::Null)}));
        blocking(move || paths::sandbox_dir(&cid, true).map(|dir| paths::record(&dir, "setup", fields))).await??;
    }
    Ok(out)
}

// ── the panel's methods ─────────────────────────────────────────────────────

async fn sandbox_call(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let inner = args.get("args").and_then(Value::as_object).cloned().unwrap_or_default();
    Ok(call(&api, &text(&args, "name"), &inner).await)
}

async fn sandbox_status(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    Ok(call(&api, "status", &Map::from_iter([("conv_id".to_string(), json!(text(&args, "conv_id")))])).await)
}

async fn sandbox_stop_program(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let pid = number(&args, "pid", 0.0) as i64;
    Ok(call(&api, "stop", &Map::from_iter([("conv_id".to_string(), json!(text(&args, "conv_id"))), ("pid".to_string(), json!(pid))])).await)
}

async fn sandbox_apps(api: Arc<Api>, _args: Fields) -> Result<Value, String> {
    apps(&api).await
}

async fn sandbox_relaunch(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let fields = Map::from_iter([("conv_id".to_string(), json!(text(&args, "conv_id"))), ("name".to_string(), json!(text(&args, "name")))]);
    Ok(call(&api, "relaunch", &fields).await)
}

async fn sandbox_delete(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    Ok(call(&api, "clear", &Map::from_iter([("conv_id".to_string(), json!(text(&args, "conv_id")))])).await)
}

/// Explorer (Finder, the file manager) on a chat's sandbox folder.
async fn sandbox_open_folder(_api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let folder = match paths::sandbox_dir(&text(&args, "conv_id"), false) {
        Ok(folder) => folder,
        Err(error) => return Ok(fail(error)),
    };
    let there = folder.clone();
    if !blocking(move || there.is_dir()).await? {
        return Ok(fail("This chat has no sandbox yet."));
    }
    let opener = if cfg!(windows) { "explorer.exe" } else if cfg!(target_os = "macos") { "open" } else { "xdg-open" };
    // Not waited on: the file manager outlives the call.
    let _ = tokio::process::Command::new(opener).arg(&folder).stdin(std::process::Stdio::null()).spawn();
    Ok(json!({"ok": true, "path": folder.to_string_lossy()}))
}

/// The person's own switch for local servers (S3.13): this PC's panel only, never an agent
/// tool; an agent's call gets `local_servers::request` (dispatch's `allow_local`).
async fn walls_allow_local(_api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let conv_id = match paths::valid_conv(&text(&args, "conv_id")) {
        Ok(cid) => cid,
        Err(error) => return Ok(fail(error)),
    };
    let on = crate::store::pyjson::truthy(args.get("on").unwrap_or(&Value::Null));
    Ok(blocking(move || local_servers::set(&conv_id, on)).await?.unwrap_or_else(fail))
}

/// This area's methods, by their names in `api_contract.json` (all `OFF_PC_DENY`).
pub fn methods() -> HashMap<&'static str, Method> {
    macro_rules! table {
        ($($name:ident,)*) => {
            HashMap::from([$((stringify!($name), Method { run: |api, args| Box::pin($name(api, args)), reach: Reach::ThisPc }),)*])
        };
    }
    // The dashboard's methods (`panel::CATALOG`), then ours: a name in both keeps ours
    // (`walls_allow_local`).
    let mut all = panel::methods();
    all.extend(table! {
        sandbox_apps,
        sandbox_call,
        sandbox_delete,
        sandbox_open_folder,
        sandbox_relaunch,
        sandbox_status,
        sandbox_stop_program,
        walls_allow_local,
    });
    all
}

static START_UP: std::sync::Once = std::sync::Once::new();

/// Once when the backend starts, before any sandbox call: connects the sandbox's hooks. It only
/// registers: no engine, VM, download or level measuring here (`level::level()` can take 10 s).
/// A second call changes nothing.
pub fn start_up(api: &Arc<Api>) {
    start_up_with(&START_UP, api, connect_hooks);
}

fn start_up_with(once: &std::sync::Once, api: &Arc<Api>, hooks: fn(&Arc<Api>)) {
    once.call_once(|| hooks(api));
}

/// What `sandbox-check` connects in its own process, where no app started: the walls, the
/// check's real steps and the level's VM check. It only registers, as [`start_up`] does.
pub(crate) fn connect_for_check() {
    walls::connect();
    check::connect_production();
    walls::level::connect_vm(vm_req);
}

/// A row's Terminal (S8.16): the chats' container rows (`rows::container_rows`), Podman in
/// Ducky's VM (its program and first arguments: `limactl shell <vm> podman` on macOS), the
/// shell a container has, and a hold that keeps the VM up while the shell is open. Nothing
/// here starts the VM: with none started, a container shell answers `NO_VM`.
fn container_link() -> crate::terminals::manager::ContainerLink {
    use crate::terminals::manager::{ContainerLink, NO_VM};
    use vm::engine;
    // Only a machine this run has started: `podman_of` alone would make one's engine.
    fn podman_cmd(container: &str) -> Result<engine::EngineCmd, String> {
        let machine = vm::machine_with(container);
        engine::started_of(&machine).and_then(|_| vm::podman_of(&machine)).ok_or_else(|| NO_VM.to_string())
    }
    ContainerLink {
        rows: || inventory::shared().map(|inv| rows::container_rows(&inv)).unwrap_or_default(),
        podman: |container| {
            let cmd = podman_cmd(container)?;
            let argv = std::iter::once(cmd.program.to_string_lossy().into_owned()).chain(cmd.first_args).collect();
            Ok((argv, cmd.env))
        },
        // bash when the image has it, else sh; neither (a distroless image) is `None`.
        #[allow(clippy::disallowed_methods)] // the terminal manager calls it in spawn_blocking
        shell_of: |container| {
            let out = podman_cmd(container)?.command(&["exec", container, "sh", "-c", "command -v bash || command -v sh"]).output().map_err(|e| e.to_string())?;
            let found = String::from_utf8_lossy(&out.stdout);
            Ok(match found.lines().next().map(str::trim) {
                Some(path) if path.ends_with("/bash") => Some("bash"),
                Some(path) if path.ends_with("/sh") => Some("sh"),
                _ => None,
            })
        },
        hold: |container| engine::started_of(&vm::machine_with(container)).map(|e| Box::new(e.hold()) as Box<dyn std::any::Any + Send>),
    }
}

fn connect_hooks(api: &Arc<Api>) {
    // Programs, MCP servers, terminals, the relay and git get the walls (else `NO_RULES`).
    walls::connect();
    // A row's Terminal reaches the chat's containers (never connected before: every
    // container shell answered "No app or container named …").
    crate::terminals::manager::connect_containers(container_link());
    // The watchdog gets its host and programs wake it (S8.31); reads the saved budgets.
    resource_control::connect_monitor(Arc::clone(api));
    // The PC check's real steps.
    check::connect_production();
    // The dashboard's last-healthy comparison (S8.52); else it answers `unsupported`.
    panel::connect_changes(resource_control::change_hooks());
    // The tab's Start, Remove, image remove and VM start / stop (S8.18).
    panel::connect_row_actions(row_actions);
    // The walls level's VM check (S6.4).
    walls::level::connect_vm(vm_req);
    // An engine update waits until each saved volume has its verified, protected backup.
    vm::engine::connect_recovery_check(backup::recovery_copies);
    // A VM a crashed run left up gets the idle timer (60 s later, on its own thread; nothing
    // runs where the VM was never set up). Never called before: it kept 2-8 GB until a click.
    vm::idle::check_left_running_soon();
    // Off the caller's thread: start_up never waits on settings, the job journal or the inventory.
    if let Ok(rt) = tokio::runtime::Handle::try_current() {
        rt.spawn(start_what_was_left_on(Arc::clone(api)));
        let api = Arc::clone(api);
        rt.spawn(async move {
            apply_saved_budgets(&api).await;
            connect_reads().await;
        });
    }
}

/// What the person turned on before and what goes on over a restart: the cleanup rule, projects
/// that start with Ducky, stacks' clock jobs, opened ports, folder syncs, local models and the two doors. Each
/// is off, and does nothing here, until it was turned on. And the `sandbox` command line gets its
/// answers, for this user only. On its own task: start-up waits on none.
async fn start_what_was_left_on(api: Arc<Api>) {
    vm::start_menu::tidy_soon();
    // First: nothing below may start a VM whose disk a cut-off restore left aside.
    let _ = blocking(vm::snapshot::settle_at_start).await;
    cli::listen(&api);
    cleanup_schedule::start();
    backup_schedule::start();
    autostart::start();
    stack_jobs::start_clock();
    notices::watch_containers();
    publish::follow_containers();
    let _ = blocking(file_sync::resume).await;
    models::resume().await;
    engine_door::at_start().await;
    ssh_door::at_start().await;
}

/// The saved budgets (heavy jobs, new boxes, cluster starts) and the VM's idle time, then the
/// agent tools' job runner (S6.18): the app's one `Operations`, which connects `agent_actions`.
/// A settings read that fails leaves the budgets automatic, the idle time at 10 minutes, and
/// still connects the runner. Opening the runner reads and rewrites the job journal (on a
/// blocking thread); the engine only starts its idle watch (its inventory never wakes the VM).
/// Safe to call again: the runner and its slots are set once, the rest is replaced.
pub async fn apply_saved_budgets(api: &Arc<Api>) {
    // Counted before the read: an idle time applied while it reads is newer and stays.
    let since = vm::idle::applied();
    if let Ok(saved) = settings::load(api).await {
        settings::take_effect_since(&saved, since);
        // Read by the first start of the VM.
        slow_vm::set_on(saved.slow_vm);
        vm_disk::apply_setting(saved.vm_disk_gb);
    }
    let _ = blocking(|| {
        // Known from the start, also on a PC that never had the machine: without its engine there
        // `vm::production_for` answers None, and an agent's first run is refused instead of setting
        // the machine up. Makes nothing and starts no program.
        vm::vm();
        project_services::operations();
    })
    .await;
}

/// Every sandbox program and forward ends with the backend (`teardown::shutdown`).
pub async fn shutdown() -> usize {
    let ended = teardown::shutdown().await;
    let _ = blocking(shut_down).await;
    ended
}

/// Ducky is closing: unmap every drive letter it made, after the work on them has ended.
pub fn shut_down() {
    walls::shutdown();
}

/// The refusals and the folder rules on what a test makes up.
pub fn probe(what: &str, body: &Value) -> Value {
    let field = |name: &str| body[name].as_str().unwrap_or_default().to_string();
    match what {
        "refusal" => json!(policy::refusal(&field("command"))),
        "valid_conv" => match paths::valid_conv(&field("conv_id")) {
            Ok(cid) => json!({"ok": true, "conv_id": cid}),
            Err(error) => fail(error),
        },
        "from_work" => json!(from_work(&field("shell"), &field("work"), &field("command"))),
        "folder_name" => json!(gitops::folder_name(&field("raw"), &field("fallback"))),
        "safe_name" => json!(fetch::safe_name(&field("raw"))),
        "took" => json!(took(body["secs"].as_f64().unwrap_or_default())),
        "card" => tools::card(&field("what"), &field("detail")),
        "card_answer" => json!(tools::card_answer(&body["answer"])),
        _ => json!({"error": format!("no probe {what}")}),
    }
}

/// The probes that look a name up (`reject_url` on an IP literal never does).
async fn probe_async(what: &str, body: &Value) -> Value {
    match what {
        "reject_url" => json!(fetch::reject_url(body["url"].as_str().unwrap_or_default()).await),
        "skips_card" => {
            use crate::workflows::grants::{hold, Grant};
            let field = |name: &str| body[name].as_str().unwrap_or_default().to_string();
            let held = hold(Grant { typed_command: field("command"), run_chat: field("conv_id"), ..Default::default() });
            let mut who = held.identity();
            who["conv_id"] = json!(field("conv_id"));
            json!(tools::skips_card(&who).await)
        }
        _ => probe(what, body),
    }
}

/// The test-only probe route; `lib.rs` merges it under `DUCKY_TESTS_ISOLATED_APPDATA`.
pub fn routes(_api: Arc<Api>) -> Router {
    let handler = |UrlPath(what): UrlPath<String>, Json(body): Json<Value>| async move { Json(probe_async(&what, &body).await) };
    Router::new().route("/__rs/sandbox/{what}", post(handler))
}

/// This module's code without its tests, for the tests that read it.
#[cfg(test)]
pub(crate) const SOURCE: &str = concat!(include_str!("runs.rs"), include_str!("clearing.rs"), include_str!("row_jobs.rs"), include_str!("mod.rs"));

#[cfg(test)]
mod tests;
