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
pub mod tab;
pub mod templates;
pub mod terms;
pub mod vm_disk;
pub mod vm_move;
pub mod volume_tools;
pub mod waiting; // an agent's next program waits for room in the memory budget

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
        Ok::<_, String>(with_images(json!({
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
    tokio::task::spawn_blocking(move || crate::api::usage_events::sandbox_walls(&cid, &level, vm::caps_level()));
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

/// Git's variables for this chat's runs; none on a system where they come later.
pub(crate) async fn git_vars(conv_id: &str) -> Vec<(String, String)> {
    if platform_notice::later_here("git_identity").is_some() { Vec::new() } else { git_identity::for_run(conv_id).await }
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
    if platform_notice::later_here("run_files").is_some() {
        return Vec::new();
    }
    [run_files::hint(conv_id).await, git_identity::hint(conv_id).await].into_iter().flatten().collect()
}

/// `_took`.
fn took(secs: f64) -> String {
    let secs = secs.round() as i64;
    if secs >= 60 { format!("{} m {} s", secs / 60, secs % 60) } else { format!("{secs} s") }
}

/// The start of [`no_sh_refusal`]. Git Bash dies inside the Windows walls, and Ducky ships no
/// POSIX shell of its own there: an unsigned one is what antivirus calls a trojan.
pub const NO_WALLED_SH: &str = "Inside the sandbox walls on Windows commands run in PowerShell only";
/// A traced run is waited for: its report is read when it ends.
pub const TRACE_WAITS: &str = "trace=true needs a run that is waited for: leave background off.";
/// A traced run whose walls wrote no report.
pub const NO_REPORT: &str = "The walls wrote no denial report for this run.";
/// A traced run that hit its time limit: the limit also covers reading the recording.
pub const TRACE_SLOW: &str = "The time limit covers the command and the reading of its trace. Windows records the whole PC while the command runs, and reading that takes seconds, up to a minute on a busy PC: run it again with a longer timeout_s, or without trace.";

/// A traced run that did not end in time: the plain time-out, saying the trace may be why.
fn traced_timeout() -> Value {
    json!({"ok": false, "error": "command timed out", "output_tail": "", "hint": TRACE_SLOW})
}

/// A command asked for in bash whose terminal came up as PowerShell inside Windows' native
/// walls: the refusal. It is never run in the other shell.
fn wrong_shell(asked: &str, opened: &Value, native_windows: bool) -> Option<String> {
    if !native_windows || crate::terminals::shells::shell_label(asked) != "bash" || opened["shell"] != "powershell" {
        return None;
    }
    Some(no_sh_refusal())
}

/// The refusal for a bash command inside Windows' native walls.
fn no_sh_refusal() -> String {
    format!("{NO_WALLED_SH}: there is no bash or sh there. Nothing was run; send it again with shell=\"powershell\".")
}

/// A bash command inside Windows' native walls: the refusal, before any terminal starts, so
/// every run answers the same and nothing is started.
fn no_sh(asked: &str, native_windows: bool) -> Option<String> {
    (native_windows && crate::terminals::shells::shell_label(asked) == "bash").then(no_sh_refusal)
}

/// The shell a run uses: the one asked for by name; with none, PowerShell inside Windows'
/// native walls (`sandbox_run(command="npm ci")` was refused there), else bash.
fn run_shell(asked: &str, native_windows: bool) -> &str {
    match asked.trim() {
        "" if native_windows => "powershell",
        "" => "bash",
        named => named,
    }
}

/// The shell a run's terminal really is.
fn ran_shell(opened: &Value) -> String {
    opened["shell"].as_str().unwrap_or_default().into()
}

/// The report MXC wrote for `report`. It stamps a run id into the name
/// (`denials-<ms>.<id>.json`) and writes a longer `….verbose.json` beside it, which is not the report.
#[allow(clippy::disallowed_methods)] // called in spawn_blocking
fn stamped_report(report: &Path) -> Option<PathBuf> {
    let stem = format!("{}.", report.file_stem()?.to_string_lossy());
    let mut found: Vec<PathBuf> = std::fs::read_dir(report.parent()?).ok()?.flatten().map(|entry| entry.path()).collect();
    found.retain(|path| {
        let name = path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
        name.starts_with(&stem) && name.ends_with(".json") && !name.ends_with(".verbose.json")
    });
    found.sort();
    found.pop()
}

/// The last `max` characters of a run's output.
fn tail_of(text: &str, max: usize) -> String {
    let skip = text.chars().count().saturating_sub(max);
    text.chars().skip(skip).collect()
}

/// S3.9, Windows' native walls: `command` once in its own walled start with the walls
/// recording what they block (still blocking), waited for, then the report read into `denied`.
/// Its own start, not the chat's terminal: the walls write the report when their process ends.
async fn traced_run(conv_id: &str, sandbox: &Path, command: &str, shell: &str, timeout: f64, env: &[(String, String)]) -> Value {
    let label = crate::terminals::shells::shell_label(shell);
    let (cid, dir, cmd, env, powershell) = (conv_id.to_string(), sandbox.to_path_buf(), command.to_string(), env.to_vec(), label == "powershell");
    let prepared = blocking(move || {
        if !powershell {
            return Err(no_sh_refusal());
        }
        let quiet = format!("{} {cmd}", crate::terminals::session::PS_QUIET);
        let argv: Vec<String> = ["powershell.exe", "-NoProfile", "-NonInteractive", "-Command", quiet.as_str()].map(String::from).to_vec();
        let report = walls::denials::report_in(&dir, (paths::now() * 1000.0) as u64);
        std::fs::create_dir_all(dir.join("logs")).map_err(|error| error.to_string())?;
        let work = dir.join("work");
        let inherit = walls::Inherit { env_keep: env.iter().map(|(name, _)| name.clone()).collect(), pidfile: None, trace: true };
        let wrap = walls::launch(&cid, &argv, &work, &Map::new(), &inherit)?;
        let walls_env = wrap.env.clone();
        let mut walled = walls::wrapper::command_from(Path::new(&argv[0]), &argv[1..], &work, Some(wrap));
        // The agent's environment first, the walls' last (`programs::command_for`'s order): a
        // command's own DUCKY_WALLS_POLICY or DUCKY_WALLS_CWD never replaces the walls'.
        walled.envs(env.iter().map(|(name, value)| (name, value)));
        walled.envs(walls_env.iter().map(|(name, value)| (name, value))).env(rules::DENIALS_ENV, &report);
        walled.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
        Ok::<_, String>((walled, report))
    })
    .await;
    let (walled, report) = match prepared {
        Ok(Ok(ready)) => ready,
        Ok(Err(why)) | Err(why) => return fail(why),
    };
    // `walled` holds the sandbox's letters until the run has ended.
    let mut walled = walled.map(tokio::process::Command::from);
    walled.kill_on_drop(true);
    #[cfg(windows)]
    walled.creation_flags(0x0800_0000); // no console window
    let child = match walled.spawn() {
        Ok(child) => child,
        Err(error) => return fail(format!("The traced run did not start: {error}")),
    };
    let ended = tokio::time::timeout(Duration::from_secs_f64(timeout), child.wait_with_output()).await;
    drop(walled);
    let mut answer = match ended {
        Err(_) => traced_timeout(),
        Ok(Err(error)) => fail(format!("The traced run could not be waited for: {error}")),
        Ok(Ok(out)) => {
            let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
            let mut answer = json!({"ok": out.status.success(), "exit_code": out.status.code(), "output_tail": tail_of(text.trim_end(), 20_000)});
            if !out.status.success() {
                answer["fail"] = json!("exit_nonzero");
                answer["error"] = json!(format!("Command failed (exit code {}).", out.status.code().map_or("?".to_string(), |code| code.to_string())));
            }
            answer
        }
    };
    answer["shell"] = json!("powershell");
    // The walls write the report as their process ends: a moment for it to land.
    let mut found = None;
    for _ in 0..25 {
        let at = report.clone();
        found = blocking(move || stamped_report(&at)).await.ok().flatten();
        if found.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    if let Value::Object(fields) = &mut answer {
        match found {
            Some(found) => walls::denials::add_to_answer(fields, Some(&found)),
            None => {
                fields.insert("denied".into(), json!([]));
                fields.insert("denied_note".into(), json!(NO_REPORT));
            }
        }
    }
    answer
}

/// Run `command` in the chat's sandbox terminal (shown in the header's terminal list).
/// `trace` (S3.9): the answer also says what the walls denied, where the walls can tell.
async fn run_command(api: &Arc<Api>, conv_id: &str, command: &str, shell: &str, timeout_s: f64, background: bool, trace: bool) -> Result<Value, String> {
    let why = policy::refusal(command);
    if !why.is_empty() {
        return Ok(fail(why));
    }
    let (cid, cmd, git) = (conv_id.to_string(), command.to_string(), git_vars(conv_id).await);
    let (sandbox, changed, notes) = blocking(move || {
        let sandbox = paths::sandbox_dir(&cid, true)?;
        let mut fixes = Map::new();
        env_fixes_for(&cid, &mut fixes);
        let notes = add_saved(&cid, &mut fixes, git);
        let env = paths::sandbox_env(&sandbox, &fixes);
        let changed: Vec<(String, String)> = env.into_iter().filter(|(key, value)| std::env::var(key).ok().as_deref() != Some(value.as_str())).collect();
        paths::record(&sandbox, "run", json!({"command": cmd}));
        Ok::<_, String>((sandbox, changed, notes))
    })
    .await??;
    let work = sandbox.join("work").to_string_lossy().into_owned();
    let timeout = timeout_s.clamp(5.0, 3600.0);
    // The sandbox's drive letter stays leased until the command ends (S1.18p). `NO_LETTER`
    // goes back as it is: nothing runs without the letter.
    let letter = match hold_letter(conv_id, &sandbox).await {
        Ok(letter) => letter,
        Err(error) => return Ok(fail(error)),
    };
    // Windows' native walls: the one place a trace can tell, and PowerShell only.
    let native_windows = letter.is_some();
    let shell = run_shell(shell, native_windows);
    if let Some(refusal) = no_sh(shell, native_windows) {
        return Ok(fail(refusal));
    }
    if trace && native_windows {
        if background {
            return Ok(fail(TRACE_WAITS));
        }
        // The lease is held until the traced run has ended.
        let held = letter;
        let mut out = traced_run(conv_id, &sandbox, command, shell, timeout, &changed).await;
        drop(held);
        add_login_hint(&mut out);
        add_trust_hint(&mut out);
        add_browser_hint(native_windows, command, &mut out);
        loopback_hint(conv_id, &mut out);
        for hint in notes.into_iter().chain(work_hints(conv_id).await) {
            add_hint(&mut out, &hint);
        }
        let cid = conv_id.to_string();
        let _ = blocking(move || {
            paths::touch(&sandbox);
            forget_size(&cid);
        })
        .await;
        return Ok(out);
    }
    // One program with plain arguments needs no PowerShell around it.
    let mut direct = if native_windows { without_shell(command, &work, &changed).await } else { None };
    let mut out = if background {
        let full = background_full(conv_id);
        if !full.is_empty() {
            return Ok(fail(full));
        }
        start_background(api, &sandbox, conv_id, command, shell, timeout, &changed, letter, direct).await
    } else {
        let (mut session, mut result, mut ran) = (String::new(), Value::Null, String::new());
        for reuse in [true, false] {
            let own = direct.take();
            let started = own.is_some();
            let opened = match own {
                Some(argv) => MANAGER.spawn_program(api, argv, command, &work, "sandbox", conv_id, &changed).await,
                None => MANAGER.spawn(api, shell, &work, "sandbox", true, conv_id, reuse, false, true, &changed).await,
            };
            session = opened["session_id"].as_str().unwrap_or_default().to_string();
            if session.is_empty() {
                // Nothing ran: the shell tries it and says why.
                if started {
                    result = json!({"ok": false, "error": opened["error"]});
                    continue;
                }
                return Ok(fail(opened["error"].as_str().filter(|e| !e.is_empty()).unwrap_or("The sandbox terminal did not open.")));
            }
            if let Some(refusal) = wrong_shell(shell, &opened, native_windows) {
                MANAGER.kill(api, &session, true);
                return Ok(fail(refusal));
            }
            ran = ran_shell(&opened);
            // Back to the folder the shell started in: walled on Windows that is `work` on the
            // sandbox's drive letter, and the real path would take the run off the letter.
            let started_in = opened["cwd"].as_str().filter(|cwd| !cwd.is_empty()).unwrap_or(&work);
            let run = start_line(opened["reused"] == true, crate::terminals::manager::in_vm_box(conv_id), shell, started_in, command);
            result = MANAGER.run_agent_command(api, &session, &run, "sandbox_run", conv_id, false, true, 120.0, timeout, true, 0.0).await;
            result = stop_leftovers(&session, result).await;
            // The idle cleanup can close a reused shell just as it is handed out: once more in a new one.
            if result["error"] != "session not found" {
                break;
            }
        }
        let mut out = Map::from_iter([("session_id".to_string(), json!(session))]);
        match result {
            Value::Object(fields) => out.extend(fields),
            _ => return Ok(fail("no result")),
        }
        out.insert("shell".into(), json!(ran));
        drop(letter);
        let mut out = Value::Object(out);
        count_walls(&out);
        add_watchdog_reason(conv_id, &session, &mut out);
        add_login_hint(&mut out);
        add_trust_hint(&mut out);
        add_browser_hint(native_windows, command, &mut out);
        loopback_hint(conv_id, &mut out);
        add_denied_hint(native_windows, trace, &mut out);
        for hint in work_hints(conv_id).await {
            add_hint(&mut out, &hint);
        }
        out
    };
    for note in &notes {
        add_hint(&mut out, note);
    }
    if let Some(hint) = crate::terminals::wait::hint(conv_id, "sandbox_output", command) {
        add_hint(&mut out, &hint);
    }
    // Asked for a trace where the walls can't tell (not Windows' native walls): said so.
    if let (true, Value::Object(fields)) = (trace, &mut out) {
        walls::denials::add_to_answer(fields, None);
    }
    let cid = conv_id.to_string();
    let _ = blocking(move || {
        paths::touch(&sandbox);
        forget_size(&cid);
    })
    .await;
    Ok(out)
}

/// The program and arguments of `command` when it needs no shell ([`crate::terminals::simple`]),
/// looked up on the sandbox's PATH (`changed`'s, else today's).
async fn without_shell(command: &str, work: &str, changed: &[(String, String)]) -> Option<Vec<String>> {
    let (command, work, changed) = (command.to_string(), PathBuf::from(work), changed.to_vec());
    let found = blocking(move || {
        let path_in = |env: &[(String, String)]| env.iter().find(|(name, _)| name.eq_ignore_ascii_case("PATH")).map(|(_, value)| value.clone());
        let path = path_in(&changed).or_else(|| path_in(&crate::terminals::path_env::env_with_fresh_path(None))).unwrap_or_default();
        crate::terminals::simple::program(&command, &work, std::ffi::OsStr::new(&path))
    });
    found.await.ok().flatten()
}

/// On Windows native walls, the sandbox's drive-letter lease: the same letter its terminal is
/// walled on, held so no other sandbox is handed it mid-run. `None` elsewhere.
// ponytail: the terminal's own `Wrap` drops its leases once the shell starts (terminals keep a
// letterless Wrap); this lease covers sandbox_run until that one is kept for the session.
async fn hold_letter(conv_id: &str, sandbox: &Path) -> Result<Option<walls::drives::Lease>, String> {
    if !cfg!(windows) {
        return Ok(None);
    }
    let (cid, dir) = (conv_id.to_string(), sandbox.to_path_buf());
    // A sandbox set to a Linux box runs in the VM: no letter.
    blocking(move || match walls::level::level_for(&cid) {
        walls::level::Level::Native(_) => walls::drives::for_run(&dir).map(Some),
        _ => Ok(None),
    })
    .await?
}

/// A new sandbox terminal runs `command` on its own task; the answer comes at once. `letter`
/// is held by that task until the run has ended.
#[allow(clippy::too_many_arguments)]
async fn start_background(api: &Arc<Api>, sandbox: &Path, conv_id: &str, command: &str, shell: &str, timeout: f64, changed: &[(String, String)], letter: Option<walls::drives::Lease>, direct: Option<Vec<String>>) -> Value {
    let work = sandbox.join("work").to_string_lossy().into_owned();
    let mut opened = Value::Null;
    if let Some(argv) = direct {
        opened = MANAGER.spawn_program(api, argv, command, &work, "sandbox", conv_id, changed).await;
    }
    // A program that did not start: the shell tries it and says why.
    if opened["ok"] != true {
        opened = MANAGER.spawn(api, shell, &work, "sandbox", true, conv_id, false, false, true, changed).await;
    }
    let session = opened["session_id"].as_str().unwrap_or_default().to_string();
    if session.is_empty() {
        return fail(opened["error"].as_str().filter(|e| !e.is_empty()).unwrap_or("The sandbox terminal did not open."));
    }
    if let Some(refusal) = wrong_shell(shell, &opened, letter.is_some()) {
        MANAGER.kill(api, &session, true);
        return fail(refusal);
    }
    let ran = ran_shell(&opened);
    {
        let mut runs = locked(&BACKGROUND);
        runs.push((session.clone(), Background { conv_id: conv_id.into(), started: Instant::now(), result: None, output_full: String::new(), container: None }));
        while runs.len() > MAX_BACKGROUND_RUNS {
            let Some(at) = runs.iter().position(|(_, run)| run.result.is_some()) else { break };
            runs.remove(at);
        }
    }
    let (api, sid, conv, cmd, sandbox) = (Arc::clone(api), session.clone(), conv_id.to_string(), command.to_string(), sandbox.to_path_buf());
    let cmd_for_notice = cmd.clone();
    let started = Instant::now();
    tokio::spawn(async move {
        let result = MANAGER.run_agent_command(&api, &sid, &cmd, "sandbox_run", &conv, false, true, 120.0, timeout, true, 0.0).await;
        let mut result = if result.is_object() { stop_leftovers(&sid, result).await } else { fail("no result") };
        count_walls(&result);
        // One line in the terminal and the sandbox's record, then the terminal closes: its
        // output is kept here.
        let code = result["exit_code"].clone();
        let mut line = format!("sandbox run finished, exit {}, {}", if code.is_null() { "?".to_string() } else { code.to_string() }, took(started.elapsed().as_secs_f64()));
        if code.is_null() && crate::store::pyjson::truthy(&result["error"]) {
            line += &format!(" ({})", crate::store::pyjson::pystr(&result["error"]));
        }
        if let Some(session) = MANAGER.get(&sid) {
            session.note(&line);
        }
        let _ = blocking(move || paths::record(&sandbox, "run_done", json!({"command": cmd, "exit_code": code}))).await;
        let kept = live_output(&sid);
        MANAGER.kill(&api, &sid, true);
        let mut body = background_notice(&cmd_for_notice, &sid, &line, &kept);
        let login = policy::login_hint(&format!("{kept}\n{}", crate::store::pyjson::pystr(&result["error"])));
        if !login.is_empty() {
            add_hint(&mut result, login);
            body.push_str(&format!("\nHint: {login}"));
        }
        if let Some(hint) = local_servers::hint(&conv, &format!("{kept}\n{}", crate::store::pyjson::pystr(&result["error"]))) {
            add_hint(&mut result, hint);
            body.push_str(&format!("\nHint: {hint}"));
        }
        for hint in work_hints(&conv).await {
            add_hint(&mut result, &hint);
            body.push_str(&format!("\nHint: {hint}"));
        }
        // The run and its terminal have ended: the letter goes back.
        drop(letter);
        keep_result(&sid, kept, result);
        wake_chat(&api, &conv, &sid, &body).await;
    });
    json!({"ok": true, "session_id": session, "running": true, "shell": ran, "read_with": format!("sandbox_output(session_id=\"{session}\")")})
}

/// What [`when_room`] starts once there is room.
type Start = Box<dyn FnOnce() -> Started + Send>;
type Started = std::pin::Pin<Box<dyn std::future::Future<Output = Result<Value, String>> + Send>>;

/// Start `what` now, or, while the memory budget is nearly used up, answer at once that it
/// waits ([`waiting`]): it then starts by itself and its chat is told. Only an agent's
/// `sandbox_launch` and background `sandbox_run` come here. `key`: `<chat>/<name>`.
async fn when_room(api: &Arc<Api>, conv_id: &str, key: String, what: String, start: Start) -> Result<Value, String> {
    let Some(place) = blocking(move || waiting::enter(&key)).await? else { return start().await };
    let id = place.id;
    let answer = json!({"ok": true, "waiting": true, "session_id": id, "note": format!("{} You get a message when it does; sandbox_stop(session_id=\"{id}\") takes it out of the line.", place.said), "read_with": format!("sandbox_output(session_id=\"{id}\")")});
    if !place.new {
        return Ok(answer);
    }
    let full = background_full(conv_id);
    if !full.is_empty() {
        waiting::leave(&id);
        return Ok(fail(full));
    }
    let began = Instant::now();
    locked(&BACKGROUND).push((id.clone(), Background { conv_id: conv_id.into(), started: began, result: None, output_full: String::new(), container: None }));
    let (api, conv) = (Arc::clone(api), conv_id.to_string());
    tokio::spawn(async move {
        let started = loop {
            tokio::time::sleep(waiting::LOOK).await;
            let mine = id.clone();
            match blocking(move || waiting::turn(&mine)).await {
                Ok(waiting::Turn::Wait) => {}
                Ok(waiting::Turn::Go) => break start().await.unwrap_or_else(fail),
                Ok(waiting::Turn::GaveUp(why)) => break fail(why),
                // Stopped: `stop_wait` wrote its end.
                Ok(waiting::Turn::Gone) => return,
                Err(error) => {
                    waiting::leave(&id);
                    break fail(error);
                }
            }
        };
        let said = after_waiting(&what, &took(began.elapsed().as_secs_f64()), &started);
        let mut result = json!({"ok": started["ok"], "output_tail": said, "started": started});
        if crate::store::pyjson::truthy(&started["error"]) {
            result["error"] = started["error"].clone();
        }
        keep_result(&id, String::new(), result);
        wake_chat(&api, &conv, &id, &format!("[Background] {said}")).await;
    });
    Ok(answer)
}

/// What a chat hears when its waiting start began, or never did.
fn after_waiting(what: &str, waited: &str, started: &Value) -> String {
    let what: String = what.chars().take(200).collect();
    if started["ok"] != true {
        return format!("`{what}` waited {waited} and did not start: {}", crate::store::pyjson::pystr(&started["error"]));
    }
    match (started["pid"].as_i64(), started["session_id"].as_str()) {
        (Some(pid), _) => format!("`{what}` started after waiting {waited}: pid {pid}, ports {}. sandbox_look(pid={pid}) shows it.", started["ports"]),
        (None, Some(session)) => format!("`{what}` started after waiting {waited}. Read it with sandbox_output(session_id=\"{session}\"); you get a message when it ends."),
        _ => format!("`{what}` started after waiting {waited}."),
    }
}

/// Take a waiting start out of the line; false when `id` doesn't wait.
fn stop_wait(id: &str) -> bool {
    let gone = waiting::leave(id);
    if gone {
        keep_result(id, String::new(), fail("It was stopped while it waited for memory: it never started."));
    }
    gone
}

/// Every waiting start of `only` (None: of every chat) out of the line; which.
fn stop_waits(only: Option<&str>) -> Vec<String> {
    let ids: Vec<String> = locked(&BACKGROUND).iter().filter(|(_, run)| run.result.is_none() && only.is_none_or(|conv| run.conv_id == conv)).map(|(id, _)| id.clone()).collect();
    ids.into_iter().filter(|id| stop_wait(id)).collect()
}

/// A background run's end, kept for `sandbox_output`.
fn keep_result(id: &str, kept: String, result: Value) {
    let mut runs = locked(&BACKGROUND);
    if let Some((_, run)) = runs.iter_mut().find(|(run_id, _)| run_id == id) {
        run.output_full = kept;
        run.result = Some(result);
    }
}

/// Wake the chat: an agent that ended its turn on a background run (as told) slept until the
/// person typed (Dec 13 2026). The same notice ducky_terminal_run's background jobs send.
async fn wake_chat(api: &Arc<Api>, conv: &str, id: &str, body: &str) {
    if !conv.is_empty() {
        if let Ok(mail) = crate::agent::teams::broker::shared(api).await {
            let _ = mail.notice(&format!("terminal:{id}"), conv, body, crate::terminals::session::now()).await;
        }
    }
}

/// `images` and `images_why` on an open or status answer. Reads state only: never wakes the VM.
fn with_images(mut out: Value) -> Value {
    containers::add_images(&mut out, vm::production().as_deref());
    // What this version leaves out, each with its one sentence: said, never a failure.
    out["not_in_this_version"] = vm::ALL_LATER.into_iter().filter_map(vm::not_in_this_version).collect();
    out
}

/// `sandbox_run` with `image` (S7.1): the same refusal as a host command, then the image runner
/// on a blocking thread. `background` keeps it in `BACKGROUND`, read with `sandbox_output`.
async fn image_run(api: &Arc<Api>, conv_id: &str, args: &Fields) -> Result<Value, String> {
    let command = text(args, "command");
    let why = policy::refusal(&command);
    if !why.is_empty() {
        return Ok(fail(why));
    }
    let room = resource_control::budgets().containers;
    let active = active_container_runs();
    if room.memory_mb > 0 && (active + 1).saturating_mul(containers::DEFAULT_RUN_RESERVE_MB) > room.memory_mb {
        return Ok(fail(format!(
            "Containers budget is full ({} MB limit; {} active container run(s)). Stop a run with sandbox_stop or raise the containers budget in Settings (sandbox_set_budget).",
            room.memory_mb, active
        )));
    }
    let (cid, given) = (conv_id.to_string(), args.clone());
    if !crate::store::pyjson::truthy(args.get("background").unwrap_or(&Value::Null)) {
        return blocking(move || image_run_now(&cid, &given, None)).await?;
    }
    let full = background_full(conv_id);
    if !full.is_empty() {
        return Ok(fail(full));
    }
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let id = format!("image-{}", NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
    let container = vm::run_image::next_container_name(&vm::OwnerKey::new(&cid, &cid));
    {
        let mut runs = locked(&BACKGROUND);
        runs.push((id.clone(), Background { conv_id: cid.clone(), started: Instant::now(), result: None, output_full: String::new(), container: Some(container.clone()) }));
        while runs.len() > MAX_BACKGROUND_RUNS {
            let Some(at) = runs.iter().position(|(_, run)| run.result.is_some()) else { break };
            runs.remove(at);
        }
    }
    let (api, sid) = (Arc::clone(api), id.clone());
    let started = Instant::now();
    tokio::spawn(async move {
        let conv = cid.clone();
        let result = blocking(move || image_run_now(&cid, &given, Some(container))).await.and_then(|run| run).unwrap_or_else(fail);
        let code = result["exit_code"].clone();
        let mut line = format!("sandbox run finished, exit {}, {}", if code.is_null() { "?".to_string() } else { code.to_string() }, took(started.elapsed().as_secs_f64()));
        if code.is_null() && crate::store::pyjson::truthy(&result["error"]) {
            line += &format!(" ({})", crate::store::pyjson::pystr(&result["error"]));
        }
        let kept = crate::store::pyjson::pystr(&result["output"]);
        let body = background_notice(&command, &sid, &line, &kept);
        if result["exit_code"].as_i64() == Some(137) && crate::store::pyjson::truthy(&result["error"]) {
            let reason = crate::store::pyjson::pystr(&result["error"]);
            if let Ok(dir) = paths::sandbox_dir(&conv, false) {
                paths::record(&dir, "stopped", json!({"name": sid, "session_id": sid, "exit_code": 137, "reason": reason}));
            }
        }
        // A limit event only for a run the engine reported OOM-killed, never for a stop asked for.
        if result["error"] == vm::run_image::MEMORY_CAP {
            let reason = vm::run_image::MEMORY_CAP;
            events::store().append(
                &conv,
                &conv,
                events::Draft {
                    kind: events::Kind::Limit,
                    service: sid.clone(),
                    action: "stopped".into(),
                    detail: json!({"session_id": sid, "exit_code": 137, "reason": reason}),
                    ..Default::default()
                },
            );
        }
        keep_result(&sid, kept, result);
        wake_chat(&api, &conv, &sid, &body).await;
    });
    Ok(json!({"ok": true, "session_id": id, "running": true, "read_with": format!("sandbox_output(session_id=\"{id}\")")}))
}

/// One image run, blocking: the chat's own work folder, capped by the containers budget.
fn image_run_now(conv_id: &str, args: &Fields, container: Option<String>) -> Result<Value, String> {
    let work = paths::sandbox_dir(conv_id, true)?.join("work");
    let room = resource_control::budgets().containers;
    let caps = vm::run_image::Caps { level: vm::caps_for_run(), memory_mb: room.memory_mb.min(containers::DEFAULT_MEMORY_MB), cpus: f64::from(room.cpus) };
    let out = containers::run_named(conv_id, &work, args, caps, vm::production().as_deref(), registry::shared(), container);
    // The run pulled its image (and made a container): the Images and rows lists look again.
    inventory::image_ran_by(&text(args, "image"), conv_id);
    Ok(out)
}

/// Stop one background run of `conv_id` by its `session_id` (`image-N` or terminal session).
pub(crate) async fn stop_background(api: &Arc<Api>, conv_id: &str, session_id: &str) -> Value {
    let (found, already_done, container) = {
        let runs = locked(&BACKGROUND);
        match runs.iter().find(|(id, run)| id == session_id && run.conv_id == conv_id) {
            None => (false, false, None),
            Some((_, run)) => (true, run.result.is_some(), run.container.clone()),
        }
    };
    if !found {
        return fail(format!("No background sandbox run {session_id} in this chat."));
    }
    if already_done {
        return json!({"ok": true, "session_id": session_id, "stopped": false, "already_finished": true});
    }
    if stop_wait(session_id) {
        return json!({"ok": true, "session_id": session_id, "stopped": true});
    }
    if let Some(container) = container {
        let owner = vm::OwnerKey::new(conv_id, conv_id);
        let name = container.clone();
        let gone = blocking(move || vm::production().is_some_and(|engine| vm::run_image::stop(engine.as_ref(), &owner, &name))).await.unwrap_or(false);
        if gone {
            ended_by_stop(session_id);
        }
        return json!({"ok": true, "session_id": session_id, "stopped": true, "container": container});
    }
    MANAGER.kill(api, session_id, true);
    json!({"ok": true, "session_id": session_id, "stopped": true})
}

/// Background image runs still holding a share of the containers budget.
fn active_container_runs() -> u64 {
    locked(&BACKGROUND).iter().filter(|(_, run)| run.result.is_none() && run.container.is_some()).count() as u64
}

/// A stopped image run whose container is gone has ended: `sandbox_output` says so and its
/// budget share is free now. Its blocking `podman run` may answer much later (S9.9: a job
/// sleeping 120 s held its share past the 60 s a freed start may take); that answer still
/// replaces this one when it comes.
fn ended_by_stop(session_id: &str) {
    let mut runs = locked(&BACKGROUND);
    if let Some((_, run)) = runs.iter_mut().find(|(id, run)| id == session_id && run.result.is_none()) {
        run.result = Some(json!({"ok": false, "exit_code": 137, "error": vm::run_image::STOPPED_BY_YOU}));
    }
}

/// Stop every still-running background image run of `conv_id` (`sandbox_stop(pid=0)`, a clear).
pub(crate) async fn stop_all_background_images(conv_id: &str) -> Vec<String> {
    stop_background_images(Some(conv_id)).await
}

/// Stop still-running background image runs: one chat's, or every chat's (`None`: Ducky is
/// quitting). Their containers live in the VM, not under this process: left alone they kept
/// running after the backend ended, and `--remove-sandbox-vm` refused ("Sandbox work is running").
/// What still waits for memory goes with them.
pub(crate) async fn stop_background_images(only: Option<&str>) -> Vec<String> {
    let mut waits = stop_waits(only);
    let targets: Vec<(String, String, String)> = {
        let runs = locked(&BACKGROUND);
        runs.iter()
            .filter(|(_, run)| only.is_none_or(|conv| run.conv_id == conv) && run.result.is_none())
            .filter_map(|(id, run)| run.container.as_ref().map(|c| (id.clone(), run.conv_id.clone(), c.clone())))
            .collect()
    };
    if targets.is_empty() {
        return waits;
    }
    waits.extend(targets.iter().map(|(id, _, _)| id.clone()));
    let gone = blocking(move || {
        let Some(engine) = vm::production() else { return Vec::new() };
        targets.into_iter().filter(|(_, conv, name)| vm::run_image::remove(engine.as_ref(), &vm::OwnerKey::new(conv, conv), name)).map(|(id, _, _)| id).collect::<Vec<_>>()
    })
    .await
    .unwrap_or_default();
    for id in gone {
        ended_by_stop(&id);
    }
    waits
}

/// The note that wakes the chat when its background run ends: what ran, how, its last 20 lines.
fn background_notice(command: &str, session_id: &str, ended: &str, output: &str) -> String {
    let cmd: String = command.chars().take(200).collect();
    let mut body = format!("[Background] sandbox run `{cmd}` ended: {ended}. Read it with sandbox_output(session_id=\"{session_id}\"), then go on with the work it was for.");
    let lines: Vec<&str> = output.trim().lines().collect();
    let last = &lines[lines.len().saturating_sub(20)..];
    if !last.is_empty() {
        body.push_str("\nLast output:\n");
        body.push_str(&last.join("\n"));
    }
    body
}

/// A background run's output from `offset` on, and whether it still runs (this chat's own only).
fn output(conv_id: &str, session_id: &str, offset: i64) -> Value {
    let (result, kept, seconds) = {
        let runs = locked(&BACKGROUND);
        let Some((_, run)) = runs.iter().find(|(id, run)| id == session_id && run.conv_id == conv_id) else {
            return fail(format!("No background sandbox run {session_id} in this chat."));
        };
        (run.result.clone(), run.output_full.clone(), (run.started.elapsed().as_secs_f64() * 10.0).round() / 10.0)
    };
    let waits = if result.is_none() { waiting::says(session_id) } else { None };
    let mut text = live_output(session_id);
    if text.is_empty() {
        text = waits.clone().unwrap_or(kept);
    }
    if text.is_empty() {
        if let Some(result) = &result {
            text = result["output_tail"].as_str().unwrap_or_default().to_string();
        }
    }
    let chars: Vec<char> = text.chars().collect();
    let mut start = usize::try_from(offset.max(0)).unwrap_or(0);
    if start > chars.len() {
        start = 0; // the kept output was cut at its front meanwhile
    }
    let end = (start + OUTPUT_PAGE).min(chars.len());
    let mut out = json!({
        "ok": true, "session_id": session_id, "running": result.is_none(), "output": chars[start..end].iter().collect::<String>(),
        "next_offset": end, "more": end < chars.len(), "seconds": seconds,
    });
    if waits.is_some() {
        out["waiting"] = json!(true);
    }
    if let Some(result) = result {
        // A start that waited for memory: what it answered when it began.
        if let Some(started) = result.get("started") {
            out["started"] = started.clone();
        }
        out["exit_code"] = result["exit_code"].clone();
        out["succeeded"] = json!(crate::store::pyjson::truthy(&result["ok"]));
        if crate::store::pyjson::truthy(&result["error"]) {
            out["error"] = json!(crate::store::pyjson::pystr(&result["error"]));
        }
    }
    out
}

/// [`output`] once `wait_for` came ([`crate::terminals::wait`]), or when the time is up: no shell
/// is open meanwhile. A file is one of this chat's sandbox (relative: from `work`), a port or a
/// pid one of its programs.
async fn output_when(conv_id: &str, session_id: &str, offset: i64, wait_for: &str, timeout_s: f64) -> Value {
    use crate::terminals::wait::{self, For, Look};
    if wait_for.trim().is_empty() {
        return output(conv_id, session_id, offset);
    }
    let what = match wait::parse(wait_for) {
        Ok(what) => what,
        Err(why) => return fail(why),
    };
    let known = if session_id.is_empty() { json!({"ok": true}) } else { output(conv_id, session_id, 0) };
    if known["ok"] != true {
        return known;
    }
    if session_id.is_empty() && matches!(what, For::End | For::Line(_)) {
        return fail("end and line: need the session_id of the run they wait on.");
    }
    let waited = match what {
        For::File(ref path) | For::Changed(ref path) => {
            let (cid, path) = (conv_id.to_string(), PathBuf::from(path));
            let found = blocking(move || {
                let path = paths::sandbox_dir(&cid, false)?.join("work").join(path);
                Ok::<_, String>(paths::is_sandbox_path(&path, &cid).then_some(path))
            });
            match found.await.and_then(|found| found) {
                Ok(Some(path)) => wait::for_file(conv_id, timeout_s, &path, matches!(what, For::Changed(_))).await,
                Ok(None) => return fail("A file to wait for must be in this chat's sandbox: give its path from the work folder."),
                Err(error) => return fail(error),
            }
        }
        For::Port(port) => {
            // Every 3 s: each look reads the process table.
            wait::until(conv_id, timeout_s, wait::EVERY * 3, || async { if served_ports(conv_id).await.contains(&i64::from(port)) { Look::Met } else { Look::NotYet } }).await
        }
        For::Pid(pid) => {
            wait::until(conv_id, timeout_s, wait::EVERY, || async { if programs::of(conv_id).iter().any(|prog| prog.pid == pid && prog.alive()) { Look::NotYet } else { Look::Met } }).await
        }
        For::End => wait::until(conv_id, timeout_s, wait::EVERY, || async { if run_ended(conv_id, session_id) { Look::Met } else { Look::NotYet } }).await,
        For::Line(line) => {
            let line = &line;
            let look = || async move {
                // Asked first: what it printed last is in the text read after it.
                let ended = run_ended(conv_id, session_id);
                match wait::has_line(&whole_output(session_id), line) {
                    true => Look::Met,
                    false if ended => Look::Never("The run ended without that line."),
                    false => Look::NotYet,
                }
            };
            wait::until(conv_id, timeout_s, wait::EVERY, look).await
        }
    };
    let mut out = if session_id.is_empty() { json!({"ok": true}) } else { output(conv_id, session_id, offset) };
    waited.add_to(&mut out);
    out
}

/// The background run has ended (or is no longer known).
fn run_ended(conv_id: &str, session_id: &str) -> bool {
    locked(&BACKGROUND).iter().find(|(id, run)| id == session_id && run.conv_id == conv_id).is_none_or(|(_, run)| run.result.is_some())
}

/// All a background run printed so far, or in the end.
fn whole_output(session_id: &str) -> String {
    let live = live_output(session_id);
    if !live.is_empty() {
        return live;
    }
    let runs = locked(&BACKGROUND);
    let Some((_, run)) = runs.iter().find(|(id, _)| id == session_id) else { return String::new() };
    if run.output_full.is_empty() { run.result.as_ref().and_then(|result| result["output_tail"].as_str()).unwrap_or_default().to_string() } else { run.output_full.clone() }
}

/// `%NAME%` in an argument becomes that variable's value: no shell starts the program.
fn fill(arg: &str, values: &Map<String, Value>) -> String {
    values.iter().fold(arg.to_string(), |arg, (key, value)| arg.replace(&format!("%{key}%"), &value.as_str().map_or_else(|| value.to_string(), str::to_string)))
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

/// End the chat's work (`teardown::chat`: terminals, programs, forwards, worktrees, VM box),
/// then delete its sandbox folder. A teardown part that fails never stops the clear: the
/// answer names it (`box_error`, `could_not_remove`).
async fn clear(api: &Arc<Api>, conv_id: &str) -> Result<Value, String> {
    // First: a clear that fails later still leaves no Allow behind (off is the safe side).
    let cid = conv_id.to_string();
    let _ = blocking(move || local_servers::forget(&cid)).await;
    // Its background runs end first: one that finished mid-delete wrote its record into the
    // folder and the delete failed (seen on CI Macs). Each run records, then says it is done.
    // What still waits for memory never starts.
    stop_waits(Some(conv_id));
    let running = |cid: &str| -> Vec<String> { locked(&BACKGROUND).iter().filter(|(_, run)| run.conv_id == cid && run.result.is_none()).map(|(id, _)| id.clone()).collect() };
    for sid in running(conv_id) {
        MANAGER.kill(api, &sid, true);
    }
    for _ in 0..50 {
        if running(conv_id).is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let sandbox = paths::sandbox_dir(conv_id, false)?;
    // Never opened and nothing of it runs: there is nothing to end, so nothing is asked
    // (the VM least of all: asking it for a box would set the VM up for a no-op).
    let folder = sandbox.clone();
    if !blocking(move || folder.is_dir()).await? && programs::of(conv_id).is_empty() {
        teardown::forget_choices(conv_id).await;
        return Ok(json!({"ok": true, "worktrees_removed": [], "could_not_remove": []}));
    }
    let cid = conv_id.to_string();
    let before = blocking(move || listed_rows(inventory::shared().as_deref(), &cid)).await.unwrap_or_default();
    // Its stacks and Kubernetes-file pods run in the VM, not in the folder: they go too.
    let cid = conv_id.to_string();
    let containers = blocking(move || {
        let mut containers = clear_containers(&cid);
        if containers["removed"].as_array().is_some_and(|r| !r.is_empty()) {
            let left = settle_cleared(&cid);
            if !left.is_empty() {
                if let Some(failed) = containers["failed"].as_array_mut() {
                    failed.push(json!(format!("still listed after the clear: {}", left.join(", "))));
                }
            }
        }
        containers
    })
    .await
    .unwrap_or_else(|error| json!({"removed": [], "failed": [error]}));
    let mut answer = teardown::chat(Some(api), conv_id, teardown::Why::Clear).await;
    // The teardown's clusters stand beside the stacks and pods.
    let rows = |value: &Value| value.as_array().cloned().unwrap_or_default();
    answer["removed"] = json!([rows(&containers["removed"]), rows(&answer["clusters_removed"])].concat());
    let failed = [rows(&containers["failed"]), rows(&answer["clusters_kept"])].concat();
    if !failed.is_empty() {
        answer["containers_failed"] = json!(failed);
    }
    let failed = blocking(move || {
        let failed = paths::remove_tree(&sandbox);
        // Something outside Ducky still holds what stayed: gone to the person now, and the
        // prune (hourly, and the first sandbox call after a start) deletes it again.
        if !failed.is_empty() {
            paths::mark_gone(&sandbox);
        }
        failed
    })
    .await?;
    forget_size(conv_id);
    // Last, once the teardown ended its apps and its box too: the tab's next read has none of them.
    let cid = conv_id.to_string();
    let (gone, kept) = blocking(move || {
        let (inv, asleep) = (inventory::shared(), vm_asleep(vm::production().as_deref()));
        let gone = rows_gone(inv.as_deref(), &before, &app_rows_of(&cid), asleep);
        (gone, containers_kept(inv.as_deref(), &cid, asleep))
    })
    .await
    .unwrap_or_default();
    answer["gone"] = json!(gone);
    if !kept.is_empty() {
        answer["containers_kept"] = json!(kept);
        answer["note"] = json!("A clear keeps the containers made one by one (containers_kept), running or not. Delete them on the Sandbox tab when nobody needs them.");
    }
    answer["ok"] = json!(failed.is_empty());
    answer["could_not_remove"] = json!(failed.iter().take(10).collect::<Vec<_>>());
    Ok(answer)
}

/// The rows `sandbox_rows` lists for one chat, by id: the engine's with their kind, and its
/// running apps. The sandbox's own row is left out (its folder is what `ok` answers for).
#[derive(Default)]
struct Listed {
    engine: Vec<(String, String)>,
    apps: Vec<String>,
}

/// From the inventory's cache and the process table: asks the engine nothing. Blocking.
fn listed_rows(inv: Option<&inventory::Inventory>, conv_id: &str) -> Listed {
    let engine = inv.map(inventory::Inventory::snapshots).unwrap_or_default().into_iter().flat_map(|s| s.rows).filter(|r| r.owner_chat == conv_id).map(|r| (r.kind, r.id)).collect();
    Listed { engine, apps: app_rows_of(conv_id) }
}

fn app_rows_of(conv_id: &str) -> Vec<String> {
    programs::of(conv_id).iter().filter(|p| p.alive()).map(|p| format!("app:{conv_id}/{}", p.name)).collect()
}

/// After a clear: every kind that held one of the chat's rows is listed again now, and the ids
/// no longer listed are answered. A sleeping VM (`asleep`) is asked nothing: its rows stay saved
/// and are listed again once it is up. Blocking.
fn rows_gone(inv: Option<&inventory::Inventory>, before: &Listed, apps_now: &[String], asleep: bool) -> Vec<String> {
    let mut gone = Vec::new();
    if let Some(inv) = inv {
        for kind in before.engine.iter().map(|(kind, _)| kind.as_str()).collect::<std::collections::BTreeSet<_>>() {
            inv.invalidate(Some(kind));
            if !asleep {
                inv.refresh(kind);
            }
        }
        let now: Vec<inventory::Row> = inv.snapshots().into_iter().flat_map(|s| s.rows).collect();
        gone.extend(before.engine.iter().map(|(_, id)| id).filter(|id| !now.iter().any(|r| r.id == **id)).cloned());
    }
    gone.extend(before.apps.iter().filter(|id| !apps_now.contains(id)).cloned());
    gone
}

/// The chat's lone containers still listed after a clear, with their state: a clear takes only
/// stacks, pods and clusters, so the answer names what stays. A sleeping VM (`asleep`) is asked
/// nothing: the saved rows answer. Blocking.
fn containers_kept(inv: Option<&inventory::Inventory>, conv_id: &str, asleep: bool) -> Vec<String> {
    let Some(inv) = inv else { return Vec::new() };
    if !asleep {
        inv.refresh("service");
    }
    let rows = inv.snapshots().into_iter().flat_map(|s| s.rows);
    rows.filter(|r| r.owner_chat == conv_id && stoppable_here(r)).map(|r| format!("{} ({})", r.name, r.state)).collect()
}

/// `sandbox_clear`'s containers: the chat's stacks (`vm::stacks::clear_live`, named data kept by
/// its rule) and the pods its Kubernetes files started (`vm::kube_play::clear`), only this
/// chat's. No VM running: none of them runs and nothing is asked. Blocking.
fn clear_containers(conv_id: &str) -> Value {
    let Some(engine) = vm::production() else { return json!({"removed": [], "failed": []}) };
    let (mut removed, mut failed) = (Vec::<Value>::new(), Vec::<Value>::new());
    let root = paths::sandbox_dir(conv_id, false).unwrap_or_default();
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    match containers::with_live(conv_id, "", &root, |ctx| vm::stacks::clear_live(conv_id, ctx.volumes, now)) {
        Ok(stacks) => {
            removed.extend(stacks["removed"].as_array().cloned().unwrap_or_default());
            failed.extend(stacks["failed"].as_array().cloned().unwrap_or_default());
        }
        Err(error) => failed.push(json!(error)),
    }
    match vm::kube_play::clear(&*engine, &vm::OwnerKey::new(conv_id.to_string(), String::new()), &vm::kube_play::runtime_dir()) {
        Ok(pods) => removed.extend(pods.into_iter().map(|pod| json!(format!("pod {pod}")))),
        Err(error) => failed.push(json!(error)),
    }
    json!({"removed": removed, "failed": failed})
}

/// Ports sandbox programs own (one chat's, or every chat's): the ones they were given and the
/// ones their process trees listen on.
async fn owned_ports(conv_id: &str) -> Vec<i64> {
    programs::reap().await;
    let progs = if conv_id.is_empty() { programs::all() } else { programs::of(conv_id) };
    let given: Vec<i64> = progs.iter().flat_map(|prog| prog.ports.values().filter_map(Value::as_i64).collect::<Vec<_>>()).collect();
    if progs.is_empty() {
        return given;
    }
    let (procs, listening) = blocking(table_and_ports(progs.clone())).await.unwrap_or_default();
    let trees: Vec<i64> = progs.iter().flat_map(|prog| prog.tree(&procs)).collect();
    ports_owned(given, &trees, &listening)
}

/// The ports of this PC the chat's running containers publish (`rows::published_ports`), from
/// the shared inventory, listed again when it is stale, or now with `list` (never woken).
async fn published_ports(conv_id: &str, list: bool) -> Vec<u16> {
    let cid = conv_id.to_string();
    blocking(move || {
        let Some(inv) = inventory::shared() else { return Vec::new() };
        if list {
            inv.refresh("service");
        } else {
            tools::services_fresh(&inv);
        }
        rows::published_ports(&inv, &cid)
    })
    .await
    .unwrap_or_default()
}

/// Every port a page or a call may open for the chat: its programs', its containers' and the
/// ones opened later on this PC's loopback (`publish.rs`; never one open to the home network).
async fn served_ports(conv_id: &str) -> Vec<i64> {
    let (owned, published) = (owned_ports(conv_id).await, published_ports(conv_id, false).await);
    // Asked last and never kept: a port closed meanwhile is not in it.
    served(conv_id, owned, published, |chat| publish::open_ports(chat).into_iter().chain(cluster_ports(&cluster_options::ports_of(chat))).collect())
}

/// The PC's side of a cluster's opened ports (`cluster_options::ports_of`'s rows).
fn cluster_ports(rows: &[Value]) -> Vec<u16> {
    rows.iter().filter_map(|row| row["local"].as_u64().and_then(|port| u16::try_from(port).ok())).collect()
}

/// [`served_ports`] with the opened ports' list passed; each port once.
fn served(conv_id: &str, mut ports: Vec<i64>, published: Vec<u16>, opened: impl Fn(&str) -> Vec<u16>) -> Vec<i64> {
    for port in published.into_iter().chain(opened(conv_id)).map(i64::from) {
        if !ports.contains(&port) {
            ports.push(port);
        }
    }
    ports
}

/// What the processes `trees` listen on, the `given` ones first: a port Ducky handed out that
/// nothing in the sandbox bound is not the sandbox's (another program may hold it), and a
/// test Ducky serves its panel API one below the port it was given (Dec 11 2026).
fn ports_owned(given: Vec<i64>, trees: &[i64], listening: &BTreeMap<i64, Vec<u16>>) -> Vec<i64> {
    let bound: Vec<i64> = trees.iter().flat_map(|pid| listening.get(pid).into_iter().flatten()).map(|port| i64::from(*port)).collect();
    let mut owned: Vec<i64> = given.into_iter().filter(|port| bound.contains(port)).collect();
    owned.extend(bound.into_iter().filter(|port| !owned.contains(port)).collect::<Vec<_>>());
    owned
}

/// The process in `conv_id`'s program trees that listens on `port`: the relay connects in its
/// network namespace (`relay::Namespace`). Blocking.
pub(super) fn listener_of(conv_id: &str, port: u16) -> Option<i64> {
    let progs = programs::of(conv_id);
    let (procs, listening) = table_and_ports(progs.clone())();
    let trees: Vec<i64> = progs.iter().flat_map(|prog| prog.tree(&procs)).collect();
    listener_in(&trees, &listening, port)
}

fn listener_in(trees: &[i64], listening: &BTreeMap<i64, Vec<u16>>, port: u16) -> Option<i64> {
    trees.iter().copied().find(|pid| listening.get(pid).is_some_and(|ports| ports.contains(&port)))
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
        Ok(with_local_servers(with_walls(with_images(out), &level), local_servers::allowed(&cid)))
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

static LAST_PRUNE: Mutex<Option<Instant>> = Mutex::new(None);

/// Chats with a sandbox that the chat store has no row for (any account's). A store that
/// can't be read names none: a sandbox is never deleted on a failed lookup.
async fn deleted_chats(api: &Arc<Api>) -> Vec<String> {
    let Ok(chats) = api.repos.chats().await else { return Vec::new() };
    let ids: Vec<String> = blocking(paths::list_sandboxes).await.unwrap_or_default().iter().filter_map(|row| row["conv_id"].as_str().map(str::to_string)).collect();
    let mut gone = Vec::new();
    for id in ids {
        if matches!(chats.conv_account(id.clone()).await, Ok(None)) {
            gone.push(id);
        }
    }
    gone
}

/// The chats whose sandbox a prune may clear now: unused past `keep::rules_now()` (two days,
/// half a day on a nearly full disk), or whose chat this store has no row for and unused for an
/// hour (`paths::ORPHAN_AFTER_S`: another process's chat in use is never one), none with a
/// running program, a live keep note or an app it launched. `Err`: why this prune is refused as
/// a whole (`paths::prunable`).
pub(crate) async fn prunable(api: &Arc<Api>) -> Result<Vec<String>, String> {
    let stores_chats = match api.repos.chats().await {
        Ok(chats) => chats.has_rows().await.unwrap_or(false),
        Err(_) => false,
    };
    let busy: Vec<String> = programs::all().iter().map(|prog| prog.conv_id.clone()).collect();
    let gone = deleted_chats(api).await;
    blocking(move || {
        let exists = |id: &str| !gone.iter().any(|g| g == id);
        let spared = |id: &str| busy.iter().any(|b| b == id) || !paths::sandbox_dir(id, false).is_ok_and(|dir| launches(&paths::events(&dir)).is_empty());
        paths::prunable(paths::now(), keep::rules_now().remove_after_s, stores_chats, &exists, &spared)
    })
    .await?
}

/// The sweep's first pass after the backend starts, then one every half hour.
const SWEEP_FIRST: Duration = Duration::from_secs(120);
const SWEEP_EVERY: Duration = Duration::from_secs(1800);
static SWEEPING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// One pass of the disk sweep (`keep`): every sandbox [`prunable`] names is cleared, idle ones
/// lose their build folders, and an overfull shared build folder is emptied. What it freed.
pub(crate) async fn sweep(api: &Arc<Api>) -> Value {
    *locked(&LAST_PRUNE) = Some(Instant::now());
    let cleared = match prunable(api).await {
        Ok(ids) => ids,
        Err(why) => {
            tracing::warn!(target: "sandbox", "sandbox prune stopped: {why}");
            Vec::new()
        }
    };
    for id in &cleared {
        let _ = clear(api, id).await;
    }
    programs::reap().await;
    let busy: Vec<String> = programs::all().iter().map(|prog| prog.conv_id.clone()).collect();
    let swept = blocking(move || {
        let (now, rules) = (paths::now(), keep::rules_now());
        let builds = keep::sweep_builds(&paths::list_sandboxes(), now, &rules, &|id| busy.iter().any(|b| b == id));
        let shared = keep::sweep_shared(&paths::cargo_target_root(), now, !busy.is_empty());
        (builds, shared, rules)
    })
    .await;
    let Ok((builds, shared, rules)) = swept else { return fail("The sweep stopped unexpectedly.") };
    let freed = builds.bytes + shared.unwrap_or(0);
    if !cleared.is_empty() || freed > 0 {
        tracing::info!(target: "sandbox", "sandbox sweep: {} sandboxes cleared, {} build folders and {:.2} GB freed", cleared.len(), builds.folders.len(), keep::gb(freed));
    }
    json!({
        "ok": true, "sandboxes_cleared": cleared, "build_folders_removed": builds.folders.len(), "freed_gb": keep::gb(freed),
        "shared_build_folder_emptied": shared.is_some(), "low_disk": rules.low_disk,
        "kept": builds.kept.iter().map(|(id, why)| json!({"conv_id": id, "reason": why})).collect::<Vec<_>>(),
    })
}

/// The sweep on a timer, once per backend. A weak handle: the loop ends with the app.
pub fn start_sweeper(api: Arc<Api>) {
    if SWEEPING.swap(true, std::sync::atomic::Ordering::SeqCst) {
        return;
    }
    let api = Arc::downgrade(&api);
    tokio::spawn(async move {
        tokio::time::sleep(SWEEP_FIRST).await;
        loop {
            let Some(app) = api.upgrade() else { return };
            sweep(&app).await;
            drop(app);
            tokio::time::sleep(SWEEP_EVERY).await;
        }
    });
}

/// `sandbox_disk` for `chat`: `keep` leaves its keep note (for `hours`), `release` takes it
/// away, neither reads every sandbox's size, owner, note and what the next sweep does.
pub(crate) async fn disk(api: &Arc<Api>, chat: &str, keep_reason: Option<String>, hours: f64, release: bool) -> Value {
    let cid = chat.to_string();
    if release || keep_reason.is_some() {
        let out = blocking(move || {
            let sandbox = paths::sandbox_dir(&cid, false)?;
            if release {
                let had = keep::release(&sandbox);
                return Ok(json!({"ok": true, "released": had, "note": if had { "The keep note is gone: the sweep's limits apply to this sandbox again." } else { "This sandbox had no keep note." }}));
            }
            let kept = keep::write(&sandbox, &cid, &keep_reason.unwrap_or_default(), hours, paths::now())?;
            Ok::<_, String>(json!({"ok": true, "keep": kept, "note": "The sweep leaves this sandbox alone until then. sandbox_clear it, or sandbox_disk(release=true), once it can go."}))
        })
        .await;
        return dispatch::answer(out.and_then(|out| out));
    }
    programs::reap().await;
    let busy: Vec<String> = programs::all().iter().map(|prog| prog.conv_id.clone()).collect();
    let Ok(mut out) = blocking(move || {
        let rows = paths::list_sandboxes();
        let free = keep::free_now();
        keep::report(&rows, paths::now(), &keep::rules(free), &|id| busy.iter().any(|b| b == id), &paths::cargo_target_root(), free)
    })
    .await
    else {
        return fail("Reading the sandboxes stopped unexpectedly.");
    };
    if let Some(rows) = out["sandboxes"].as_array_mut() {
        for row in rows {
            let id = crate::store::pyjson::pystr(&row["conv_id"]);
            row["title"] = json!(chat_title(api, &id).await);
            row["yours"] = json!(id == chat);
        }
    }
    out
}

/// At most once an hour: every sandbox [`prunable`] names is cleared.
async fn prune_now_and_then(api: &Arc<Api>) {
    {
        let mut last = locked(&LAST_PRUNE);
        if last.is_some_and(|at| at.elapsed() < Duration::from_secs(3600)) {
            return;
        }
        *last = Some(Instant::now());
    }
    // The busybox sh an older Ducky downloaded: antivirus flags it, nothing uses it now.
    let _ = blocking(runtimes::remove_old_sh).await;
    let stale = match prunable(api).await {
        Ok(stale) => stale,
        Err(why) => {
            tracing::warn!(target: "sandbox", "sandbox prune stopped: {why}");
            return;
        }
    };
    for id in stale {
        let _ = clear(api, &id).await;
    }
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
    prune_now_and_then(api).await;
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
    use vm::engine::{self, Paths};
    fn podman_cmd() -> Result<engine::EngineCmd, String> {
        let e = engine::started().ok_or(NO_VM)?;
        Ok(engine::podman(e.os(), &Paths::this_ducky(), e.machine()))
    }
    ContainerLink {
        rows: || inventory::shared().map(|inv| rows::container_rows(&inv)).unwrap_or_default(),
        podman: || {
            let cmd = podman_cmd()?;
            let argv = std::iter::once(cmd.program.to_string_lossy().into_owned()).chain(cmd.first_args).collect();
            Ok((argv, cmd.env))
        },
        // bash when the image has it, else sh; neither (a distroless image) is `None`.
        #[allow(clippy::disallowed_methods)] // the terminal manager calls it in spawn_blocking
        shell_of: |container| {
            let out = podman_cmd()?.command(&["exec", container, "sh", "-c", "command -v bash || command -v sh"]).output().map_err(|e| e.to_string())?;
            let found = String::from_utf8_lossy(&out.stdout);
            Ok(match found.lines().next().map(str::trim) {
                Some(path) if path.ends_with("/bash") => Some("bash"),
                Some(path) if path.ends_with("/sh") => Some("sh"),
                _ => None,
            })
        },
        hold: || engine::started().map(|e| Box::new(e.hold()) as Box<dyn std::any::Any + Send>),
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
    autostart::start();
    stack_jobs::start_clock();
    notices::watch_containers();
    publish::follow_containers();
    let _ = blocking(file_sync::resume).await;
    models::resume().await;
    engine_door::at_start().await;
    ssh_door::at_start().await;
}

/// What a cluster row's Remove answers: its guarded teardown (S7.10) has no adapter here yet.
const CLUSTER_REMOVE: &str = "Remove a cluster from its Kubernetes page.";

/// `panel::RowActions`, on `row_action`'s blocking thread: the tab's Start / Remove, image
/// remove and VM start / stop. The row and its owner come from the inventory, never from the
/// caller's text.
fn row_actions(name: &'static str, args: Fields) -> Value {
    row_actions_with(name, &args, inventory::shared().as_deref(), vm::production().as_deref(), &tab_job)
}

/// Slow work a tab action hands off: its job key and the work. Production runs it as a
/// [`tab_job`]; a test runs it inline.
type Defer<'a> = &'a dyn Fn(String, Box<dyn FnOnce() -> Value + Send>) -> Value;

/// The tab's Start, Stop and Restart, off the panel's call: a restart took about 45 s and a stop
/// up to 30 s, so the 30 s call answered "timed out" for work that went on and finished (S9.23
/// rerun 4). Keyed like the operation; read with `sandbox_job(job_id)` ([`tab_job_status`]).
static TAB_JOBS: LazyLock<Mutex<TabJobs>> = LazyLock::new(Mutex::default);
type TabJobs = Vec<(String, Value)>;
/// Finished tab jobs kept for the tab to read.
const TAB_JOBS_KEPT: usize = 64;

/// Run `work` as tab job `key` and answer `{ok, job}` at once. That job still running (a double
/// click) is answered again, never run twice; a finished one runs again.
fn tab_job(key: String, work: Box<dyn FnOnce() -> Value + Send>) -> Value {
    tab_job_in(&mut locked(&TAB_JOBS), key, work)
}

/// [`tab_job`] for a caller that looked at the jobs first and holds them still.
fn tab_job_in(jobs: &mut TabJobs, key: String, work: Box<dyn FnOnce() -> Value + Send>) -> Value {
    let job = json!({"id": key, "state": "running", "started": compose_preview::now_secs(), "ended": null});
    if let Some((_, running)) = jobs.iter().find(|(id, job)| *id == key && job["state"] == "running") {
        return json!({"ok": true, "job": running});
    }
    jobs.retain(|(id, _)| *id != key);
    while jobs.len() >= TAB_JOBS_KEPT {
        let Some(at) = jobs.iter().position(|(_, job)| job["state"] != "running") else { break };
        jobs.remove(at);
    }
    jobs.push((key.clone(), job.clone()));
    std::thread::spawn(move || {
        let out = work();
        let mut jobs = locked(&TAB_JOBS);
        if let Some((_, job)) = jobs.iter_mut().find(|(id, _)| *id == key) {
            job["state"] = json!(if out["ok"] == true { "done" } else { "failed" });
            job["ended"] = json!(compose_preview::now_secs());
            job["error"] = out["error"].clone();
            job["result"] = out;
        }
    });
    json!({"ok": true, "job": job})
}

/// A tab job by its id (`sandbox_job`), or None for any other job id.
pub(crate) fn tab_job_status(id: &str) -> Option<Value> {
    locked(&TAB_JOBS).iter().find(|(key, _)| key == id).map(|(_, job)| job.clone())
}

/// Every kept tab job, oldest first: the Activity page lists them with the journal's.
pub(crate) fn tab_jobs_kept() -> Vec<Value> {
    locked(&TAB_JOBS).iter().map(|(_, job)| job.clone()).collect()
}

/// A VM start's answer with what stopped inside it and what runs again (`vm::Vm::what_is_down`).
fn with_told(mut answer: Value, told: Option<Value>) -> Value {
    if let (Some(answer), Some(Value::Object(told))) = (answer.as_object_mut(), told) {
        answer.extend(told);
    }
    answer
}

fn row_actions_with(name: &str, args: &Fields, inv: Option<&inventory::Inventory>, engine: Option<&dyn vm::Engine>, defer: Defer) -> Value {
    let refuse = |code: &str, error: String| json!({"ok": false, "code": code, "error": error});
    let action = text(args, "action");
    let served = match name {
        "sandbox_action" => matches!(action.as_str(), "start" | "delete" | "remove" | "stop" | "restart"),
        _ => matches!(name, "sandbox_image_remove" | "sandbox_vm_start" | "sandbox_vm_stop"),
    };
    if !served {
        let what = if name == "sandbox_action" { format!("the '{action}' action") } else { format!("'{name}'") };
        return refuse("unsupported", format!("The Sandbox tab's {what} isn't served yet."));
    }
    let click = match wsl::LocalClick::from_panel(true) {
        Ok(click) => click,
        Err(error) => return refuse("forbidden", error),
    };
    // Start is how the VM first comes up: it needs neither the inventory nor a running engine.
    if name == "sandbox_vm_start" {
        let answer = actions::vm_start(&actions::START, &click, actions::START_ANSWER, || vm::vm().set_up_blocking());
        return if answer["ok"] == true { with_told(answer, vm::vm().what_is_down()) } else { answer };
    }
    let (Some(inv), Some(engine)) = (inv, engine) else {
        return refuse("disconnected", "Ducky's Linux VM is not set up on this PC yet.".into());
    };
    let target = if name == "sandbox_image_remove" { text(args, "id") } else { text(args, "row_id") };
    // Keyed by the rows as the backend has them now, never by what the tab sent: the tab sent
    // null, so every Start of a row had one key and replayed the first start's answer (S9.23).
    // Each start, stop and restart lists the rows again when it ends, so the next click is new;
    // a double click with nothing changed between still runs once.
    let current = rows::generation(Some(inv));
    let op = tab_op(name, &action, &target, inv);
    match name {
        // The person's stop: whatever this run did with the machine, its failure said.
        "sandbox_vm_stop" => actions::vm_stop(inv, &click, actions::STOP_ANSWER, || {
            vm::engine::global().stop_for_person().map(|_| ()).map_err(|error| error.to_string())
        }),
        "sandbox_image_remove" => {
            // ponytail: an image row with no chat runs under the tab's own owner key.
            let owner = inv.snapshot("image").and_then(|s| s.rows.into_iter().find(|r| r.id == target || r.name == target)).map(|r| r.owner_chat).filter(|o| !o.is_empty()).unwrap_or_else(|| "sandbox-tab".into());
            let force = crate::store::pyjson::truthy(args.get("force").unwrap_or(&Value::Null));
            actions::image_remove(inv, Some(engine), &vm::OwnerKey::new(owner.clone(), owner), &click, &target, force, &op)
        }
        _ => {
            if let Some(id) = target.strip_prefix(STACK_ROW) {
                return stack_project_action(args, id, &action, "", op.0.clone(), defer, &owns_stack);
            }
            if let Some(id) = target.strip_prefix(POD_ROW) {
                return pod_action(args, id, &action, op.0.clone(), defer, &played_pods());
            }
            let Some(row) = inv.snapshots().into_iter().flat_map(|s| s.rows).find(|r| r.id == target) else {
                return refuse("not_found", format!("No row '{target}' in the Sandbox tab: refresh it."));
            };
            if let Some(no) = one_shot(&action, &row.name) {
                return no;
            }
            // One container of a Kubernetes-file pod: the pod's own start, stop or restart.
            if let Some(pod) = pod_of(&row).filter(|_| matches!(action.as_str(), "start" | "stop" | "restart")) {
                let id = format!("{}/{pod}", row.owner_chat);
                return pod_action(args, &id, &action, op.0.clone(), defer, &played_pods());
            }
            // One container of a stack: that service's own compose job, under the chat that owns it.
            if let Some((project, service)) = stack_service(&row).filter(|_| matches!(action.as_str(), "start" | "stop" | "restart")) {
                let id = format!("{}/{project}", row.owner_chat);
                return stack_project_action(args, &id, &action, &service, op.0.clone(), defer, &owns_stack);
            }
            // An image run's Delete is its Stop (`stop_image_run`: removed, and its background run
            // ended). `remove_container` removed the container but left the run's record, so the
            // tab still listed a "stopped" app for it (macOS walls-live, one-shot row).
            let run_delete = matches!(action.as_str(), "delete" | "remove") && vm::run_image::is_run_name(&row.name);
            if run_delete || matches!(action.as_str(), "stop" | "restart") {
                // A lone container is a `service` row in the inventory (`rows::parse_ps`): the
                // chat's saved container behind it stops here (`podman stop`, never compose).
                // Stacks, pods and clusters stop through their own pages.
                if !stoppable_here(&row) {
                    return refuse("unsupported", format!("The Sandbox tab's '{action}' on a {} row isn't served here.", row.kind));
                }
                if args.get("generation").and_then(Value::as_u64).is_some_and(|seen| seen != current) {
                    return json!({"ok": false, "code": "stale_generation", "error": "The Sandbox tab's rows changed since you picked them; nothing ran.", "fix": "Look at the rows again, then retry."});
                }
                let restart = action == "restart";
                return defer(op.0, Box::new(move || {
                    let out = stop_container_row(&row, restart);
                    // An image run's container goes with its stop.
                    if out["removed"] == true {
                        services_gone(move |r| r.id == row.id);
                    }
                    relist_shared();
                    out
                }));
            }
            let owner = vm::OwnerKey::new(row.owner_chat.clone(), row.owner_chat.clone());
            if action == "start" {
                // Checked here, run as a job: the start's own engine and rows are read again there.
                let key = op.0.clone();
                return defer(key, Box::new(move || {
                    let (Some(inv), Some(engine)) = (inventory::shared(), vm::production()) else {
                        return json!({"ok": false, "code": "disconnected", "error": "Ducky's Linux VM is not set up on this PC yet."});
                    };
                    let Ok(click) = wsl::LocalClick::from_panel(true) else { return json!({"ok": false, "code": "forbidden"}) };
                    let model = |_: &str, _: &str| -> Option<String> { None };
                    let ctx = actions::Ctx { inv: &inv, engine: Some(engine.as_ref()), owner: &owner, model: &model };
                    let out = actions::start_container(&ctx, &click, &row.owner_chat, &row.name, &op);
                    relist(&inv);
                    out
                }));
            }
            // Delete is a job too: `podman rm` and the relist after it took past the call's 30 s
            // in macOS's VM (each engine call goes through `limactl shell`), so the tab heard
            // "timed out" for a remove that went on and finished.
            // ponytail: no reader of the verified private compose / kube file on main yet, so a
            // stack or pod row answers `unsupported` from `start_job` / `remove_jobs`.
            defer(op.0.clone(), Box::new(move || {
                let (Some(inv), Some(engine)) = (inventory::shared(), vm::production()) else {
                    return json!({"ok": false, "code": "disconnected", "error": "Ducky's Linux VM is not set up on this PC yet."});
                };
                let Ok(click) = wsl::LocalClick::from_panel(true) else { return json!({"ok": false, "code": "forbidden"}) };
                let model = |_: &str, _: &str| -> Option<String> { None };
                let ctx = actions::Ctx { inv: &inv, engine: Some(engine.as_ref()), owner: &owner, model: &model };
                let out = actions::remove_container(&ctx, &click, &row.owner_chat, &row.name, &|_| Err(CLUSTER_REMOVE.to_string()), &op);
                // Before the rows are read again: a list without it means its volumes are free.
                if out["ok"] == true {
                    if let Err(why) = containers::live_volumes().and_then(|v| v.container_gone(&row.owner_chat, &row.name)) {
                        tracing::warn!(container = %row.name, %why, "a deleted container's volumes still name it");
                    }
                }
                relist(&inv);
                out
            }))
        }
    }
}

/// The tab's project rows: `stack:<chat>/<compose project>` (the rows' `detail.project`).
const STACK_ROW: &str = "stack:";
/// The tab's Kubernetes-file pod rows: `pod:<chat>/<pod>` (`rows::chat_rows`).
const POD_ROW: &str = "pod:";

/// The pods the chats' Kubernetes files made, as `(pod, chat)`: Ducky's own record.
fn played_pods() -> Vec<(String, String)> {
    vm::kube_play::pod_owners(&vm::kube_play::runtime_dir())
}

/// The pod a container row belongs to (`rows::parse_ps` detail), when it has an owner.
fn pod_of(row: &inventory::Row) -> Option<String> {
    let detail: Value = serde_json::from_str(&row.detail).unwrap_or_default();
    let pod = detail["pod"].as_str().unwrap_or_default();
    (row.kind == "service" && !pod.is_empty() && !row.owner_chat.is_empty() && detail["infra"] != true).then(|| pod.to_string())
}

/// `sandbox_action` on a pod row: start, stop or restart of that chat's pod (`podman pod …`) as
/// one tab job. The pod must be one this chat's played file made (`owners`, from
/// `kube_play::pod_owners`), never guessed from its name; another chat's is not found.
/// Taking it down is `sandbox_kube_delete`'s (its claims stay).
fn pod_action(args: &Fields, id: &str, action: &str, key: String, defer: Defer, owners: &[(String, String)]) -> Value {
    let not_found = || json!({"ok": false, "code": "not_found", "error": format!("No row '{POD_ROW}{id}' in the Sandbox tab: refresh it.")});
    let Some((chat, pod)) = id.split_once('/').filter(|(chat, pod)| !chat.is_empty() && !pod.is_empty()) else {
        return not_found();
    };
    let asking = [text(args, "chat_id"), text(args, "conv_id")].into_iter().find(|c| !c.is_empty());
    if asking.is_some_and(|asking| asking != chat) || !owners.iter().any(|(p, c)| p == pod && c == chat) {
        return not_found();
    }
    if !matches!(action, "start" | "stop" | "restart") {
        return json!({"ok": false, "code": "unsupported", "error": "A Kubernetes-file pod is started, stopped or restarted here; sandbox_kube_delete takes it down (its claims stay)."});
    }
    let (chat, pod, action) = (chat.to_string(), pod.to_string(), action.to_string());
    defer(key, Box::new(move || {
        let Some(engine) = vm::production() else {
            return json!({"ok": false, "code": "disconnected", "error": "Ducky's Linux VM is not set up on this PC yet."});
        };
        if action != "stop" {
            if let Some(why) = pod_start_refusal(&*engine, &chat, &pod, || net_rules::for_build(&chat, "")) {
                return json!({"ok": false, "code": "forbidden", "error": why});
            }
        }
        let job = vm::JobSpec { program: "podman".into(), args: pod_args(&action, &pod), cwd: None, env: Vec::new(), timeout: Duration::from_secs(120) };
        let op = vm::OperationKey(format!("tab-pod-{action}-{pod}-{}", crate::api::uuid4()));
        let out = match vm::Commands::run(&*engine, &op, &vm::OwnerKey::new(chat.clone(), String::new()), &job) {
            Ok(ran) if ran.exit_code == 0 => json!({"ok": true, "pod": pod, "action": action}),
            Ok(ran) => json!({"ok": false, "error": format!("podman pod {action} failed: {}", String::from_utf8_lossy(&ran.stderr).trim().chars().take(400).collect::<String>())}),
            Err(error) => json!({"ok": false, "error": error.to_string()}),
        };
        relist_shared();
        out
    }))
}

/// Why a pod may not start now: the project has a network rule (a pod would not pass its gate),
/// or the pod is from before Ducky closed the home network to containers. An answer that can't
/// be read is a refusal too. Blocking.
fn pod_start_refusal(engine: &dyn vm::Engine, chat: &str, pod: &str, network: impl FnOnce() -> net_rules::BuildNetwork) -> Option<String> {
    if let Some(why) = vm::kind::network_refusal(&network(), "", None) {
        return Some(why);
    }
    let args = ["pod", "inspect", "--format", "{{.InfraContainerID}}", pod].map(String::from).to_vec();
    let job = vm::JobSpec { program: "podman".into(), args, cwd: None, env: Vec::new(), timeout: Duration::from_secs(60) };
    let op = vm::OperationKey(format!("pod-network-{}", crate::api::uuid4()));
    let infra = match vm::Commands::run(engine, &op, &vm::OwnerKey::new(chat, ""), &job) {
        Ok(ran) if ran.exit_code == 0 => String::from_utf8_lossy(&ran.stdout).trim().to_string(),
        Ok(ran) => return Some(format!("{pod}'s network could not be read, so it was not started: {}", String::from_utf8_lossy(&ran.stderr).trim())),
        Err(error) => return Some(format!("{pod}'s network could not be read, so it was not started: {error}")),
    };
    match containers::on_open_network(engine, chat, &infra) {
        Ok(false) => None,
        Ok(true) => Some(format!("{pod} was made before Ducky closed the home network to containers, so it was not started. Take it down with sandbox_kube_delete and apply its file again; its claims stay.")),
        Err(why) => Some(why),
    }
}

fn pod_args(action: &str, pod: &str) -> Vec<String> {
    vec!["pod".into(), action.into(), pod.into()]
}

/// After a clear: the rows are listed again until none of the chat's stack or pod containers
/// is there (a bounded wait, `SETTLE`), so the tab never shows a cleared one as running. What
/// is still listed then is named. Blocking; no VM: nothing to wait for.
#[allow(clippy::disallowed_methods)] // sleeps on `clear`'s blocking thread only
fn settle_cleared(conv_id: &str) -> Vec<String> {
    const SETTLE: Duration = Duration::from_secs(30);
    let Some(inv) = inventory::shared() else { return Vec::new() };
    let started = std::time::Instant::now();
    loop {
        let left = cleared_left(&inv.refresh("service").map(|s| s.rows).unwrap_or_default(), conv_id);
        if left.is_empty() || started.elapsed() >= SETTLE {
            return left;
        }
        std::thread::sleep(Duration::from_secs(2));
    }
}

/// The chat's stack and pod containers still in `rows` (a pod's infra container counts: it is
/// part of the pod that should be gone).
fn cleared_left(rows: &[inventory::Row], conv_id: &str) -> Vec<String> {
    rows.iter()
        .filter(|r| r.owner_chat == conv_id)
        .filter(|r| {
            let d: Value = serde_json::from_str(&r.detail).unwrap_or_default();
            ["project", "pod"].iter().any(|k| !d[*k].as_str().unwrap_or_default().is_empty())
        })
        .map(|r| format!("{} ({})", r.name, r.state))
        .collect()
}

/// `sandbox_action` on a project row: start, stop, restart or remove of that chat's whole
/// compose project as one tab job (`vm::stacks::stack_action` through the agents' own
/// `tools::stack_call`); with `service`, that one service's start, stop or restart. A project
/// the chat doesn't own, or another asking chat's, is not found, as an unknown container row
/// is; on Linux no container runs.
fn stack_project_action(args: &Fields, id: &str, action: &str, service: &str, key: String, defer: Defer, owns: &dyn Fn(&str, &str) -> bool) -> Value {
    let not_found = || json!({"ok": false, "code": "not_found", "error": format!("No row '{STACK_ROW}{id}' in the Sandbox tab: refresh it.")});
    let Some((chat, project)) = id.split_once('/').filter(|(chat, project)| !chat.is_empty() && !project.is_empty()) else {
        return not_found();
    };
    let asking = [text(args, "chat_id"), text(args, "conv_id")].into_iter().find(|c| !c.is_empty());
    if asking.is_some_and(|asking| asking != chat) || !owns(chat, project) {
        return not_found();
    }
    if let Some(why) = vm::refusal_here(vm::Later::Stacks) {
        return json!({"ok": false, "code": "unsupported", "error": why});
    }
    let (chat, project, action, service) = (chat.to_string(), project.to_string(), action.to_string(), service.to_string());
    defer(key, Box::new(move || {
        let sandbox = match paths::sandbox_dir(&chat, false) {
            Ok(dir) => dir,
            Err(why) => return json!({"ok": false, "code": "not_found", "error": why}),
        };
        let me = tools::agent_reads::Caller { chat, project: String::new() };
        let out = tools::stack_call(&me, &sandbox, false, |ctx| vm::stacks::stack_action(ctx, &project, &action, &service));
        if out["ok"] == true && matches!(action.as_str(), "delete" | "remove") {
            services_gone(move |r| of_stack(r, &me.chat, &project));
        }
        relist_shared();
        out
    }))
}

/// A stack's container row: its compose project and service (`rows::parse_ps` detail). Pods'
/// and clusters' parts are not stack services.
fn stack_service(row: &inventory::Row) -> Option<(String, String)> {
    let detail: Value = serde_json::from_str(&row.detail).unwrap_or_default();
    let field = |key: &str| detail[key].as_str().unwrap_or_default().to_string();
    let (project, service) = (field("project"), field("service"));
    (row.kind == "service" && !project.is_empty() && !service.is_empty() && field("pod").is_empty() && field("cluster").is_empty()).then_some((project, service))
}

/// Whether a container row is part of `chat`'s compose project `project`: what taking the
/// stack down removes.
fn of_stack(row: &inventory::Row, chat: &str, project: &str) -> bool {
    let detail: Value = serde_json::from_str(&row.detail).unwrap_or_default();
    row.owner_chat == chat && detail["project"] == project
}

/// What a container row is a part of: a Kubernetes-file pod or a stack's service. `None`: a
/// container of its own (or a cluster's node).
enum Part {
    Pod(String),
    Service { project: String, service: String },
}

fn part_of(row: &inventory::Row) -> Option<Part> {
    pod_of(row).map(Part::Pod).or_else(|| stack_service(row).map(|(project, service)| Part::Service { project, service }))
}

/// Start, stop or restart of a stack's service or a pod's container for the chat that owns it
/// (the agents' `sandbox_service_action`): the tab's own [`pod_action`] and
/// [`stack_project_action`], run here and answered when done. Blocking.
fn part_action(row: &inventory::Row, action: &str) -> Value {
    let (args, now) = (Fields::new(), |_: String, work: Box<dyn FnOnce() -> Value + Send>| work());
    match part_of(row) {
        Some(Part::Pod(pod)) => pod_action(&args, &format!("{}/{pod}", row.owner_chat), action, String::new(), &now, &played_pods()),
        Some(Part::Service { project, service }) => stack_project_action(&args, &format!("{}/{project}", row.owner_chat), action, &service, String::new(), &now, &owns_stack),
        None => json!({"ok": false, "code": "unsupported", "error": format!("{} is a container of its own.", row.name)}),
    }
}

/// Whether `chat` has the stack `project` up (by compose project or stack name).
fn owns_stack(chat: &str, project: &str) -> bool {
    vm::stacks::production().is_ok_and(|store| store.mine(chat).iter().any(|s| s.project == project || s.name == project))
}

/// A tab action's key: the rows' generation as the backend has it now.
fn tab_op(name: &str, action: &str, target: &str, inv: &inventory::Inventory) -> vm::OperationKey {
    vm::OperationKey(format!("tab-{name}-{action}-{target}-{}", rows::generation(Some(inv))))
}

/// After a row action: the rows are listed again now, so the tab and the Apps menu show the
/// new state (they showed "stopped" for a container serving 200) and the next action's key and
/// generation are new.
fn relist(inv: &inventory::Inventory) {
    inv.invalidate(None);
    for kind in inv.kinds() {
        inv.refresh(&kind);
    }
}

/// [`relist`] on the app's inventory, from a tab job's thread.
fn relist_shared() {
    if let Some(inv) = inventory::shared() {
        relist(&inv);
    }
}

/// A delete ended well: its container rows leave the list now ([`inventory::Inventory::gone`]),
/// before the engine is asked again, which on a slow PC takes a minute.
fn services_gone(deleted: impl Fn(&inventory::Row) -> bool + Send + 'static) {
    if let Some(inv) = inventory::shared() {
        inv.gone("service", deleted);
    }
}

/// A row the tab's Stop and Restart serve: a lone container, never a stack's, pod's or
/// cluster's part nor Ducky's own box.
fn stoppable_here(row: &inventory::Row) -> bool {
    let detail: Value = serde_json::from_str(&row.detail).unwrap_or_default();
    let part_of = ["project", "pod", "cluster"].iter().any(|k| !detail[*k].as_str().unwrap_or_default().is_empty());
    row.kind == "container" || (row.kind == "service" && !part_of && detail["box"] != true && detail["infra"] != true)
}

/// What a Stop answers when the VM isn't running: nothing was woken to stop it.
const ASLEEP_STOPPED: &str = "Ducky's Linux VM is asleep, so the container is already stopped.";

/// True when the VM runs no container now (asleep, stopping, absent): a stop wakes nothing.
fn vm_asleep(engine: Option<&dyn vm::Engine>) -> bool {
    !matches!(engine.map(|engine| engine.state()), Some(vm::EngineState::Ready | vm::EngineState::Starting))
}

/// Stop (or restart) a plain container row: that chat's saved container (`containers::stop` /
/// `restart`, which never starts after a failed stop), under the row's own chat.
fn stop_container_row(row: &inventory::Row, restart: bool) -> Value {
    let Ok(root) = paths::sandbox_dir(&row.owner_chat, false) else {
        return json!({"ok": false, "code": "not_found", "error": format!("The chat that owns '{}' has no sandbox now.", row.name)});
    };
    let (name, owner_chat) = (row.name.clone(), row.owner_chat.clone());
    containers::with_live(&row.owner_chat, "", &root, |ctx| {
        // An image run is never a saved container: its name reads like a service's (`run-3`).
        let saved = if vm::run_image::is_run_name(&name) { None } else { containers::known(ctx, &name).map(|rec| rec.spec.name) };
        let Some(saved) = saved else {
            if vm::run_image::is_run_name(&name) {
                return stop_image_run(ctx.engine, &owner_chat, &name, restart);
            }
            return json!({"ok": false, "code": "unsupported", "error": format!("'{name}' isn't one of this chat's saved containers, so Ducky can't stop it from here.")});
        };
        let asleep = !restart && vm_asleep(ctx.engine);
        let mut out = containers::saved_reply(&saved, if restart { containers::restart(ctx, &saved) } else { containers::stop(ctx, &saved) });
        if asleep && out["ok"] == true {
            out["note"] = json!(ASLEEP_STOPPED);
        }
        out
    })
    .unwrap_or_else(|error| json!({"ok": false, "code": "disconnected", "error": error}))
}

/// Start or Restart on an image run, refused at once (never from a job that answers later): a
/// run is one-shot, its Stop removes it.
fn one_shot(action: &str, name: &str) -> Option<Value> {
    (matches!(action, "start" | "restart") && vm::run_image::is_run_name(name)).then(|| json!({"ok": false, "code": "unsupported", "error": IMAGE_RUN_ONE_SHOT}))
}

/// What the tab says about an image run: why its row goes when it stops and offers no Start.
const IMAGE_RUN_ONE_SHOT: &str = "An image run is one-shot: stopping it removes its container, so there is nothing to start again. Run it again with sandbox_run.";

/// The tab's Stop on an image run (`sandbox_run` with an image): the run is stopped and its
/// container removed (`run_image::stop`, as `sandbox_stop` does), and its background run ends
/// as stopped. Restart is refused: a run is one-shot by design.
fn stop_image_run(engine: Option<&dyn vm::Engine>, owner_chat: &str, name: &str, restart: bool) -> Value {
    if restart {
        return json!({"ok": false, "code": "unsupported", "error": IMAGE_RUN_ONE_SHOT});
    }
    let Some(engine) = engine else {
        return json!({"ok": false, "code": "disconnected", "error": "Ducky's Linux VM is not set up on this PC yet."});
    };
    if !vm::run_image::stop(engine, &vm::OwnerKey::new(owner_chat, owner_chat), name) {
        return json!({"ok": false, "code": "stop_failed", "error": format!("Podman didn't remove '{name}'; it may still run. Try Stop again.")});
    }
    let session = locked(&BACKGROUND).iter().find(|(_, run)| run.conv_id == owner_chat && run.container.as_deref() == Some(name)).map(|(id, _)| id.clone());
    if let Some(session) = session {
        ended_by_stop(&session);
    }
    json!({"ok": true, "stopped": true, "removed": true, "container": name, "note": IMAGE_RUN_ONE_SHOT})
}

/// The VM's readiness from its engine's state, never waking it. No engine yet: not installed.
fn vm_req() -> walls::VmReq {
    vm::req_from(vm::production().map(|engine| engine.state()))
}

/// The agents' reads get the shared inventory's cached rows (S6.19b).
// ponytail: connected once at start-up; a VM first set up later feeds them after a restart.
async fn connect_reads() {
    if let Ok(Some(inventory)) = blocking(inventory::shared).await {
        tools::agent_reads::connect(Arc::new(tools::InventoryFeed(inventory)));
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_traced_run_puts_the_walls_environment_last() {
        let body = body_of("async fn traced_run(");
        let agent = body.find("walled.envs(env.iter()").expect("the agent's environment");
        let walls = body.find("walled.envs(walls_env.iter()").expect("the walls' environment");
        assert!(agent < walls, "{body}");
    }

    #[test]
    fn a_chats_ninth_running_background_run_waits() {
        let conv = "chat-background-cap";
        let run = |done: bool| Background { conv_id: conv.into(), started: Instant::now(), result: done.then(|| json!({"ok": true})), output_full: String::new(), container: None };
        {
            let mut runs = locked(&BACKGROUND);
            for n in 0..MAX_RUNNING_PER_CHAT {
                runs.push((format!("cap-{n}"), run(false)));
            }
            runs.push(("cap-done".into(), run(true)));
        }
        assert!(background_full(conv).contains("already has 8 background sandbox runs"), "a finished run takes no slot");
        assert!(!background_full("another-chat").contains("This chat"), "another chat has its own slots");
        if let Some((_, first)) = locked(&BACKGROUND).iter_mut().find(|(id, _)| id == "cap-0") {
            first.result = Some(json!({"ok": true}));
        }
        assert!(!background_full(conv).contains("This chat"), "one that finished frees its slot");
        locked(&BACKGROUND).retain(|(id, _)| !id.starts_with("cap-"));
    }

    #[tokio::test]
    async fn a_wait_on_a_run_needs_no_shell() {
        let conv = format!("chat-wait-{}", crate::api::uuid4());
        let id = format!("{conv}-run");
        locked(&BACKGROUND).push((id.clone(), Background { conv_id: conv.clone(), started: Instant::now(), result: None, output_full: "Server ready on 5173\n".into(), container: None }));
        let ready = output_when(&conv, &id, 0, "line:ready on", 5.0).await;
        assert_eq!((&ready["met"], &ready["running"]), (&json!(true), &json!(true)), "{ready}");
        let late = output_when(&conv, &id, 0, "end", 1.0).await;
        assert_eq!((&late["ok"], &late["met"]), (&json!(true), &json!(false)), "{late}");
        let end = async {
            tokio::time::sleep(Duration::from_millis(300)).await;
            keep_result(&id, "Server ready on 5173\nbye\n".into(), json!({"ok": true, "exit_code": 4}));
        };
        let (ended, ()) = tokio::join!(output_when(&conv, &id, 0, "end", 20.0), end);
        assert_eq!((&ended["met"], &ended["exit_code"]), (&json!(true), &json!(4)), "{ended}");
        let never = output_when(&conv, &id, 0, "line:no such line", 20.0).await;
        assert_eq!((&never["met"], &never["why"]), (&json!(false), &json!("The run ended without that line.")));
        // Another chat's run, a file outside the sandbox and an unknown word are refused at once.
        assert_eq!(output_when("chat-other", &id, 0, "end", 20.0).await["ok"], false);
        assert_eq!(output_when(&conv, "", 0, "end", 20.0).await["ok"], false);
        assert_eq!(output_when(&conv, "", 0, "file:../../../../secret.txt", 20.0).await["ok"], false);
        assert_eq!(output_when(&conv, "", 0, "soon", 20.0).await["ok"], false);
        locked(&BACKGROUND).retain(|(run, _)| *run != id);
    }

    #[test]
    fn a_simple_command_starts_without_powershell_inside_windows_walls_only() {
        let run = body_of("async fn run_command(");
        assert!(run.contains("if native_windows { without_shell(command, &work, &changed).await } else { None }"), "{run}");
        let direct = run.find("without_shell(").unwrap();
        assert!(run.find("policy::refusal(command)").unwrap() < direct && run.find("hold_letter(").unwrap() < direct, "refused and leased first");
        // It opens a terminal like a shell's, so it is listed, watched, capped and closed like one.
        let spawn = include_str!("../terminals/manager.rs");
        let body = &spawn[spawn.find("pub async fn spawn_program(").unwrap()..];
        let body = &body[..body.find("\n    }\n").unwrap()];
        assert!(body.find("guard_refusal(").unwrap() < body.find("walled_launch(").unwrap() && body.find("walled_launch(").unwrap() < body.find("Session::spawn_own(").unwrap(), "{body}");
    }

    #[test]
    fn a_start_that_waited_says_what_it_became() {
        let app = after_waiting("Garage", "4 m 10 s", &json!({"ok": true, "pid": 77, "ports": {"PORT": 5123}}));
        assert_eq!(app, "`Garage` started after waiting 4 m 10 s: pid 77, ports {\"PORT\":5123}. sandbox_look(pid=77) shows it.");
        let run = after_waiting("npm test", "8 s", &json!({"ok": true, "session_id": "ab12"}));
        assert!(run.contains("sandbox_output(session_id=\"ab12\")"), "{run}");
        let never = after_waiting("Garage", "30 m 0 s", &fail("It waited 30 minutes for memory and never started."));
        assert_eq!(never, "`Garage` waited 30 m 0 s and did not start: It waited 30 minutes for memory and never started.");
    }

    #[test]
    fn what_a_waiting_start_became_is_read_like_a_run() {
        let (conv, id) = ("chat-waited", "wait-test-1");
        locked(&BACKGROUND).push((id.into(), Background { conv_id: conv.into(), started: Instant::now(), result: None, output_full: String::new(), container: None }));
        assert_eq!(output(conv, id, 0)["running"], true);
        keep_result(id, String::new(), json!({"ok": true, "output_tail": "it started", "started": {"ok": true, "pid": 9}}));
        let out = output(conv, id, 0);
        assert_eq!((&out["running"], &out["started"]["pid"], &out["output"]), (&json!(false), &json!(9), &json!("it started")));
        assert!(!stop_wait(id), "not in the line: nothing to take out");
        locked(&BACKGROUND).retain(|(run, _)| run != id);
        // A clear and a stop of everything take the waiting ones along.
        assert!(body_of("async fn clear(").contains("stop_waits(Some(conv_id))"));
        assert!(body_of("async fn stop_background_images(").contains("stop_waits(only)"));
    }

    #[test]
    fn launch_files_stay_out_of_what_ducky_trusts() {
        let sbx = std::env::temp_dir().join("ducky-launch-files").join("chat-1");
        for ok in ["work/app/.env", "downloads/x.txt", "home/.config/a", "appdata/Local/a", "temp/x"] {
            assert!(launch_file_allowed(&sbx, &sbx.join(ok)), "{ok}");
        }
        for bad in ["manifest.json", "worktrees.json", ".last_used", "logs/1.log.pid", "work", "work/../manifest.json", "appdata/x"] {
            assert!(!launch_file_allowed(&sbx, &sbx.join(bad)), "{bad}");
        }
    }

    #[test]
    fn the_tabs_stop_serves_a_lone_container_row() {
        let row = |kind: &str, detail: Value| inventory::Row { id: "c1".into(), kind: kind.into(), name: "ducky-a-uiweb-1".into(), owner_chat: "a".into(), state: "running".into(), detail: detail.to_string() };
        // What `rows::parse_ps` makes of the tab's own `sandbox_container_create`.
        assert!(stoppable_here(&row("service", json!({"project": "", "pod": "", "cluster": "", "box": false, "infra": false}))));
        assert!(stoppable_here(&row("container", json!({}))));
        for part in [json!({"project": "shop"}), json!({"pod": "blog"}), json!({"cluster": "dev"}), json!({"box": true}), json!({"infra": true})] {
            assert!(!stoppable_here(&row("service", part.clone())), "{part}");
        }
        assert!(!stoppable_here(&row("cluster", json!({}))));
        // An image run's row: stopped and removed, never restarted (one-shot by design).
        let fake = vm::FakeEngine::ready();
        let stopped = stop_image_run(Some(&fake), "chat-a", "ducky-chat-a-run-3", false);
        assert_eq!((&stopped["ok"], &stopped["removed"], &stopped["note"]), (&json!(true), &json!(true), &json!(IMAGE_RUN_ONE_SHOT)), "{stopped}");
        assert!(fake.executions() >= 1, "removed through run_image::stop");
        assert_eq!(stop_image_run(Some(&fake), "chat-a", "ducky-chat-a-run-3", true)["code"], "unsupported");
        assert_eq!(stop_image_run(None, "chat-a", "ducky-chat-a-run-3", false)["code"], "disconnected");
        assert!(vm::run_image::is_run_name("ducky-chat-a-run-3"));
        for not_run in ["ducky-chat-a-web", "ducky-chat-a-run-", "ducky-chat-a-run-x1", "web-run-3"] {
            assert!(!vm::run_image::is_run_name(not_run), "{not_run}");
        }
        assert!(body_of("fn stop_container_row(").contains("stop_image_run(ctx.engine, &owner_chat, &name, restart)"));
        // A stack's container: its project and service, for that service's own compose job.
        assert_eq!(stack_service(&row("service", json!({"project": "ducky-a-shop", "service": "web"}))), Some(("ducky-a-shop".into(), "web".into())));
        for not_stack in [row("service", json!({"project": "", "service": "web"})), row("service", json!({"project": "shop", "service": "web", "pod": "blog"})), row("container", json!({"project": "shop", "service": "web"}))] {
            assert_eq!(stack_service(&not_stack), None, "{}", not_stack.detail);
        }
        let body = include_str!("mod.rs");
        let at = body.find("if !stoppable_here(&row)").expect("the stop arm asks stoppable_here");
        assert!(body[at..].find("stop_container_row(&row, restart)").is_some_and(|i| i < 900), "the stop arm stops the saved container");
    }

    #[test]
    fn a_look_at_an_ended_program_says_how_it_ended() {
        let events = vec![
            json!({"kind": "launch", "pid": 7}),
            json!({"kind": "exited", "pid": 7, "name": "c11", "exit_code": 1, "said": "old run"}),
            json!({"kind": "exited", "pid": 8, "name": "other", "exit_code": 0}),
            json!({"kind": "exited", "pid": 7, "name": "c11", "exit_code": 3_221_225_480_i64, "said": "sandbox walls: the walled program ended"}),
        ];
        let why = ended_note(&events, 7).expect("pid 7 has an exited record");
        assert!(why.starts_with("c11 exited 0xC0000008"), "{why}");
        assert!(why.contains("the walled program ended"), "{why}");
        assert_eq!(ended_note(&events, 8).as_deref(), Some("other exited 0 and wrote nothing"));
        assert_eq!(ended_note(&events, 9), None, "no record: the old answer stays");
        let unnamed = ended_note(&[json!({"kind": "exited", "pid": 5, "exit_code": null})], 5).unwrap();
        assert_eq!(unnamed, "It ended with no exit code and wrote nothing");
    }

    #[test]
    fn a_panel_relaunch_starts_the_app_as_the_agent_launch_does() {
        // One start for both: the panel's relaunch replays the record through `launch`, which
        // starts through `programs::start` with no console window (CREATE_NO_WINDOW).
        assert!(body_of("async fn relaunch(").contains("launch(conv_id, &program, args,"));
        assert!(body_of("async fn launch(").contains("programs::start("));
        let programs = include_str!("programs.rs");
        let start = &programs[programs.find("fn start_with(").unwrap()..];
        let spawn = start.find("command.spawn()").unwrap();
        assert!(start[..spawn].contains("command.creation_flags(0x0800_0000"), "no console window for any app");
        // Piped output: the walls helper starts the app windowless too (its pipe mode).
        let command_for = &programs[programs.find("fn command_for(").unwrap()..];
        assert!(command_for[..command_for.find("\n}\n").unwrap()].contains(".stdout(Stdio::piped()).stderr(Stdio::piped())"));
        // And the image runs it pulled show up: the run tells the listings.
        assert!(body_of("fn image_run_now(").contains("inventory::image_ran_by(&text(args, \"image\"), conv_id)"));
    }

    #[test]
    fn every_level_puts_walls_on_the_status_answer() {
        use walls::level::Level;
        let on = |level: &Level| with_walls(json!({"ok": true}), level);
        let native = on(&Level::Native("processcontainer"));
        assert_eq!((&native["walls"], &native["walls_backend"]), (&json!("native"), &json!("processcontainer")));
        assert_eq!(on(&Level::Vm)["walls"], "vm");
        assert_eq!(on(&Level::Off)["walls"], "off");
        let none = on(&Level::Missing("Turn on WSL".into()));
        assert_eq!((&none["walls"], &none["walls_why"]), (&json!(false), &json!("Turn on WSL")));
        // The Windows native badge is the one with the 'Allow local servers' switch.
        assert_eq!(walls_tag(&Level::Native("processcontainer")), "native");
        assert_eq!(walls_tag(&Level::Missing(String::new())), "none");
        // Both answers the badge reads carry it; status never starts the box for it.
        for head in ["async fn open_sandbox(", "async fn status("] {
            let src = include_str!("mod.rs");
            let body = &src[src.find(head).unwrap()..];
            let body = &body[..body.find("\n}\n").unwrap()];
            assert!(body.contains("with_walls("), "{head} sets walls");
        }
    }

    #[test]
    fn a_bash_command_inside_windows_walls_is_refused_never_run_in_powershell() {
        let fell_back = json!({"ok": true, "session_id": "s1", "shell": "powershell"});
        for asked in ["bash", "", "sh"] {
            let refusal = wrong_shell(asked, &fell_back, true).unwrap_or_else(|| panic!("{asked:?} ran in PowerShell"));
            assert!(refusal.starts_with(NO_WALLED_SH), "{refusal}");
            for part in ["Nothing was run", "shell=\"powershell\""] {
                assert!(refusal.contains(part), "{part}: {refusal}");
            }
            assert!(!refusal.contains("download"), "nothing is downloaded: {refusal}");
        }
        assert!(wrong_shell("bash", &json!({"shell": "powershell", "reused": true}), true).is_some());
        // Asked for in PowerShell, or no native Windows walls: runs as before.
        assert_eq!(wrong_shell("powershell", &fell_back, true), None);
        assert_eq!(wrong_shell("bash", &json!({"shell": "sh"}), true), None);
        assert_eq!(wrong_shell("bash", &json!({"shell": "bash"}), true), None);
        assert_eq!(wrong_shell("bash", &fell_back, false), None);
        // Asked before any terminal or traced start, so background and traced runs are covered too.
        let run = body_of("async fn run_command(");
        let asked = run.find("no_sh(shell, native_windows").expect("the early refusal");
        assert!(asked < run.find("traced_run(").unwrap() && asked < run.find("start_background(").unwrap() && asked < run.find("MANAGER.spawn(").unwrap(), "{run}");
        // Refused before the command is typed into the terminal, on both paths; the terminal closes.
        for body in [body_of("async fn run_command("), body_of("async fn start_background(")] {
            let (refuse, run) = (body.find("wrong_shell(").expect("the refusal"), body.find("run_agent_command(").expect("the run"));
            assert!(refuse < run && body[refuse..run].contains("MANAGER.kill("), "{body}");
        }
    }

    #[test]
    fn a_run_without_a_shell_name_is_powershell_only_inside_windows_walls() {
        for none in ["", "  "] {
            assert_eq!(run_shell(none, true), "powershell");
            assert_eq!(run_shell(none, false), "bash");
        }
        // Asked for by name: that one, and bash there keeps its refusal.
        for (named, native) in [("bash", true), ("bash", false), ("powershell", true), ("zsh", false)] {
            assert_eq!(run_shell(named, native), named);
        }
        assert!(no_sh(run_shell("bash", true), true).is_some() && no_sh(run_shell("", true), true).is_none());
        let run = body_of("async fn run_command(");
        assert!(run.find("run_shell(shell, native_windows)").unwrap() < run.find("no_sh(shell, native_windows").unwrap(), "{run}");
    }

    #[test]
    fn two_bash_runs_inside_windows_walls_answer_the_same_refusal_and_start_nothing() {
        let first = no_sh("bash", true).expect("refused");
        let second = no_sh("", true).expect("refused again");
        assert_eq!(first, second, "the same words on every try");
        assert!(first.starts_with(NO_WALLED_SH) && first.contains("Nothing was run"), "{first}");
        // In PowerShell, or outside Windows' native walls: no refusal.
        assert_eq!(no_sh("powershell", true), None);
        assert_eq!(no_sh("bash", false), None);
        // Ducky downloads no shell for it: the run path never sets one up.
        let run = body_of("async fn run_command(");
        assert!(!run.contains("walled_sh") && !body_of("async fn traced_run(").contains("walled_sh"), "{run}");
    }

    #[test]
    fn a_launch_that_exits_at_once_says_its_code_and_last_words() {
        let why = exited_at_once("leak-relay", Some(-1_073_741_502), "sandbox walls: backend_error: C:\\Users\\kim\\app failed\n");
        assert_eq!(why, "It exited right away (leak-relay exited 0xC0000142; it wrote: sandbox walls: backend_error: ~\\app failed). Its output is above.");
        assert_eq!(exited_at_once("web", Some(3), ""), "It exited right away (web exited 3 and wrote nothing). Its output is above.");
        assert!(body_of("async fn launch(").contains("exited_at_once(&prog.name, code"), "the launch answer uses it");
        // A terminal run whose command the watchdog stopped says why, under the terminal row's name.
        assert!(body_of("async fn run_command(").contains("add_watchdog_reason(conv_id, &session, &mut out)"));
        assert!(include_str!("resource_control.rs").contains(r#"name: format!("{chat}/terminal-{session}")"#), "terminal rows are named <chat>/terminal-<session>");
        // A program the watchdog stopped in its first second: the answer gives Ducky's reason,
        // read under the row name the watchdog watches apps by.
        assert!(body_of("async fn launch(").contains(r#"watchdog::reason(&format!("{conv_id}/{}", prog.name))"#));
        assert!(include_str!("watchdog.rs").contains(r#"name: format!("{}/{}", p.conv_id, p.name)"#), "app rows are named <chat>/<name>");
    }

    #[test]
    fn a_run_names_the_shell_that_ran_it() {
        assert_eq!(ran_shell(&json!({"shell": "powershell"})), "powershell");
        assert_eq!(ran_shell(&json!({"shell": "bash"})), "bash");
        assert_eq!(ran_shell(&json!({"shell": "zsh"})), "zsh");
        let run = body_of("async fn run_command(");
        assert!(run.contains("out.insert(\"shell\".into(), json!(ran))"), "{run}");
        assert!(body_of("async fn start_background(").contains("\"shell\": ran"));
        assert!(body_of("async fn traced_run(").contains("answer[\"shell\"]"));
    }

    #[test]
    fn a_trace_answers_denied_or_says_it_cannot_tell() {
        // Where the walls can't tell: the not-available line, through the denials code.
        let run = body_of("async fn run_command(");
        let cannot = run.find("walls::denials::add_to_answer(fields, None)").expect("the not-available answer");
        assert!(run[..cannot].contains("if let (true, Value::Object(fields)) = (trace, &mut out)"), "only when trace was asked: {run}");
        let mut answer = Map::new();
        walls::denials::add_to_answer(&mut answer, None);
        assert_eq!(answer["denied_note"], walls::denials::NOT_AVAILABLE);
        // Windows' native walls: its own traced start, before any terminal opens; never in the background.
        let traced = run.find("traced_run(").expect("the traced run");
        assert!(run[..traced].contains("if trace && native_windows") && traced < run.find("MANAGER.spawn(").unwrap(), "{run}");
        assert!(run[..traced].contains("fail(TRACE_WAITS)"));
        let body = body_of("async fn traced_run(");
        assert!(body.contains("trace: true") && body.contains("rules::DENIALS_ENV") && body.contains("walls::denials::add_to_answer(fields, Some(&found))"), "{body}");
        assert!(body.contains("NO_REPORT"), "no report is said, never an empty list alone");
        // A time-out says the trace may be what ran out of time, and stays a time-out.
        assert!(body.contains("Err(_) => traced_timeout()"), "{body}");
        let late = traced_timeout();
        assert_eq!(late["error"], "command timed out");
        assert!(late["hint"].as_str().unwrap().contains("reading of its trace") && late["hint"].as_str().unwrap().contains("timeout_s"), "{late}");
        // The report MXC stamped with its run id is the one read; other runs' reports are not.
        let dir = std::env::temp_dir().join(format!("ducky-trace-{}-{}", std::process::id(), paths::now() as u64));
        let logs = dir.join("logs");
        std::fs::create_dir_all(&logs).unwrap();
        let report = walls::denials::report_in(&dir, 1234);
        assert_eq!(stamped_report(&report), None);
        std::fs::write(logs.join("denials-9999.abc.json"), r#"{"denials": ["C:\\other"]}"#).unwrap();
        std::fs::write(logs.join("denials-1234.txt"), "x").unwrap();
        std::fs::write(logs.join("denials-12345.run-1.json"), "{}").unwrap();
        std::fs::write(logs.join("denials-1234.run-7.verbose.json"), "{}").unwrap();
        assert_eq!(stamped_report(&report), None, "another run's report");
        let stamped = logs.join("denials-1234.run-7.json");
        std::fs::write(&stamped, r#"{"denials": ["C:\\Users\\p\\secret.txt"]}"#).unwrap();
        assert_eq!(stamped_report(&report), Some(stamped.clone()));
        let mut answer = Map::new();
        walls::denials::add_to_answer(&mut answer, Some(&stamped));
        assert_eq!(answer["denied"], json!([r"C:\Users\p\secret.txt"]));
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(tail_of("abcdef", 3), "def");
        assert_eq!(tail_of("ab", 3), "ab");
    }

    #[test]
    fn a_background_run_notice_names_the_run_and_its_last_lines() {
        let out = (1..=30).map(|i| format!("line {i}")).collect::<Vec<_>>().join("\n");
        let body = background_notice("npm ci", "s1", "sandbox run finished, exit ?, 21 s (shell ended)", &out);
        assert!(body.starts_with("[Background] sandbox run `npm ci` ended: sandbox run finished, exit ?"), "{body}");
        assert!(body.contains("sandbox_output(session_id=\"s1\")"), "{body}");
        assert!(body.contains("line 11") && body.contains("line 30") && !body.contains("line 10\n"), "{body}");
    }

    #[test]
    fn attachment_links_are_signed() {
        let url = attachment_url_with(4199, "c1", r"C:\box\shot.png", Some("s3cret"));
        let sig = crate::sources::known::media_signature("s3cret", "chat-attachments/c1/shot.png");
        assert_eq!(sig.len(), 32);
        assert_eq!(url, format!("http://127.0.0.1:4199/chat-attachments/~{sig}/c1/shot.png"));
        assert_eq!(url.trim_start_matches("http://127.0.0.1:4199"), crate::sources::known::signed_path_with(Some("s3cret"), "chat-attachments", "c1/shot.png", "c1/shot.png"));
        // The link names only the file, whichever OS wrote the path and whichever runs this.
        for picture in ["/home/p/box/shot.png", "shot.png", r"C:\box/mixed\shot.png", "/home/p/box/shot.png/"] {
            assert_eq!(attachment_url_with(4199, "c1", picture, Some("s3cret")), url, "{picture}");
        }
        // Never a link that climbs out of the chat's folder.
        for picture in ["..", r"C:\box\..", "/home/p/.", ""] {
            assert_eq!(attachment_url_with(4199, "c1", picture, Some("s3cret")), attachment_url_with(4199, "c1", "", Some("s3cret")), "{picture}");
        }
    }

    #[test]
    fn the_relay_enters_the_namespace_of_the_chats_process_that_listens() {
        let listening = BTreeMap::from([(10, vec![3000]), (11, vec![5173, 8080]), (99, vec![5173])]);
        assert_eq!(listener_in(&[10, 11], &listening, 5173), Some(11));
        assert_eq!(listener_in(&[10, 11], &listening, 4000), None, "no process of the chat listens");
        assert_eq!(listener_in(&[10], &listening, 5173), None, "another chat's process is never used");
    }

    #[test]
    fn the_rules_and_the_relay_get_the_same_flag() {
        for open in [false, true] {
            let (rules, relay_walls) = native_walls_for(open);
            assert_eq!(rules, open);
            assert_eq!(relay_walls, relay::Walls::Native { loopback_open: rules });
        }
        // Allowed: the relay reaches the port directly; not allowed on Windows: refused with the fix.
        assert_eq!(relay::way(native_walls_for(true).1, true), Ok(relay::Way::Direct));
        assert_eq!(relay::way(native_walls_for(false).1, true), Err(relay::NO_NATIVE_RELAY.to_string()));
    }

    #[test]
    fn status_shows_the_allow_and_the_weaker_walls_reason() {
        let open = with_local_servers(json!({"ok": true}), true);
        assert_eq!((&open["local_servers"], &open["walls_why"]), (&json!(true), &json!(local_servers::WHY_OPEN)));
        let shut = with_local_servers(json!({"ok": true}), false);
        assert_eq!(shut["local_servers"], false);
        assert!(shut.get("walls_why").is_none());
    }

    // ponytail: uses the real `sandbox-local-servers.json` (app_data_dir has no test redirect on
    // Windows) with a throwaway chat id it removes again; a lost entry only turns an Allow off.
    #[tokio::test]
    async fn a_cleared_sandbox_forgets_its_allow() {
        let conv = format!("chat-allow-{}", crate::api::uuid4());
        let base = std::env::temp_dir().join(format!("ducky-box-allow-{conv}"));
        let api = Api::new(Arc::new(crate::store::http::Repos::new(base.join("data"))), HashMap::new());
        local_servers::set(&conv, true).unwrap();
        assert!(local_servers::allowed(&conv));
        let _ = clear(&api, &conv).await;
        assert!(!local_servers::allowed(&conv), "clearing the sandbox drops its Allow");
        let _ = std::fs::remove_dir_all(base);
    }

    // A walled Windows sandbox with loopback closed, as `local_servers::hint` decides it.
    fn closed_walls(conv_id: &str, output: &str) -> Option<&'static str> {
        (conv_id == "c-walled" && output.contains("failed to start")).then_some(local_servers::NEEDS_LOCAL_PORTS)
    }

    fn allowed_sandbox(_: &str, _: &str) -> Option<&'static str> {
        None
    }

    #[test]
    fn a_walled_cargo_failure_in_sandbox_run_gets_the_loopback_hint() {
        let mut answer = json!({"ok": true, "exit_code": 101, "output": "error: failed to download\nCaused by: thread failed to start"});
        loopback_hint_with("c-walled", &mut answer, closed_walls);
        assert_eq!(answer["hint"], local_servers::NEEDS_LOCAL_PORTS);
        assert_eq!(answer["exit_code"], 101, "the answer itself is unchanged");
        // The error field counts too (a run that failed before any output).
        let mut answer = json!({"ok": false, "error": "curl: thread failed to start"});
        loopback_hint_with("c-walled", &mut answer, closed_walls);
        assert_eq!(answer["hint"], local_servers::NEEDS_LOCAL_PORTS);
    }

    #[test]
    fn a_walled_certificate_failure_on_a_mac_gets_the_trust_hint() {
        let failed = || json!({"ok": false, "exit_code": 60, "output": "curl: (60) SSL certificate problem: unable to get local issuer certificate"});
        let mut answer = failed();
        add_trust_hint_on(true, &mut answer);
        assert_eq!(answer["hint"], walls::macos::TRUST_HINT);
        // A terminal run's answer carries its output as `output_tail` (pip's walled failure).
        let mut ran = json!({"ok": false, "exit_code": 1, "output_tail": "Could not fetch URL https://pypi.org/simple/pip/: There was a problem confirming the ssl certificate: ('OSStatus -26276',) - skipping"});
        add_trust_hint_on(true, &mut ran);
        assert_eq!(ran["hint"], walls::macos::TRUST_HINT, "{ran}");
        // Chromium's refused Mach registration names the limit and the way around it.
        let chromium = "[1215/181421.058459:FATAL:base/apple/mach_port_rendezvous_mac.cc:159] Check failed: kr == KERN_SUCCESS. bootstrap_check_in org.chromium.Chromium.MachPortRendezvousServer.56837: Permission denied (1100)";
        let mut browser = json!({"ok": false, "exit_code": 1, "output_tail": chromium});
        add_trust_hint_on(true, &mut browser);
        assert_eq!(browser["hint"], walls::macos::CHROMIUM_HINT, "{browser}");
        let mut browser_elsewhere = json!({"ok": false, "output_tail": chromium});
        add_trust_hint_on(false, &mut browser_elsewhere);
        assert!(browser_elsewhere.get("hint").is_none());
        assert_eq!(answer["exit_code"], 60, "the answer itself is unchanged");
        let mut elsewhere = failed();
        add_trust_hint_on(false, &mut elsewhere);
        assert!(elsewhere.get("hint").is_none(), "Windows and Linux keep their answers");
        let mut fine = json!({"ok": true, "exit_code": 0, "output": "200"});
        add_trust_hint_on(true, &mut fine);
        assert!(fine.get("hint").is_none());
        let run = body_of("async fn run_command(");
        assert_eq!(run.matches("add_trust_hint(&mut out)").count(), 2, "the traced run and the plain one");
    }

    #[test]
    fn a_failed_walled_browser_run_is_told_what_to_use_instead() {
        let hint = walls::windows::BROWSER_HINT;
        // Edge hung: the run timed out, and only what was stopped names it.
        let mut hung = json!({"ok": false, "error": "command timed out", "stopped": "python.exe, msedge.exe", "hint": "It timed out."});
        add_browser_hint(true, "python draw.py", &mut hung);
        assert_eq!(hung["hint"], format!("It timed out. {hint}"));
        let mut named = json!({"ok": false, "exit_code": 66});
        add_browser_hint(true, "msedge.exe --headless=new", &mut named);
        assert_eq!(named["hint"], hint);
        let mut fine = json!({"ok": true, "exit_code": 0, "output_tail": "msedge.exe"});
        add_browser_hint(true, "msedge.exe", &mut fine);
        let mut elsewhere = json!({"ok": false, "exit_code": 66});
        add_browser_hint(false, "msedge.exe", &mut elsewhere);
        assert!(fine.get("hint").is_none() && elsewhere.get("hint").is_none(), "{fine} {elsewhere}");
        assert_eq!(body_of("async fn run_command(").matches("add_browser_hint(native_windows, command").count(), 2, "the traced run and the plain one");
        assert!(body_of("async fn launch(").contains("add_browser_hint(native, &launched"));
    }

    #[test]
    fn a_failed_walled_run_that_says_access_denied_is_told_to_trace_it() {
        let failed = || json!({"ok": false, "exit_code": 1, "output_tail": "Get-Content : Access is denied."});
        let mut answer = failed();
        add_denied_hint(true, false, &mut answer);
        assert_eq!(answer["hint"], walls::denials::HINT);
        add_denied_hint(true, false, &mut answer);
        assert_eq!(answer["hint"], walls::denials::HINT, "once");
        // The error field counts too, and a hint already there stays first.
        let mut both = json!({"ok": false, "error": "bash: ./x: Permission denied", "hint": "first"});
        add_denied_hint(true, false, &mut both);
        assert_eq!(both["hint"], format!("first {}", walls::denials::HINT));
        // Other words, no walls, a traced run, or a run that worked: no hint.
        for (walled, trace, mut quiet) in [
            (true, false, json!({"ok": false, "exit_code": 1, "output_tail": "file not found"})),
            (false, false, failed()),
            (true, true, failed()),
            (true, false, json!({"ok": true, "output_tail": "Access is denied"})),
        ] {
            add_denied_hint(walled, trace, &mut quiet);
            assert!(quiet.get("hint").is_none(), "{quiet}");
        }
        // sandbox_run's plain run adds it, after the other hints.
        let run = body_of("async fn run_command(");
        let (loopback, denied) = (run.rfind("loopback_hint(conv_id, &mut out);").unwrap(), run.find("add_denied_hint(native_windows, trace, &mut out);").expect("the plain run adds the hint"));
        assert!(loopback < denied, "{run}");
    }

    #[test]
    fn an_allowed_sandbox_gets_no_loopback_hint() {
        let mut answer = json!({"ok": true, "exit_code": 101, "output": "thread failed to start"});
        loopback_hint_with("c-allowed", &mut answer, allowed_sandbox);
        assert!(answer.get("hint").is_none(), "{answer}");
    }

    #[test]
    fn the_callers_own_variable_wins_over_a_fix() {
        let mut given = Map::from_iter([("Cargo_Http_Multiplexing".to_string(), json!("true"))]);
        add_env_fixes(&mut given, &[("CARGO_HTTP_MULTIPLEXING", "false"), ("CARGO_NET_GIT_FETCH_WITH_CLI", "true")]);
        assert_eq!(given["Cargo_Http_Multiplexing"], "true", "the caller's own value stays");
        assert!(!given.contains_key("CARGO_HTTP_MULTIPLEXING"), "no second copy in other case");
        assert_eq!(given["CARGO_NET_GIT_FETCH_WITH_CLI"], "true");
        let mut none = Map::new();
        add_env_fixes(&mut none, &[]);
        assert!(none.is_empty(), "an empty list changes nothing");
    }

    #[test]
    fn two_hints_are_both_kept() {
        let mut answer = json!({"ok": true, "hint": "Sign in first: gh auth login.", "output": "thread failed to start"});
        loopback_hint_with("c-walled", &mut answer, closed_walls);
        let hint = answer["hint"].as_str().unwrap();
        assert!(hint.starts_with("Sign in first: gh auth login."), "the login hint stays first: {hint}");
        assert!(hint.ends_with(local_servers::NEEDS_LOCAL_PORTS), "{hint}");
        add_hint(&mut answer, local_servers::NEEDS_LOCAL_PORTS);
        assert_eq!(answer["hint"].as_str().unwrap().matches(local_servers::NEEDS_LOCAL_PORTS).count(), 1, "never twice");
    }

    /// The body of the first `fn` in this file whose line starts with `head`.
    fn body_of(head: &str) -> &'static str {
        let source = include_str!("mod.rs");
        let start = source.find(head).unwrap_or_else(|| panic!("{head} not found"));
        &source[start..start + source[start..].find("\n}\n").expect("end of the fn")]
    }

    #[test]
    fn the_dashboard_methods_are_in_the_method_table() {
        let table = methods();
        for name in panel::names() {
            assert!(table.contains_key(name), "{name} has no handler");
        }
        for ours in ["sandbox_status", "sandbox_call", "walls_allow_local"] {
            assert!(table.contains_key(ours), "{ours} was dropped");
        }
        // A name in both keeps ours: it is added after the dashboard's.
        let body = body_of("pub fn methods()");
        // (rfind: the comment above `panel::methods()` names it too.)
        assert!(body.find("panel::methods()").unwrap() < body.rfind("walls_allow_local").unwrap(), "{body}");
    }

    #[test]
    fn a_run_with_an_image_goes_to_the_image_runner() {
        let route = include_str!("dispatch.rs");
        let run = &route[route.find("fn run<'a>").unwrap()..];
        let run = &run[..run.find("\n}\n").unwrap()];
        assert!(run.find("super::image_run(").unwrap() < run.find("run_now(").unwrap(), "an image never reaches a host shell: {run}");
        let image = body_of("async fn image_run(");
        assert!(image.find("policy::refusal(").unwrap() < image.find("blocking(").unwrap(), "refused first: {image}");
        assert!(image.contains("BACKGROUND"), "background keeps the BACKGROUND list");
        assert!(body_of("fn image_run_now(").contains("containers::run_named(conv_id, &work, args, caps, vm::production().as_deref(), registry::shared(), container)"));
        for head in ["async fn open_sandbox(", "async fn status("] {
            assert!(body_of(head).contains("with_images("), "{head} says whether images run");
        }
    }

    #[tokio::test]
    async fn stop_background_rejects_unknown_and_accepts_finished_image_run() {
        let api = Arc::new(Api::new(Arc::new(crate::store::http::Repos::new(std::env::temp_dir().join("ducky-stop-bg-test"))), std::collections::HashMap::new()));
        let missing = stop_background(&api, "chat-stop-bg", "image-missing").await;
        assert_eq!(missing["ok"], false);
        {
            let mut runs = locked(&BACKGROUND);
            runs.push((
                "image-done-test".into(),
                Background {
                    conv_id: "chat-stop-bg".into(),
                    started: Instant::now(),
                    result: Some(json!({"ok": true, "exit_code": 0})),
                    output_full: String::new(),
                    container: Some("ducky-run-test".into()),
                },
            ));
        }
        let done = stop_background(&api, "chat-stop-bg", "image-done-test").await;
        assert_eq!(done["ok"], true);
        assert_eq!(done["already_finished"], true);
        locked(&BACKGROUND).retain(|(id, _)| id != "image-done-test");
    }

    #[test]
    fn connect_hooks_connects_the_comparison() {
        assert!(body_of("fn connect_hooks(").contains("panel::connect_changes(resource_control::change_hooks())"));
    }

    #[test]
    fn a_background_run_keeps_its_letter_until_it_ends() {
        let run = body_of("async fn run_command(");
        let held = run.find("hold_letter(conv_id, &sandbox).await").expect("sandbox_run leases the letter");
        assert!(held < run.find("start_background(").unwrap() && held < run.find("MANAGER.spawn(").unwrap(), "leased before anything starts");
        assert!(run.contains("Err(error) => return Ok(fail(error))"), "NO_LETTER goes back as it is");
        assert!(run.find("drop(letter)").unwrap() > run.find("run_agent_command(").unwrap(), "a foreground run holds it to the end");
        let background = body_of("async fn start_background(");
        let task = &background[background.find("tokio::spawn(async move").expect("the run's task")..];
        assert!(task.find("drop(letter)").expect("the task holds the letter") > task.find("run_agent_command(").unwrap(), "held until the run ends");
        assert!(body_of("async fn hold_letter(").contains("walls::drives::for_run(&dir)"), "with the start's other letters, or none");
    }

    #[test]
    fn shut_down_releases_the_letters() {
        assert!(body_of("pub fn shut_down()").contains("walls::shutdown()"));
        let shutdown = body_of("pub async fn shutdown() -> usize {");
        assert!(shutdown.find("teardown::shutdown().await").unwrap() < shutdown.find("blocking(shut_down)").unwrap(), "the letters go after the work on them");
    }

    #[test]
    fn start_up_calls_no_lease_before_the_stale_letters_are_gone() {
        // drives.rs has no list of an earlier run's letters to unmap, so start-up leases none
        // at all: the first lease comes with the first walled run.
        for head in ["pub fn start_up(", "fn connect_hooks(", "pub async fn apply_saved_budgets("] {
            let body = body_of(head);
            assert!(!body.contains("drives::lease") && !body.contains("hold_letter"), "{head} leases a letter");
        }
    }

    /// A test's [`Defer`]: the work runs now, on the caller's thread.
    fn inline(_: String, work: Box<dyn FnOnce() -> Value + Send>) -> Value {
        work()
    }

    #[test]
    fn a_start_after_a_stop_is_a_new_job_and_the_rows_carry_their_generation() {
        let (inv, probe, _) = crate::sandbox::inventory::tests::setup(vm::EngineState::Ready, 1);
        let _watch = inv.watch();
        inv.tick();
        let page = rows::rows(&inv, "", 0, "");
        let generation = page["generation"].as_u64().expect("the rows answer their generation");
        assert!(generation > 0 && generation == rows::generation(Some(&inv)), "{page}");
        // A double click with nothing changed between: one key, so one run.
        let first = tab_op("sandbox_action", "start", "svc-000", &inv);
        assert_eq!(first, tab_op("sandbox_action", "start", "svc-000", &inv));
        // Listing again and finding the same rows (a read's refresh, the timer's) moves nothing.
        relist(&inv);
        relist(&inv);
        assert_eq!(rows::generation(Some(&inv)), generation, "the same rows keep their generation");
        // The stop changed the row: the next Start is its own job, never the first one replayed.
        probe.rows.lock().unwrap()[0].state = "exited".into();
        relist(&inv);
        assert_ne!(first, tab_op("sandbox_action", "start", "svc-000", &inv));
        assert!(rows::generation(Some(&inv)) > generation, "the stop guard sees the rows changed");
        // Every action arm relists when its work ends, and the stop guard compares the rows' own generation.
        let actions = body_of("fn row_actions_with(");
        assert_eq!(actions.matches("relist_shared();").count() + actions.matches("relist(&inv);").count() + actions.matches("relist(inv);").count(), 3, "stop/restart, start, delete");
        assert!(actions.contains("let current = rows::generation(Some(inv));") && actions.contains("seen != current"));
    }

    #[test]
    fn an_image_runs_start_and_restart_are_refused_at_once() {
        for action in ["start", "restart"] {
            let no = one_shot(action, "ducky-chat-a-run-3").expect("refused");
            assert_eq!((&no["ok"], &no["code"], &no["error"]), (&json!(false), &json!("unsupported"), &json!(IMAGE_RUN_ONE_SHOT)), "{action}");
        }
        assert!(one_shot("stop", "ducky-chat-a-run-3").is_none() && one_shot("delete", "ducky-chat-a-run-3").is_none());
        assert!(one_shot("restart", "shop-web-1").is_none(), "only image runs");
        // Answered before any job is deferred: the click itself says no.
        let body = body_of("fn row_actions_with(");
        assert!(body.find("one_shot(&action, &row.name)").unwrap() < body.find("stop_container_row(&row, restart)").unwrap());
    }

    #[test]
    fn a_stop_picked_after_reads_runs_and_a_slow_one_answers_a_job() {
        let (inv, _, _) = crate::sandbox::inventory::tests::setup(vm::EngineState::Ready, 1);
        let _watch = inv.watch();
        inv.tick();
        let picked = rows::generation(Some(&inv));
        // Two reads later (each lists the kinds again), the Stop given that generation still runs.
        relist(&inv);
        relist(&inv);
        let engine = vm::FakeEngine::sleeping();
        let stop = Fields::from_iter([("action".to_string(), json!("stop")), ("row_id".to_string(), json!("svc-000")), ("generation".to_string(), json!(picked))]);
        let answer = row_actions_with("sandbox_action", &stop, Some(&inv), Some(&engine as &dyn vm::Engine), &inline);
        assert_ne!(answer["code"], "stale_generation", "{answer}");
        // A stop that takes long answers its job at once; the job ends done.
        let key = format!("tab-test-slow-{}", std::process::id());
        let started = Instant::now();
        let answer = tab_job(key.clone(), Box::new(|| {
            std::thread::sleep(std::time::Duration::from_millis(400));
            json!({"ok": true, "stopped": true})
        }));
        assert!(started.elapsed() < std::time::Duration::from_secs(1), "answered at once");
        assert_eq!((answer["job"]["id"].clone(), answer["job"]["state"].clone()), (json!(key), json!("running")), "{answer}");
        // A second click while it runs is the same job, never a second run.
        assert_eq!(tab_job(key.clone(), Box::new(|| panic!("ran twice")))["job"]["state"], "running");
        let deadline = Instant::now() + std::time::Duration::from_secs(10);
        while tab_job_status(&key).is_some_and(|job| job["state"] == "running") && Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let job = tab_job_status(&key).expect("kept");
        assert_eq!((job["state"].clone(), job["result"]["stopped"].clone()), (json!("done"), json!(true)), "{job}");
        // A failed one says why.
        let failed = format!("{key}-failed");
        tab_job(failed.clone(), Box::new(|| json!({"ok": false, "error": "no such container"})));
        let deadline = Instant::now() + std::time::Duration::from_secs(10);
        while tab_job_status(&failed).is_some_and(|job| job["state"] == "running") && Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_eq!(tab_job_status(&failed).unwrap()["error"], "no such container");
        // The tab's actions hand their slow work to the job; the panel's job read finds it.
        assert!(body_of("fn row_actions(").contains("&tab_job"));
    }

    #[test]
    fn an_image_runs_delete_is_its_stop_and_ends_the_run() {
        let (inv, probe, _) = crate::sandbox::inventory::tests::setup(vm::EngineState::Ready, 0);
        let chat = format!("chat-run-delete-{}", std::process::id());
        let ps = json!([{"Id": "run-1", "Names": [format!("ducky-{chat}-run-1")], "Image": "busybox", "State": "running", "Labels": {"ducky.chat": chat}}]);
        *probe.rows.lock().unwrap() = rows::parse_ps(&ps.to_string()).unwrap();
        inv.refresh("service");
        let engine = vm::FakeEngine::ready();
        let ran = std::sync::Mutex::new(None);
        let now = |_key: String, work: Box<dyn FnOnce() -> Value + Send>| -> Value {
            *ran.lock().unwrap() = Some(work());
            json!({"ok": true})
        };
        let delete = Fields::from_iter([("action".to_string(), json!("delete")), ("row_id".to_string(), json!("run-1"))]);
        row_actions_with("sandbox_action", &delete, Some(&inv), Some(&engine as &dyn vm::Engine), &now);
        let out = ran.lock().unwrap().take().expect("the delete ran as a job");
        // `stop_container_row`'s path: `stop_image_run`'s answer (removed, the run ended) where
        // this PC has Ducky's VM, `containers::with_live`'s refusal where it has none; never
        // `remove_container`'s (`"kept": "named volumes"`), which left the run's record behind.
        let run_path = out["note"] == json!(IMAGE_RUN_ONE_SHOT) && out["removed"] == true;
        assert!(run_path || out["error"] == json!(containers::NO_ENGINE), "{out}");
        assert!(out.get("kept").is_none(), "{out}");
    }

    #[test]
    fn a_deleted_stacks_and_an_ended_runs_rows_go_before_the_engine_is_asked_again() {
        let (inv, probe, _) = crate::sandbox::inventory::tests::setup(vm::EngineState::Ready, 0);
        let part = |id: &str, chat: &str, project: &str| json!({"Id": id, "Names": [id], "State": "running", "Labels": {"ducky.chat": chat, "com.docker.compose.project": project, "com.docker.compose.service": id}});
        let ps = json!([part("web", "a", "shop"), part("db", "a", "shop"), part("blog", "a", "blog"), part("theirs", "b", "shop"), part("lone", "a", "")]);
        *probe.rows.lock().unwrap() = rows::parse_ps(&ps.to_string()).unwrap();
        inv.refresh("service");
        inv.gone("service", |r| of_stack(r, "a", "shop"));
        let left: Vec<String> = inv.snapshot("service").unwrap().rows.into_iter().map(|r| r.id).collect();
        assert_eq!(left, ["blog", "theirs", "lone"], "that chat's project only");
        // Only after a delete that ended well, and before the relist that may take long.
        for (head, when) in [("fn row_actions_with(", "if out[\"removed\"] == true {"), ("fn stack_project_action(", "if out[\"ok\"] == true && matches!(action.as_str(), \"delete\" | \"remove\") {")] {
            let body = body_of(head);
            let at = body.find(when).unwrap_or_else(|| panic!("{head} drops the rows"));
            let after = &body[at..];
            assert!(after.find("services_gone(").unwrap() < after.find("relist_shared();").unwrap(), "{head}");
        }
    }

    #[test]
    fn a_rows_delete_answers_a_job_at_once() {
        let (inv, _, _) = crate::sandbox::inventory::tests::setup(vm::EngineState::Ready, 1);
        let _watch = inv.watch();
        inv.tick();
        let engine = vm::FakeEngine::sleeping();
        let deferred = std::sync::Mutex::new(Vec::new());
        let held = |key: String, _work: Box<dyn FnOnce() -> Value + Send>| -> Value {
            deferred.lock().unwrap().push(key.clone());
            json!({"ok": true, "job": {"id": key, "state": "running"}})
        };
        let delete = Fields::from_iter([("action".to_string(), json!("delete")), ("row_id".to_string(), json!("svc-000"))]);
        let answer = row_actions_with("sandbox_action", &delete, Some(&inv), Some(&engine as &dyn vm::Engine), &held);
        assert_eq!(answer["job"]["state"], "running", "the remove runs as the tab's job, never on the 30 s call: {answer}");
        assert_eq!(deferred.lock().unwrap().as_slice(), [tab_op("sandbox_action", "delete", "svc-000", &inv).0]);
    }

    #[test]
    fn stop_on_a_container_row_runs_the_containers_stop() {
        let actions = body_of("fn row_actions_with(");
        let stop = actions.find("stop_container_row(&row, restart)").expect("stop and restart arm");
        assert!(actions.find("inv.snapshots().into_iter().flat_map(|s| s.rows).find(|r| r.id == target)").unwrap() < stop, "the row comes from the inventory by row_id");
        assert!(actions[..stop].contains("!stoppable_here(&row)"), "only a lone container row");
        assert!(actions[..stop].contains("stale_generation"));
        let body = body_of("fn stop_container_row(");
        assert!(body.contains("containers::with_live(&row.owner_chat") && body.contains("containers::stop(ctx, &saved)"), "{body}");
        // Without a VM there is no row to click: the arm sits after the disconnected check.
        let start = Fields::from_iter([("action".to_string(), json!("stop")), ("row_id".to_string(), json!("ctr-web"))]);
        assert_eq!(row_actions_with("sandbox_action", &start, None, None, &inline)["code"], "disconnected");
    }

    #[test]
    fn restart_does_not_start_after_a_failed_stop() {
        assert!(body_of("fn stop_container_row(").contains("containers::restart(ctx, &saved)"));
        let source = include_str!("containers.rs");
        let at = source.find("pub fn restart(ctx: &Ctx, name: &str)").expect("containers::restart");
        let restart = &source[at..at + source[at..].find("\n}\n").unwrap()];
        let (stop, start) = (restart.find("stop(ctx, name)?;").expect("a failed stop returns first"), restart.find("start(ctx, name)").unwrap());
        assert!(stop < start, "{restart}");
    }

    #[test]
    fn a_stopped_image_run_ends_now_and_gives_its_share_back() {
        let (conv, id) = ("chat-ended-by-stop", "image-ended-by-stop");
        let held = |id: &str| locked(&BACKGROUND).iter().any(|(run_id, run)| run_id == id && run.result.is_none() && run.container.is_some());
        locked(&BACKGROUND).push((id.into(), Background { conv_id: conv.into(), started: Instant::now(), result: None, output_full: "busy\n".into(), container: Some("ducky-run-1".into()) }));
        assert_eq!(output(conv, id, 0)["running"], true);
        assert!(held(id), "a running image run holds a share");
        // The container is gone: the run has ended, though its `podman run` has not answered.
        ended_by_stop(id);
        let out = output(conv, id, 0);
        assert_eq!((out["running"].clone(), out["exit_code"].clone()), (json!(false), json!(137)), "{out}");
        assert_eq!(out["output"], "busy\n", "what it printed stays readable");
        assert!(!held(id), "its budget share is free");
        // The run's own answer, when it comes, still replaces this one; a second stop changes nothing.
        keep_result(id, "busy\ndone\n".into(), json!({"ok": false, "exit_code": 137, "error": vm::run_image::STOPPED_BY_YOU, "output": "done"}));
        ended_by_stop(id);
        assert_eq!(output(conv, id, 0)["output"], "busy\ndone\n");
        // The budget counts only runs that hold a share, and a stop marks the run only once its
        // container is gone (a failed rm leaves the share held).
        assert!(body_of("async fn image_run(").contains("let active = active_container_runs();"));
        let stop = body_of("pub(crate) async fn stop_background(");
        assert!(stop.contains("if gone {\n            ended_by_stop(session_id);"), "{stop}");
        locked(&BACKGROUND).retain(|(run_id, _)| run_id != id);
    }

    #[test]
    fn stop_with_the_vm_asleep_wakes_nothing() {
        let sleeping = vm::FakeEngine::sleeping();
        assert!(vm_asleep(Some(&sleeping)));
        assert!(vm_asleep(None));
        assert_eq!(sleeping.starts(), 0, "reading the state woke the VM");
        // containers::stop checks the state before any job and never calls ensure_ready.
        let source = include_str!("containers.rs");
        let at = source.find("pub fn stop(ctx: &Ctx, name: &str)").expect("containers::stop");
        let stop = &source[at..at + source[at..].find("\n}\n").unwrap()];
        assert!(!stop.contains("ensure_ready"), "{stop}");
        assert!(stop.find("return Ok(Status::Stopped)").unwrap() < stop.find("job(ctx, \"stop\"").unwrap());
        assert!(body_of("fn stop_container_row(").contains("out[\"note\"] = json!(ASLEEP_STOPPED)"));
    }

    #[test]
    fn setup_for_a_sandbox_set_to_linux_installs_in_its_box() {
        assert_eq!(setup_at(&walls::level::Level::Vm), SetupAt::Box);
        let setup = body_of("async fn setup(conv_id: &str, runtime: &str)");
        let in_box = setup.find("vm::setup_in_box(&cid, &dir, &name)").expect("installs in the box");
        let download = setup.find("runtimes::setup_in(Some(&sandbox_dir), runtime)").unwrap();
        assert!(setup.find("walls::level::level_for(&cid)").unwrap() < in_box && in_box < download, "the box path returns before any download");
        assert!(setup.contains("Err(error) => return Ok(fail(error))"), "the box's refusal is the person's sentence, not a tool failure");
        assert!(setup.contains("json!({\"runtime\": name, \"in_box\": true})"));
    }

    #[test]
    fn setup_for_a_sandbox_with_no_choice_downloads_as_before() {
        assert_eq!(setup_at(&walls::level::Level::Native("processcontainer")), SetupAt::Pc);
        assert_eq!(setup_at(&walls::level::Level::Off), SetupAt::Pc);
    }

    #[test]
    fn setup_for_a_linux_sandbox_without_a_vm_answers_the_fix() {
        let missing = walls::level::Level::Missing("Turn on virtualization.".into());
        assert_eq!(setup_at(&missing), SetupAt::Refused("Turn on virtualization.".into()));
        assert!(body_of("async fn setup(conv_id: &str, runtime: &str)").contains("SetupAt::Refused(fix) => return Ok(fail(fix))"));
    }

    #[test]
    fn opening_a_sandbox_set_to_linux_starts_its_box() {
        assert_eq!(box_at_open(&walls::level::Level::Vm, "ubuntu"), BoxAtOpen::Start);
        // A PC that can't run the box: the fix, and nothing starts.
        let missing = walls::level::Level::Missing("Turn on virtualization.".into());
        assert_eq!(box_at_open(&missing, "ubuntu"), BoxAtOpen::Refused("Turn on virtualization.".into()));
        let open = body_of("async fn open_sandbox(");
        assert!(open.contains("walls::level::level_for(&cid)") && !open.contains("blocking(walls::level::level)"), "{open}");
        // Every level read for one chat is the chat's own.
        assert!(body_of("pub async fn call(").contains("walls::level::level_for(&cid)"));
        assert!(body_of("async fn hold_letter(").contains("walls::level::level_for(&cid)"));
    }

    #[test]
    fn opening_a_sandbox_with_no_choice_starts_no_box_on_a_pc_with_native_walls() {
        assert_eq!(box_at_open(&walls::level::Level::Native("processcontainer"), ""), BoxAtOpen::Nothing);
        // No choice and no walls: `call` already answers the fix; open starts nothing.
        assert_eq!(box_at_open(&walls::level::Level::Missing("fix".into()), ""), BoxAtOpen::Nothing);
        assert_eq!(box_at_open(&walls::level::Level::Off, ""), BoxAtOpen::Nothing);
    }

    #[test]
    fn the_open_answer_names_the_os() {
        let open = body_of("async fn open_sandbox(");
        assert!(open.contains("walls::level::chosen_os(&cid)") && open.contains("out[\"os\"] = json!(os)"), "{open}");
        assert!(open.find("out[\"os\"]").unwrap() < open.find("box_at_open(").unwrap(), "every open names it, box or not");
    }

    #[test]
    fn connect_hooks_connects_the_row_actions() {
        assert!(body_of("fn connect_hooks(").contains("panel::connect_row_actions(row_actions)"));
    }

    #[test]
    fn connect_hooks_connects_the_container_shells() {
        assert!(body_of("fn connect_hooks(").contains("crate::terminals::manager::connect_containers(container_link())"));
        let link = container_link();
        // The rows come from the one inventory, and no started VM is NO_VM, never a start.
        assert!(body_of("fn container_link(").contains("rows::container_rows(&inv)"));
        if vm::engine::started().is_none() {
            assert_eq!((link.podman)().unwrap_err(), crate::terminals::manager::NO_VM);
            assert_eq!((link.shell_of)("c").unwrap_err(), crate::terminals::manager::NO_VM);
            assert!((link.hold)().is_none());
        }
    }

    #[test]
    fn a_stack_row_s_project_id_finds_its_action_and_clear_takes_the_chats_containers() {
        // rows -> the tab's id `stack:<chat>/<project>` -> the project's action (L3 sent `stack:/…`).
        let ps = json!([{"Id": "c1", "Names": ["ducky-acc2d4d4-shop-web-1"], "State": "running", "Labels": {"com.docker.compose.project": "ducky-acc2d4d4-shop"}}]).to_string();
        let owners = [("ducky-acc2d4d4-shop".to_string(), "acc2d4d4-l3".to_string())];
        let row = rows::with_stack_owners(rows::parse_ps(&ps).unwrap(), &owners).remove(0);
        let detail: Value = serde_json::from_str(&row.detail).unwrap();
        let id = format!("{}/{}", row.owner_chat, detail["project"].as_str().unwrap());
        assert_eq!(id, "acc2d4d4-l3/ducky-acc2d4d4-shop");
        let owns = |chat: &str, project: &str| owners.iter().any(|(p, c)| c == chat && p == project);
        let record: Defer = &|key: String, _work: Box<dyn FnOnce() -> Value + Send>| json!({"ok": true, "job": {"id": key}});
        let args = Fields::from_iter([("chat_id".to_string(), json!("acc2d4d4-l3"))]);
        let out = stack_project_action(&args, &id, "stop", "", "k".into(), record, &owns);
        assert_ne!(out["code"], "not_found", "{out}");
        // The agent's clear takes the chat's stacks and Kubernetes-file pods before the rest.
        let clear = body_of("async fn clear(api: &Arc<Api>, conv_id: &str)");
        assert!(clear.find("clear_containers(&cid)").unwrap() < clear.find("teardown::chat(").unwrap());
        let containers = body_of("fn clear_containers(");
        assert!(containers.contains("vm::stacks::clear_live(conv_id") && containers.contains("vm::kube_play::clear("), "the stack and kube code's own clears");
    }

    #[test]
    fn a_pod_row_acts_on_its_chats_own_pod_and_a_clear_waits_for_its_containers() {
        let keys = Mutex::new(Vec::<String>::new());
        let record: Defer = &|key: String, _work: Box<dyn FnOnce() -> Value + Send>| {
            keys.lock().unwrap().push(key.clone());
            json!({"ok": true, "job": {"id": key, "state": "running"}})
        };
        let owners = [("ducky-ab-web-pod".to_string(), "chat-a".to_string())];
        let args = |asker: &str| Fields::from_iter([("chat_id".to_string(), json!(asker))]);
        let out = pod_action(&args("chat-a"), "chat-a/ducky-ab-web-pod", "stop", "k1".into(), record, &owners);
        assert_eq!(out["ok"], true, "{out}");
        // Another chat asking, a pod no file of the chat made, another chat's id, a malformed id.
        for (asker, id) in [("chat-b", "chat-a/ducky-ab-web-pod"), ("chat-a", "chat-a/other-pod"), ("chat-b", "chat-b/ducky-ab-web-pod"), ("chat-a", "chat-a")] {
            assert_eq!(pod_action(&args(asker), id, "stop", "k".into(), record, &owners)["code"], "not_found", "{asker} {id}");
        }
        assert_eq!(pod_action(&args("chat-a"), "chat-a/ducky-ab-web-pod", "remove", "k".into(), record, &owners)["code"], "unsupported");
        assert_eq!(keys.lock().unwrap().len(), 1, "one job, only for the chat's own pod");
        assert_eq!(pod_args("restart", "p"), ["pod", "restart", "p"]);
        let action = body_of("fn pod_action(");
        assert!(action.find("pod_start_refusal(").unwrap() < action.find("pod_args(&action, &pod)").unwrap(), "the rule is asked before the start");
        // A pod's container row is the pod's: owned and not the infra one.
        let row = |owner: &str, detail: Value| inventory::Row { id: "x".into(), kind: "service".into(), name: "n".into(), owner_chat: owner.into(), state: "running".into(), detail: detail.to_string() };
        assert_eq!(pod_of(&row("chat-a", json!({"pod": "p"}))), Some("p".to_string()));
        assert_eq!(pod_of(&row("", json!({"pod": "p"}))), None, "nobody's pod is no one's to act on");
        assert_eq!(pod_of(&row("chat-a", json!({"pod": "p", "infra": true}))), None);
        assert!(body_of("fn row_actions_with(").contains("target.strip_prefix(POD_ROW)"));
        // A clear waits for the chat's stack and pod containers, never another chat's or a lone one.
        let rows = [row("chat-a", json!({"project": "shop"})), row("chat-a", json!({"pod": "p", "infra": true})), row("chat-a", json!({})), row("chat-b", json!({"project": "x"}))];
        assert_eq!(cleared_left(&rows, "chat-a").len(), 2);
        let clear = body_of("async fn clear(api: &Arc<Api>, conv_id: &str)");
        assert!(clear.find("clear_containers(&cid)").unwrap() < clear.find("settle_cleared(&cid)").unwrap());
    }

    /// Podman with one pod, whose infra container is on `mode`.
    struct PodVm(&'static str, Mutex<usize>);
    impl vm::Commands for PodVm {
        fn run(&self, _: &vm::OperationKey, _: &vm::OwnerKey, job: &vm::JobSpec) -> vm::VmResult<vm::JobResult> {
            *self.1.lock().unwrap() += 1;
            let said = if job.args[0] == "pod" { "0123abcd\n" } else { self.0 };
            Ok(vm::JobResult { exit_code: if said.is_empty() { 125 } else { 0 }, stdout: said.as_bytes().to_vec(), stderr: Vec::new() })
        }
    }
    impl vm::Health for PodVm {
        fn state(&self) -> vm::EngineState {
            vm::EngineState::Ready
        }
    }
    impl vm::Storage for PodVm {}
    impl vm::Capacity for PodVm {}
    impl vm::Services for PodVm {}
    impl vm::Recovery for PodVm {}
    impl vm::Installer for PodVm {}

    #[test]
    fn a_pod_starts_only_on_an_open_rule_and_the_closed_home_network() {
        use net_rules::BuildNetwork;
        let ask = |mode: &'static str, network: BuildNetwork| {
            let engine = PodVm(mode, Mutex::new(0));
            let said = pod_start_refusal(&engine, "chat-a", "web-pod", || network);
            let asked = *engine.1.lock().unwrap();
            (said, asked)
        };
        assert_eq!(ask("bridge", BuildNetwork::Open).0, None);
        let (ruled, asked) = ask("bridge", BuildNetwork::None);
        assert!(ruled.unwrap().contains("allows no network"));
        assert_eq!(asked, 0, "a rule refuses before the VM is asked");
        assert!(ask("slirp4netns:port_handler=x", BuildNetwork::Open).0.unwrap().contains("closed the home network"));
        assert!(ask("", BuildNetwork::Open).0.unwrap().contains("could not be read"), "an unread network is no yes");
    }

    #[test]
    fn a_project_row_action_is_one_tab_job_and_another_chats_project_is_not_found() {
        let keys = Mutex::new(Vec::<String>::new());
        let record: Defer = &|key: String, _work: Box<dyn FnOnce() -> Value + Send>| {
            keys.lock().unwrap().push(key.clone());
            json!({"ok": true, "job": {"id": key, "state": "running"}})
        };
        let owns = |chat: &str, project: &str| chat == "chat-a" && project == "ducky-1234abcd-shop";
        let args = |chat: &str| Fields::from_iter([("chat_id".to_string(), json!(chat))]);
        let linux = vm::refusal_here(vm::Later::Stacks);
        for action in ["start", "stop", "restart", "remove"] {
            let out = stack_project_action(&args("chat-a"), "chat-a/ducky-1234abcd-shop", action, "", format!("k-{action}"), record, &owns);
            match linux {
                Some(why) => assert_eq!((&out["code"], &out["error"]), (&json!("unsupported"), &json!(why)), "{out}"),
                None => assert_eq!(out["job"]["id"], format!("k-{action}"), "{out}"),
            }
        }
        let made = keys.lock().unwrap().len();
        assert_eq!(made, if linux.is_some() { 0 } else { 4 }, "one job per click");
        // Another chat asking, a project the chat doesn't own, or a malformed id: not found, no job.
        for (asker, id) in [("chat-b", "chat-a/ducky-1234abcd-shop"), ("chat-a", "chat-a/someone-elses"), ("chat-a", "chat-a"), ("chat-a", "/x")] {
            let out = stack_project_action(&args(asker), id, "stop", "", "k".into(), record, &owns);
            assert_eq!(out["code"], "not_found", "{asker} {id}: {out}");
        }
        assert_eq!(keys.lock().unwrap().len(), made);
        // `sandbox_action` sends a `stack:` id here (after the VM check, like a row) and serves remove.
        let body = body_of("fn row_actions_with(");
        assert!(body.contains("target.strip_prefix(STACK_ROW)") && body.contains("stack_project_action(args, id, &action, \"\", op.0.clone(), defer, &owns_stack)"));
        // A stack's service row: its own start, stop and restart, before the lone-container stop.
        let routed = body.find("stack_service(&row)").expect("service rows of a stack are routed");
        assert!(routed < body.find("if !stoppable_here(&row)").unwrap() && body.contains("stack_project_action(args, &id, &action, &service, op.0.clone(), defer, &owns_stack)"));
        let service = stack_project_action(&args("chat-a"), "chat-a/ducky-1234abcd-shop", "stop", "web", "k-web".into(), record, &owns);
        if linux.is_none() {
            assert_eq!(service["job"]["id"], "k-web", "{service}");
        }
        assert!(body.contains("\"start\" | \"delete\" | \"remove\" | \"stop\" | \"restart\""));
        assert!(body_of("fn stack_project_action(").contains("vm::stacks::stack_action(ctx, &project, &action, &service)"), "the stack code's own path");
    }

    #[test]
    fn an_unknown_row_action_is_unsupported() {
        let pause = Fields::from_iter([("action".to_string(), json!("pause")), ("row_id".to_string(), json!("svc-1"))]);
        let answer = row_actions_with("sandbox_action", &pause, None, None, &inline);
        assert_eq!(answer["code"], "unsupported");
        assert!(answer["error"].as_str().unwrap().contains("pause"), "{answer}");
        assert_eq!(row_actions_with("sandbox_frobnicate", &Fields::new(), None, None, &inline)["code"], "unsupported");
    }

    #[test]
    fn a_row_action_without_a_vm_is_disconnected() {
        let start = Fields::from_iter([("action".to_string(), json!("start")), ("row_id".to_string(), json!("svc-1"))]);
        let image = Fields::from_iter([("id".to_string(), json!("sha256:abc"))]);
        for (name, args) in [("sandbox_action", &start), ("sandbox_image_remove", &image), ("sandbox_vm_stop", &Fields::new())] {
            let answer = row_actions_with(name, args, None, None, &inline);
            assert_eq!(answer["code"], "disconnected", "{name}: {answer}");
            assert_eq!(answer["ok"], false);
        }
        // The owner is read from the row, never from the caller.
        let body = body_of("fn row_actions_with(");
        assert!(body.contains("OwnerKey::new(row.owner_chat.clone(), row.owner_chat.clone())") && !body.contains("text(args, \"conv_id\")"));
    }

    #[test]
    fn a_walled_git_login_failure_in_sandbox_run_gets_the_hint() {
        let mut answer = json!({"ok": true, "exit_code": 128, "output": "fatal: could not read Username for 'https://github.com': terminal prompts disabled"});
        add_login_hint(&mut answer);
        assert_eq!(answer["hint"], policy::LOGIN_HINT);
        let mut fine = json!({"ok": true, "exit_code": 0, "output": "Everything up-to-date"});
        add_login_hint(&mut fine);
        assert!(fine.get("hint").is_none());
        let run = body_of("async fn run_command(");
        assert!(run.find("add_login_hint(&mut out)").unwrap() < run.find("loopback_hint(conv_id, &mut out)").unwrap(), "the login hint comes first");
        assert!(body_of("async fn start_background(").contains("policy::login_hint("), "background runs get it too");
    }

    #[test]
    fn with_no_walls_only_status_setup_clear_and_open_answer() {
        let missing = walls::level::Level::Missing("Turn on the walls.".into());
        for name in CALLS {
            let refused = refused_without_walls(name, &missing);
            if OPEN_WITHOUT_WALLS.contains(&name) {
                assert!(refused.is_none(), "{name} still answers");
            } else {
                let refused = refused.unwrap_or_else(|| panic!("{name} ran with no walls"));
                assert_eq!(refused["error"], "Turn on the walls.");
                assert_eq!(refused["refused_by"], "walls");
            }
        }
        for level in [walls::level::Level::Native("processcontainer"), walls::level::Level::Vm] {
            assert!(CALLS.iter().all(|name| refused_without_walls(name, &level).is_none()));
        }
        let call = body_of("pub async fn call(");
        assert!(call.find("refused_without_walls(").unwrap() < call.find("dispatch::route(").unwrap());
    }

    #[test]
    fn open_on_vm_walls_starts_the_box_and_says_so() {
        let open = body_of("async fn open_sandbox(");
        assert!(open.contains("vm::start_box(&cid, &dir)") && open.contains("out[\"walls\"] = json!(\"vm\")"), "{open}");
        assert!(!body_of("async fn status(").contains("start_box"), "status never wakes the VM");
        assert!(body_of("fn connect_hooks(").contains("walls::level::connect_vm(vm_req)"));
        // One reading of the engine's state: a VM that doesn't answer is no PC without virtualization.
        assert!(body_of("fn vm_req(").contains("vm::req_from("));
    }

    /// Every `pub fn connect_*` hook under sandbox/ is called outside tests, unless it waits for
    /// an owner named here.
    #[test]
    fn every_connect_hook_has_a_caller() {
        // ponytail: hooks whose production argument doesn't exist on main yet.
        const WAITING: [&str; 2] = [
            "connect_sources", // DEFAULT_SOURCES serve until an owner has live rows
            "connect_login",   // Registry's method for the panel's Images service
        ];
        fn walk(dir: &Path, out: &mut Vec<(PathBuf, String)>) {
            for entry in std::fs::read_dir(dir).unwrap().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    walk(&path, out);
                } else if path.extension().is_some_and(|e| e == "rs") {
                    let text = std::fs::read_to_string(&path).unwrap();
                    let code = text.split("#[cfg(test)]\nmod tests").next().unwrap_or_default().to_string();
                    out.push((path, code));
                }
            }
        }
        let mut files = Vec::new();
        walk(&Path::new(env!("CARGO_MANIFEST_DIR")).join("src"), &mut files);
        let sandbox = Path::new(env!("CARGO_MANIFEST_DIR")).join("src").join("sandbox");
        let mut hooks = Vec::new();
        for (path, code) in files.iter().filter(|(path, _)| path.starts_with(&sandbox)) {
            for rest in code.split("pub fn connect_").skip(1) {
                let name = format!("connect_{}", rest.split('(').next().unwrap_or_default());
                hooks.push((path.clone(), name));
            }
        }
        assert!(hooks.len() > 10, "found {hooks:?}");
        let missing: Vec<_> = hooks
            .iter()
            .filter(|(_, name)| !WAITING.contains(&name.as_str()))
            .filter(|(_, name)| {
                let calls: usize = files.iter().map(|(_, code)| code.matches(&format!("{name}(")).count() - code.matches(&format!("fn {name}(")).count()).sum();
                calls == 0
            })
            .collect();
        assert!(missing.is_empty(), "hooks nobody calls: {missing:?}");
    }

    #[test]
    fn start_up_runs_each_hook_once() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static ONCE: std::sync::Once = std::sync::Once::new();
        static RUNS: AtomicUsize = AtomicUsize::new(0);
        fn hooks(_: &Arc<Api>) {
            RUNS.fetch_add(1, Ordering::SeqCst);
        }
        let base = std::env::temp_dir().join(format!("ducky-box-startup-{}", crate::api::uuid4()));
        let api = Api::new(Arc::new(crate::store::http::Repos::new(base)), HashMap::new());
        start_up_with(&ONCE, &api, hooks);
        start_up_with(&ONCE, &api, hooks);
        assert_eq!(RUNS.load(Ordering::SeqCst), 1, "two start-ups connect the hooks once");
        assert!(body_of("pub fn start_up(api: &Arc<Api>) {").contains("start_up_with(&START_UP, api, connect_hooks)"));
    }

    #[test]
    fn start_up_goes_on_with_what_was_left_on_and_waits_for_none_of_it() {
        assert!(body_of("fn connect_hooks(api: &Arc<Api>) {").contains("rt.spawn(start_what_was_left_on(Arc::clone(api)));"), "on its own task");
        let body = body_of("async fn start_what_was_left_on(api: Arc<Api>) {");
        for start in ["blocking(vm::snapshot::settle_at_start)", "notices::watch_containers();", "publish::follow_containers();", "cli::listen(&api);", "cleanup_schedule::start();", "autostart::start();", "stack_jobs::start_clock();", "blocking(file_sync::resume)", "models::resume().await;", "engine_door::at_start().await;", "ssh_door::at_start().await;"] {
            assert!(body.contains(start), "start_up must call {start}");
        }
    }

    #[test]
    fn start_up_names_the_walls_and_the_monitor() {
        let body = body_of("fn connect_hooks(api: &Arc<Api>) {");
        for hook in ["walls::connect();", "resource_control::connect_monitor(Arc::clone(api));", "check::connect_production();", "vm::idle::check_left_running_soon();"] {
            assert!(body.contains(hook), "start_up must call {hook}");
        }
        // The check's own process connects the same three, with no app and no Api.
        let check = body_of("pub(crate) fn connect_for_check() {");
        for hook in ["walls::connect();", "check::connect_production();", "walls::level::connect_vm(vm_req);"] {
            assert!(check.contains(hook), "connect_for_check must call {hook}");
        }
        // Starts nothing that measures or blocks.
        assert!(!body.contains("level::level()") && !body.contains("level_async"), "{body}");
    }

    // ponytail: a source check, not a live run: `project_services::operations()` opens the real
    // job journal in app data (no test redirect on Windows) and would rewrite the person's.
    #[test]
    fn apply_saved_budgets_connects_the_agent_tools_runner() {
        assert!(body_of("pub async fn apply_saved_budgets(api: &Arc<Api>) {").contains("project_services::operations();"));
        assert!(body_of("fn connect_hooks(api: &Arc<Api>) {").contains("apply_saved_budgets(&api).await"), "start_up runs it");
        // operations() is what connects the agent tools (`agent_actions::operations()` is Some after it).
        let services = include_str!("project_services.rs");
        assert!(services.contains("agent_actions::connect_operations(Arc::clone(&ops));"));
    }

    #[test]
    fn the_budgets_are_set_before_the_runner() {
        let body = body_of("pub async fn apply_saved_budgets(api: &Arc<Api>) {");
        // `take_effect` sets the heavy-job slots, the box and cluster rows and the idle time
        // (its own test in settings.rs names each).
        let saved = body.find("settings::take_effect_since(&saved, since)").expect("start-up puts the saved settings to work");
        let counted = body.find("let since = vm::idle::applied();").expect("start-up counts the idle applies");
        assert!(counted < body.find("settings::load(api)").unwrap(), "counted before the read, so an apply during it wins");
        let runner = body.find("project_services::operations();").expect("the runner is opened");
        assert!(saved < runner, "the runner opens with the saved budgets");
        assert!(!body.contains("settings::load(api).await?"), "a failed settings read still connects the runner");
    }

    #[test]
    fn shutdown_goes_through_teardown() {
        let body = body_of("pub async fn shutdown() -> usize {");
        assert!(body.contains("teardown::shutdown().await"), "{body}");
    }

    #[test]
    fn a_clear_ends_the_chats_work_before_removing_the_folder() {
        let body = body_of("async fn clear(api: &Arc<Api>, conv_id: &str)");
        let ended = body.find("teardown::chat(Some(api), conv_id, teardown::Why::Clear)").expect("clear calls teardown::chat");
        let removed = body.find("paths::remove_tree(").expect("clear removes the folder");
        assert!(ended < removed, "the chat's work ends before its folder goes");
        // teardown::chat answers a Value, never an Err: no `?` there can skip the removal.
        assert!(!body.contains("teardown::Why::Clear).await?"), "a teardown part never stops the removal");
        assert!(body.contains("let mut answer = teardown::chat"), "teardown's counts are the clear's answer");
    }

    /// An inventory that listed chat-a's stack service and cluster and chat-b's container.
    fn two_chats_rows() -> (Arc<inventory::Inventory>, Arc<inventory::tests::FakeProbe>) {
        let row = |id: &str, kind: &str, chat: &str| inventory::Row { id: id.into(), kind: kind.into(), name: id.into(), owner_chat: chat.into(), state: "running".into(), ..Default::default() };
        let probe = inventory::tests::FakeProbe::listing(vec![row("shop-web", "service", "chat-a"), row("k1", "cluster", "chat-a"), row("blog", "service", "chat-b")]);
        let inv = inventory::Inventory::new(probe.clone(), inventory::KINDS, inventory::tests::fake_clock().0);
        inv.set_pace(None);
        for kind in inv.kinds() {
            inv.refresh(&kind);
        }
        (inv, probe)
    }

    #[test]
    fn a_clear_drops_the_chats_rows_of_each_kind() {
        let (inv, probe) = two_chats_rows();
        let before = Listed { apps: vec!["app:chat-a/vite".into()], ..listed_rows(Some(&inv), "chat-a") };
        assert_eq!(before.engine.len(), 2, "only chat-a's: {:?}", before.engine);
        probe.rows.lock().unwrap().retain(|r| r.owner_chat != "chat-a");
        let mut gone = rows_gone(Some(&inv), &before, &[], false);
        gone.sort();
        assert_eq!(gone, ["app:chat-a/vite", "k1", "shop-web"]);
        let left: Vec<String> = inv.snapshots().into_iter().flat_map(|s| s.rows).map(|r| r.id).collect();
        assert_eq!(left, ["blog"], "the service and the cluster list both dropped them, with no wait for the next tick");
        // What the engine still lists, and an app still running, are not called gone.
        let kept = Listed { engine: vec![("service".into(), "blog".into())], apps: vec!["app:chat-b/api".into()] };
        assert!(rows_gone(Some(&inv), &kept, &["app:chat-b/api".to_string()], false).is_empty());
        // The clear lists what was there before it removes anything, and relists after the teardown.
        let body = body_of("async fn clear(api: &Arc<Api>, conv_id: &str)");
        assert!(body.find("listed_rows(").unwrap() < body.find("clear_containers(&cid)").unwrap());
        assert!(body.find("teardown::chat(").unwrap() < body.find("rows_gone(").unwrap());
        assert!(body.contains("forget_size(conv_id)") && body.contains("answer[\"gone\"]"));
    }

    #[test]
    fn a_clear_names_the_lone_containers_it_keeps() {
        let (inv, probe) = two_chats_rows();
        {
            let mut rows = probe.rows.lock().unwrap();
            rows.iter_mut().find(|r| r.id == "shop-web").unwrap().detail = json!({"project": "shop"}).to_string();
            let box_row = inventory::Row { id: "box".into(), kind: "service".into(), name: "box".into(), owner_chat: "chat-a".into(), detail: json!({"box": true}).to_string(), ..Default::default() };
            let mine = inventory::Row { id: "mine".into(), kind: "service".into(), name: "mine".into(), owner_chat: "chat-a".into(), state: "running".into(), ..Default::default() };
            rows.extend([box_row, mine]);
        }
        // A sleeping VM is not asked, so the container made since the last listing is not known.
        let calls = probe.calls();
        assert!(!containers_kept(Some(&inv), "chat-a", true).iter().any(|name| name.starts_with("mine")));
        assert_eq!(probe.calls(), calls);
        // Never the stack's, the box's, the cluster's or another chat's.
        assert_eq!(containers_kept(Some(&inv), "chat-a", false), ["mine (running)"]);
        assert!(containers_kept(None, "chat-a", false).is_empty());
        let clear = body_of("async fn clear(api: &Arc<Api>, conv_id: &str)");
        assert!(clear.find("teardown::chat(").unwrap() < clear.find("containers_kept(").unwrap(), "asked once everything else ended");
    }

    #[test]
    fn a_clear_with_the_vm_asleep_never_wakes_it() {
        let (inv, probe) = two_chats_rows();
        let before = Listed { apps: vec!["app:chat-a/vite".into()], ..listed_rows(Some(&inv), "chat-a") };
        let calls = probe.calls();
        *probe.engine.lock().unwrap() = vm::EngineState::Sleeping;
        assert_eq!(rows_gone(Some(&inv), &before, &[], true), ["app:chat-a/vite"], "the VM's rows stay saved until it is up");
        assert_eq!(probe.calls(), calls, "a sleeping VM was asked for its rows");
        assert!(inv.snapshot("service").unwrap().stale, "and they are listed again then");
        let body = body_of("async fn clear(api: &Arc<Api>, conv_id: &str)");
        assert!(body.find("vm_asleep(").unwrap() < body.find("rows_gone(").unwrap(), "the VM's state is read first");
        // No VM on this PC at all: the apps alone.
        assert_eq!(rows_gone(None, &before, &[], true), ["app:chat-a/vite"]);
    }

    #[test]
    fn clearing_a_never_opened_sandbox_asks_the_vm_nothing() {
        let body = body_of("async fn clear(api: &Arc<Api>, conv_id: &str)");
        let plain = body.find("if !blocking(move || folder.is_dir()).await? && programs::of(conv_id).is_empty() {").expect("clear checks the sandbox exists");
        let ended = body.find("teardown::chat(").unwrap();
        assert!(plain < ended, "the no-sandbox answer comes before teardown (which asks the VM for the box)");
        let answer = &body[plain..ended];
        assert!(answer.contains(r#"json!({"ok": true, "worktrees_removed": [], "could_not_remove": []})"#), "Python's three fields");
        assert!(!answer.contains("box_error") && !answer.contains("vm::"));
    }

    #[test]
    fn an_attachment_link_without_a_chat_is_unchanged() {
        assert_eq!(attachment_url_with(4199, "", "shot.png", Some("s3cret")), "http://127.0.0.1:4199/chat-attachments//shot.png");
    }

    #[test]
    fn without_a_secret_the_link_is_plain() {
        assert_eq!(attachment_url_with(4199, "c1", "shot.png", None), "http://127.0.0.1:4199/chat-attachments/c1/shot.png");
    }

    #[test]
    fn every_method_here_is_in_the_contract() {
        for name in methods().keys() {
            assert!(crate::api::router::in_contract(name), "{name} is not in api_contract.json");
        }
    }

    #[test]
    fn a_reused_shell_goes_back_to_work_first() {
        assert_eq!(from_work("powershell", r"C:\it's\work", "npm ci"), r"Set-Location -LiteralPath 'C:\it''s\work'; npm ci");
        assert_eq!(from_work("bash", r"C:\box\work", "npm ci"), "cd -- C:/box/work && npm ci");
        // A reused Linux box shell goes back by the box's path, never the host's.
        let host = r"C:\ProgramData\UEFN-Ducky-S-1\sandboxes\c1\work";
        assert_eq!(start_line(true, true, "bash", host, "echo hi"), vm::shell::from_work_in_box("echo hi"));
        assert!(!start_line(true, true, "bash", host, "echo hi").contains("C:"));
        assert_eq!(start_line(true, false, "bash", host, "ls"), from_work("bash", host, "ls"));
        assert_eq!(start_line(false, true, "bash", host, "ls"), "ls", "a new shell starts in work/ already");
    }

    #[test]
    fn a_port_a_program_tree_listens_on_is_its_own_and_no_other() {
        let listening = BTreeMap::from([(7, vec![4300, 4301]), (99, vec![5000])]);
        assert_eq!(ports_owned(vec![4301], &[5, 7], &listening), vec![4301, 4300], "given first, then the rest it binds");
        assert_eq!(ports_owned(vec![4302], &[5, 7], &listening), vec![4300, 4301], "a handed-out port nothing bound is not its");
        assert_eq!(ports_owned(vec![5000], &[7], &listening), vec![4300, 4301], "another tree's port is not its");
        assert_eq!(ports_owned(vec![], &[], &listening), Vec::<i64>::new());
    }

    #[test]
    fn a_vm_start_says_what_it_stopped() {
        let told = json!({"started_again": ["shop-web"], "still_stopped": [], "note": "Started again: shop-web."});
        assert_eq!(with_told(json!({"ok": true}), Some(told)), json!({"ok": true, "started_again": ["shop-web"], "still_stopped": [], "note": "Started again: shop-web."}));
        assert_eq!(with_told(json!({"ok": true}), None), json!({"ok": true}), "nothing stopped, nothing said");
    }

    #[test]
    fn a_clusters_opened_port_is_served() {
        assert_eq!(cluster_ports(&[json!({"local": 8080}), json!({"local": null}), json!({"local": 70_000})]), [8080]);
    }

    #[test]
    fn a_start_gets_the_saved_variables_and_its_own_win() {
        let git = vec![("GIT_AUTHOR_NAME".to_string(), "Ada".to_string()), ("MODE".to_string(), "saved".to_string())];
        let mut given = Map::from_iter([("MODE".to_string(), json!("mine"))]);
        assert!(add_saved(&format!("no-keys-{}", crate::api::uuid4()), &mut given, git).is_empty());
        assert_eq!((&given["MODE"], &given["GIT_AUTHOR_NAME"]), (&json!("mine"), &json!("Ada")));
        // A key must never stand in an argument: those are recorded and shown.
        let body = body_of("async fn launch(");
        assert!(body.find("fill(arg, &given)").unwrap() < body.find("add_saved(").unwrap());
    }

    #[test]
    fn an_opened_port_is_served() {
        let opened = |chat: &str| if chat == "c1" { vec![61544, 18080] } else { Vec::new() };
        assert_eq!(served("c1", vec![4300], vec![18080], opened), [4300, 18080, 61544], "each once");
        assert!(body_of("async fn served_ports(").contains("publish::open_ports(chat)"), "the list the relay asks too");
    }

    #[test]
    fn a_closed_port_is_not() {
        let open = std::cell::RefCell::new(vec![61544]);
        let ask = || served("c1", vec![4300], Vec::new(), |_| open.borrow().clone());
        assert_eq!(ask(), [4300, 61544]);
        open.borrow_mut().clear();
        assert_eq!(ask(), [4300], "gone with the next question");
    }

    #[test]
    fn another_chats_port_is_not() {
        let opened = |chat: &str| if chat == "c2" { vec![61544] } else { Vec::new() };
        assert!(served("c1", Vec::new(), Vec::new(), opened).is_empty());
        assert_eq!(served("c2", Vec::new(), Vec::new(), opened), [61544]);
    }

    #[test]
    fn ports_fill_arguments() {
        let values = Map::from_iter([("PORT".to_string(), json!("8123"))]);
        assert_eq!(fill("--port=%PORT%", &values), "--port=8123");
    }

    #[tokio::test]
    async fn a_shell_sitting_in_a_sandbox_goes_before_its_folder_and_no_other_shell_does() {
        let base = std::env::temp_dir().join(format!("ducky-box-shells-{}", crate::api::uuid4()));
        let (sandbox, other) = (base.join("box"), base.join("other"));
        std::fs::create_dir_all(sandbox.join("work")).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        let api = Api::new(Arc::new(crate::store::http::Repos::new(base.join("data"))), HashMap::new());
        let (work, elsewhere) = (sandbox.join("work").to_string_lossy().into_owned(), other.to_string_lossy().into_owned());
        let inside = MANAGER.spawn(&api, "bash", &work, "sandbox", false, "chat-box-shells", false, false, true, &[]).await;
        let outside = MANAGER.spawn(&api, "bash", &elsewhere, "sandbox", false, "chat-box-shells", false, false, true, &[]).await;
        let (inside, outside) = (inside["session_id"].as_str().unwrap().to_string(), outside["session_id"].as_str().unwrap().to_string());
        // Its prompt is out: a process opens its current folder as it starts, a moment after
        // the spawn returns, and only then does Windows hold the folder.
        for _ in 0..100 {
            if MANAGER.get(&inside).is_some_and(|shell| !shell.tail(200).is_empty()) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(MANAGER.get(&inside).is_some_and(|shell| shell.is_alive()), "the shell in the sandbox runs");
        if cfg!(windows) {
            // The bug (Dec 12 2026): Windows keeps a folder that is a live shell's current folder.
            assert!(!paths::remove_tree(&sandbox).is_empty(), "work stays while its shell runs");
        }
        // teardown's own rule for a chat's terminals (Dec 12 2026: `sandbox_clear` answered
        // could_not_remove [work] until that terminal was closed by hand).
        let (closer, folder) = (Arc::clone(&api), sandbox.clone());
        let shells = blocking(move || MANAGER.close_where(&closer, |cwd| teardown::is_chats(cwd, &folder))).await.unwrap();
        for _ in 0..50 {
            if shells.iter().all(|shell| !shell.is_alive()) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(paths::remove_tree(&sandbox), Vec::<String>::new());
        assert!(MANAGER.get(&inside).is_none(), "the shell in the sandbox is closed");
        assert!(MANAGER.get(&outside).is_some_and(|shell| shell.is_alive()), "a shell elsewhere keeps running");
        MANAGER.kill(&api, &outside, false);
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn the_latest_launch_of_each_name_wins_in_first_seen_order() {
        let events = [json!({"kind": "launch", "name": "a", "at": 1}), json!({"kind": "launch", "name": "b", "at": 2}), json!({"kind": "launch", "name": "a", "at": 3})];
        let got: Vec<(String, i64)> = launches(&events).into_iter().map(|(name, e)| (name, e["at"].as_i64().unwrap())).collect();
        assert_eq!(got, vec![("a".into(), 3), ("b".into(), 2)]);
    }
}
