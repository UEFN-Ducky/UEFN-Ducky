//! Sandbox (`backend/sandbox/`): a private workspace per chat where an agent builds, runs
//! and studies programs without touching the person's projects or their real profile.
//!
//! Layout under `<data>/sandboxes/<chat id>/`: `work`, `downloads`, `logs`, `home`,
//! `appdata/Local`, `appdata/Roaming`, `temp` and `manifest.json`. The refusals
//! ([`policy`]) come before anything runs; the Allow card is asked in the agent's chat
//! before a call reaches here.
//!
//! [`methods`] is this area's part of the route table; [`routes`] adds the test-only probe
//! (`/__rs/sandbox/<what>`).

pub mod capture;
pub mod fetch;
pub mod gitops;
pub mod mcp;
pub mod paths;
pub mod policy;
pub mod programs;
pub mod runtimes;
pub mod tools;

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
const DEFAULT_MEMORY_MB: f64 = 4096.0;
const CALLS: [&str; 16] = ["open", "run", "launch", "look", "stop", "clear", "http", "status", "fetch", "clone", "worktree", "setup", "mcp", "relaunch", "output", "ports"];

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
pub(crate) fn attachment_url(conv_id: &str, picture: &str) -> String {
    let name = Path::new(picture).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    format!("http://127.0.0.1:{}/chat-attachments/{conv_id}/{name}", panel_port())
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

async fn open_sandbox(conv_id: &str) -> Result<Value, String> {
    let cid = conv_id.to_string();
    let mut out = blocking(move || {
        let sandbox = paths::sandbox_dir(&cid, true)?;
        let size = size_of(&cid);
        let env = paths::sandbox_env(&sandbox, &Map::new());
        let profile: Map<String, Value> = ["USERPROFILE", "APPDATA", "LOCALAPPDATA", "TEMP"].iter().map(|key| (key.to_string(), json!(env[*key]))).collect();
        Ok::<_, String>(json!({
            "ok": true, "path": sandbox.to_string_lossy(), "work": sandbox.join("work").to_string_lossy(),
            "downloads": sandbox.join("downloads").to_string_lossy(), "profile": profile, "size_mb": mb(size),
            "size_warning": size > paths::SIZE_WARN_BYTES, "runtimes": runtimes::installed(), "programs": [],
            "manifest": paths::summary(&sandbox, 10),
        }))
    })
    .await??;
    programs::reap().await;
    out["programs"] = programs::of(conv_id).iter().map(|prog| prog.row(None)).collect();
    Ok(out)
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
}

/// Background sandbox runs by terminal session, oldest first.
static BACKGROUND: LazyLock<Mutex<Vec<(String, Background)>>> = LazyLock::new(Mutex::default);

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

/// `_took`.
fn took(secs: f64) -> String {
    let secs = secs.round() as i64;
    if secs >= 60 { format!("{} m {} s", secs / 60, secs % 60) } else { format!("{secs} s") }
}

/// Run `command` in the chat's sandbox terminal (shown in the header's terminal list).
async fn run_command(api: &Arc<Api>, conv_id: &str, command: &str, shell: &str, timeout_s: f64, background: bool) -> Result<Value, String> {
    let why = policy::refusal(command);
    if !why.is_empty() {
        return Ok(fail(why));
    }
    let (cid, cmd) = (conv_id.to_string(), command.to_string());
    let (sandbox, changed) = blocking(move || {
        let sandbox = paths::sandbox_dir(&cid, true)?;
        let env = paths::sandbox_env(&sandbox, &Map::new());
        let changed: Vec<(String, String)> = env.into_iter().filter(|(key, value)| std::env::var(key).ok().as_deref() != Some(value.as_str())).collect();
        paths::record(&sandbox, "run", json!({"command": cmd}));
        Ok::<_, String>((sandbox, changed))
    })
    .await??;
    let work = sandbox.join("work").to_string_lossy().into_owned();
    let timeout = timeout_s.clamp(5.0, 3600.0);
    let out = if background {
        start_background(api, &sandbox, conv_id, command, shell, timeout, &changed).await
    } else {
        let (mut session, mut result) = (String::new(), Value::Null);
        for reuse in [true, false] {
            let opened = MANAGER.spawn(api, shell, &work, "sandbox", true, conv_id, reuse, false, true, &changed).await;
            session = opened["session_id"].as_str().unwrap_or_default().to_string();
            if session.is_empty() {
                return Ok(fail(opened["error"].as_str().filter(|e| !e.is_empty()).unwrap_or("The sandbox terminal did not open.")));
            }
            let run = if opened["reused"] == true { from_work(shell, &work, command) } else { command.to_string() };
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
        Value::Object(out)
    };
    let cid = conv_id.to_string();
    let _ = blocking(move || {
        paths::touch(&sandbox);
        forget_size(&cid);
    })
    .await;
    Ok(out)
}

/// A new sandbox terminal runs `command` on its own task; the answer comes at once.
async fn start_background(api: &Arc<Api>, sandbox: &Path, conv_id: &str, command: &str, shell: &str, timeout: f64, changed: &[(String, String)]) -> Value {
    let work = sandbox.join("work").to_string_lossy().into_owned();
    let opened = MANAGER.spawn(api, shell, &work, "sandbox", true, conv_id, false, false, true, changed).await;
    let session = opened["session_id"].as_str().unwrap_or_default().to_string();
    if session.is_empty() {
        return fail(opened["error"].as_str().filter(|e| !e.is_empty()).unwrap_or("The sandbox terminal did not open."));
    }
    {
        let mut runs = locked(&BACKGROUND);
        runs.push((session.clone(), Background { conv_id: conv_id.into(), started: Instant::now(), result: None, output_full: String::new() }));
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
        let result = if result.is_object() { stop_leftovers(&sid, result).await } else { fail("no result") };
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
        let body = background_notice(&cmd_for_notice, &sid, &line, &kept);
        {
            let mut runs = locked(&BACKGROUND);
            if let Some((_, run)) = runs.iter_mut().find(|(id, _)| *id == sid) {
                run.output_full = kept;
                run.result = Some(result);
            }
        }
        // Wake the chat: an agent that ended its turn on this run (as told) slept until the
        // person typed (Dec 13 2026). The same notice ducky_terminal_run's background jobs send.
        if !conv.is_empty() {
            if let Ok(mail) = crate::agent::teams::broker::shared(&api).await {
                let _ = mail.notice(&format!("terminal:{sid}"), &conv, &body, crate::terminals::session::now()).await;
            }
        }
    });
    json!({"ok": true, "session_id": session, "running": true, "read_with": format!("sandbox_output(session_id=\"{session}\")")})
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
    let mut text = live_output(session_id);
    if text.is_empty() {
        text = kept;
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
    if let Some(result) = result {
        out["exit_code"] = result["exit_code"].clone();
        out["succeeded"] = json!(crate::store::pyjson::truthy(&result["ok"]));
        if crate::store::pyjson::truthy(&result["error"]) {
            out["error"] = json!(crate::store::pyjson::pystr(&result["error"]));
        }
    }
    out
}

/// `%NAME%` in an argument becomes that variable's value: no shell starts the program.
fn fill(arg: &str, values: &Map<String, Value>) -> String {
    values.iter().fold(arg.to_string(), |arg, (key, value)| arg.replace(&format!("%{key}%"), &value.as_str().map_or_else(|| value.to_string(), str::to_string)))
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
    let (cid, program, cwd, name, box_dir) = (conv_id.to_string(), program.to_string(), cwd.to_string(), name.to_string(), sandbox.clone());
    let started = blocking(move || -> Result<Result<Arc<programs::Program>, Value>, String> {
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
            if !paths::is_sandbox_path(&target, &cid) {
                return Ok(Err(fail(format!("files must stay inside the sandbox: {rel}"))));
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
        let run_env: BTreeMap<String, String> = paths::sandbox_env(&box_dir, &given);
        for arg in argv.iter_mut().skip(1) {
            *arg = fill(arg, &given);
        }
        if !Path::new(&argv[0]).is_absolute() {
            // A bare name is looked up on the sandbox's PATH, not Ducky's own.
            let path = run_env.get("PATH").cloned().unwrap_or_default();
            match crate::terminals::shells::which_in(&argv[0], std::ffi::OsStr::new(&path)) {
                Some(found) => argv[0] = found.to_string_lossy().into_owned(),
                None => return Ok(Err(fail(format!("{program} isn't on the sandbox's PATH (sandbox_setup a runtime, or pass a path).")))),
            }
        }
        let shown = if name.is_empty() { Path::new(&argv[0]).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default() } else { name };
        let log = box_dir.join("logs").join(format!("{}.log", (paths::now() * 1000.0) as i64));
        let prog = match programs::start(&cid, &shown, argv.clone(), &workdir, &run_env, log, port_map.clone(), programs::memory_cap(memory_mb)) {
            Ok(prog) => prog,
            Err(error) => return Ok(Err(fail(format!("Could not start {program}: {error}")))),
        };
        // program/args/cwd/env too: the Apps menu runs it again later from this record.
        paths::record(
            &box_dir,
            "launch",
            json!({"pid": prog.pid, "name": shown, "command": argv, "ports": port_map, "program": program, "args": args, "cwd": workdir.to_string_lossy(), "env": env}),
        );
        paths::touch(&box_dir);
        Ok(Ok(prog))
    })
    .await??;
    let prog = match started {
        Ok(prog) => prog,
        Err(refused) => return Ok(refused),
    };
    tokio::time::sleep(Duration::from_secs(1)).await;
    let alive = prog.alive();
    let log = prog.log.clone();
    let tail = blocking(move || programs::read_tail(&log, 1500)).await.unwrap_or_default();
    let mut out = json!({"ok": alive, "pid": prog.pid, "name": prog.name, "ports": prog.ports, "log": prog.log.to_string_lossy(), "output": tail});
    if alive {
        out["next"] = json!(
            "sandbox_look(pid) shows its windows, output and listening ports (capture=true for a picture); a web app: \
             ducky_call_tool('browser_open', {'url': 'localhost:<port>'}), then browser_look / browser_type / browser_click / \
             browser_capture (width=375 for a phone) the same way; sandbox_http / sandbox_mcp talk to it."
        );
    } else {
        programs::reap().await;
        out["error"] = json!("It exited right away. Its output is above.");
    }
    Ok(out)
}

/// A program's state, output and windows; with `capture` (or a `hwnd`) a picture of one.
async fn look(api: &Arc<Api>, conv_id: &str, pid: u32, capture: bool, hwnd: i64, tail_chars: i64) -> Value {
    programs::reap().await;
    let mine = programs::of(conv_id);
    if pid == 0 {
        return json!({"ok": true, "programs": rows(&mine).await});
    }
    let Some(prog) = mine.into_iter().find(|prog| prog.pid == pid) else {
        return fail(format!("No running sandbox program {pid} in this chat (it may have exited; see sandbox_open)."));
    };
    let mut out = Map::from_iter([("ok".to_string(), json!(true))]);
    if let Value::Object(row) = rows(std::slice::from_ref(&prog)).await.remove(0) {
        out.extend(row);
    }
    let (log, chars) = (prog.log.clone(), usize::try_from(tail_chars.clamp(500, 20_000)).unwrap_or(4000));
    out.insert("output".into(), json!(blocking(move || programs::read_tail(&log, chars)).await.unwrap_or_default()));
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

/// Stop the chat's programs, remove its worktrees, delete its sandbox folder.
async fn clear(api: &Arc<Api>, conv_id: &str) -> Result<Value, String> {
    programs::stop(conv_id, 0).await;
    // Its background runs end first: one that finished mid-delete wrote its record into the
    // folder and the delete failed (seen on CI Macs). Each run records, then says it is done.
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
    close_shells_in(api, &sandbox).await?;
    let cid = conv_id.to_string();
    let removed = if blocking(move || paths::exists(&cid)).await? { gitops::remove_worktrees(conv_id).await } else { Vec::new() };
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
    Ok(json!({"ok": failed.is_empty(), "worktrees_removed": removed, "could_not_remove": failed.iter().take(10).collect::<Vec<_>>()}))
}

/// End every terminal sitting in `sandbox` (the chat's reused `sandbox_run` shell, one an agent
/// opened in a worktree) with what each started, and wait for them to go: Windows keeps a
/// folder that is a live shell's current folder (Dec 12 2026: `sandbox_clear` answered
/// could_not_remove [work] until that terminal was closed by hand). Anyone's terminal in there
/// goes too: its folder is about to.
async fn close_shells_in(api: &Arc<Api>, sandbox: &Path) -> Result<(), String> {
    let (api, folder) = (Arc::clone(api), sandbox.to_path_buf());
    let shells = blocking(move || MANAGER.close_where(&api, |cwd| paths::is_inside(Path::new(cwd), &folder))).await?;
    for _ in 0..50 {
        if shells.iter().all(|shell| !shell.is_alive()) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Ok(())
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

/// `given` and what the processes `trees` listen on: a test Ducky serves its panel API one
/// below the port it was given (Dec 11 2026: sandbox_http refused it).
fn ports_owned(mut given: Vec<i64>, trees: &[i64], listening: &BTreeMap<i64, Vec<u16>>) -> Vec<i64> {
    given.extend(trees.iter().flat_map(|pid| listening.get(pid).into_iter().flatten()).map(|port| i64::from(*port)));
    given
}

/// Call a sandbox program's own local web API (only ports its sandbox owns).
#[allow(clippy::too_many_arguments)]
async fn http(conv_id: &str, port: i64, method: &str, path: &str, body: Option<&Value>, headers: &Map<String, Value>, timeout_s: f64) -> Value {
    if !owned_ports(conv_id).await.contains(&port) {
        return fail(format!("Port {port} isn't one this chat's sandbox programs use."));
    }
    let url = format!("http://127.0.0.1:{port}/{}", path.trim_start_matches('/'));
    let verb = if method.is_empty() { "GET".to_string() } else { method.to_uppercase() };
    let verb = reqwest::Method::from_bytes(verb.as_bytes()).unwrap_or(reqwest::Method::GET);
    let client = reqwest::Client::builder().no_proxy().timeout(Duration::from_secs_f64(timeout_s.clamp(1.0, 300.0))).build();
    let Ok(client) = client else { return fail("no HTTP client") };
    let mut request = client.request(verb, &url);
    let mut typed = false;
    for (key, value) in headers {
        typed |= key.eq_ignore_ascii_case("content-type");
        request = request.header(key.as_str(), value.as_str().map_or_else(|| value.to_string(), str::to_string));
    }
    match body {
        None | Some(Value::Null) => {}
        Some(Value::String(text)) => request = request.body(text.clone()),
        Some(other) => request = request.body(other.to_string()),
    }
    if body.is_some_and(|body| !body.is_null()) && !typed {
        request = request.header("Content-Type", "application/json");
    }
    let mut response = match request.send().await {
        Ok(response) => response,
        Err(error) => return fail(format!("Nothing answered on port {port}: {error}")),
    };
    let (status, ctype) = (response.status().as_u16(), response.headers().get("content-type").and_then(|v| v.to_str().ok()).unwrap_or_default().to_string());
    let mut raw = Vec::new();
    while raw.len() <= HTTP_MAX {
        match response.chunk().await {
            Ok(Some(chunk)) => raw.extend_from_slice(&chunk),
            Ok(None) => break,
            Err(error) => return fail(format!("Nothing answered on port {port}: {error}")),
        }
    }
    let truncated = raw.len() > HTTP_MAX;
    raw.truncate(HTTP_MAX);
    let text = String::from_utf8_lossy(&raw).into_owned();
    let parsed = if ctype.contains("json") { serde_json::from_str::<Value>(&text).unwrap_or(Value::Null) } else { Value::Null };
    let mut out = json!({"ok": status < 400, "status": status, "content_type": ctype, "truncated": truncated, "json": parsed});
    if out["json"].is_null() {
        out["text"] = json!(text);
    }
    out
}

/// What the chat panel's Sandbox section shows.
async fn status(conv_id: &str) -> Result<Value, String> {
    let cid = conv_id.to_string();
    if !blocking(move || paths::exists(&cid) && paths::sandbox_dir(&cid, false).is_ok_and(|dir| !paths::is_gone(&dir))).await? {
        return Ok(json!({"ok": true, "exists": false}));
    }
    programs::reap().await;
    let progs = rows(&programs::of(conv_id)).await;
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
        let from = pictures.len().saturating_sub(8);
        Ok(json!({
            "ok": true, "exists": true, "path": sandbox.to_string_lossy(), "size_mb": mb(size), "size_warning": size > paths::SIZE_WARN_BYTES,
            "programs": progs, "events": events, "pictures": pictures[from..],
        }))
    })
    .await?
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
    let mut titles: HashMap<String, String> = HashMap::new();
    for app in &mut out {
        let conv = app["conv_id"].as_str().unwrap_or_default().to_string();
        if !titles.contains_key(&conv) {
            let title = chat_title(api, &conv).await;
            titles.insert(conv.clone(), title);
        }
        app["chat"] = json!(titles[&conv]);
    }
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
    let ports: Vec<String> = event["ports"].as_object().map(|ports| ports.keys().cloned().collect()).unwrap_or_default();
    let env = event["env"].as_object().cloned().unwrap_or_default();
    launch(conv_id, &program, args, event["cwd"].as_str().unwrap_or_default(), name, ports, env, Map::new(), DEFAULT_MEMORY_MB as i64).await
}

static LAST_PRUNE: Mutex<Option<Instant>> = Mutex::new(None);
static SOCKET_GUARD: std::sync::Once = std::sync::Once::new();

/// Every 3 s while sandbox programs run: one whose process tree holds more than
/// `programs::SOCKET_CAP` sockets is stopped and its chat told why. A test copy of Ducky
/// that dialled itself in a loop held ~3,700 and ran Windows out of ports until the PC
/// crashed (Dec 13 2026); nothing stopped it but the person.
fn ensure_socket_guard(api: &Arc<Api>) {
    let api = Arc::clone(api);
    SOCKET_GUARD.call_once(move || {
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(3)).await;
                let progs = programs::all();
                if progs.is_empty() {
                    continue;
                }
                let Ok((procs, counts)) = blocking(|| (crate::proc::table(), programs::sockets_by_pid())).await else { continue };
                for prog in progs {
                    let held = programs::tree_sockets(&prog.tree(&procs), &counts);
                    if held > programs::SOCKET_CAP {
                        stop_for_sockets(&api, &prog, held).await;
                    }
                }
            }
        });
    });
}

async fn stop_for_sockets(api: &Arc<Api>, prog: &programs::Program, held: usize) {
    let (conv, name, pid) = (prog.conv_id.clone(), prog.name.clone(), prog.pid);
    programs::stop(&conv, pid).await;
    let (c, n) = (conv.clone(), name.clone());
    let _ = blocking(move || {
        if let Ok(dir) = paths::sandbox_dir(&c, false) {
            paths::record(&dir, "stopped_sockets", json!({"pid": pid, "name": n, "sockets": held}));
        }
    })
    .await;
    let body = format!(
        "[Sandbox] Stopped `{name}` (pid {pid}): its processes held {held} network sockets (the cap is {}). \
         A program that opens connections in a loop runs Windows out of ports and can take the PC down. \
         Find the loop before launching it again.",
        programs::SOCKET_CAP
    );
    if let Ok(mail) = crate::agent::teams::broker::shared(api).await {
        let _ = mail.notice(&format!("sandbox:{pid}"), &conv, &body, crate::terminals::session::now()).await;
    }
}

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

/// At most once an hour: sandboxes unused for two weeks, or whose chat was deleted (none
/// with a running program, none that launched an app).
async fn prune_now_and_then(api: &Arc<Api>) {
    {
        let mut last = locked(&LAST_PRUNE);
        if last.is_some_and(|at| at.elapsed() < Duration::from_secs(3600)) {
            return;
        }
        *last = Some(Instant::now());
    }
    let busy: Vec<String> = programs::all().iter().map(|prog| prog.conv_id.clone()).collect();
    let gone = deleted_chats(api).await;
    let stale = blocking(move || {
        let exists = |id: &str| !gone.iter().any(|g| g == id);
        paths::stale(paths::now(), Some(&exists))
            .into_iter()
            .filter(|id| !busy.contains(id) && paths::sandbox_dir(id, false).is_ok_and(|dir| launches(&paths::events(&dir)).is_empty()))
            .collect::<Vec<_>>()
    })
    .await
    .unwrap_or_default();
    for id in stale {
        let _ = clear(api, &id).await;
    }
}

/// One sandbox call by name (`service.call`; the panel's `sandbox_call` lands here).
pub async fn call(api: &Arc<Api>, name: &str, args: &Fields) -> Value {
    if !CALLS.contains(&name) {
        return fail(format!("unknown sandbox call '{name}'"));
    }
    let conv_id = match paths::valid_conv(&text(args, "conv_id")) {
        Ok(cid) => cid,
        Err(error) => return fail(error),
    };
    prune_now_and_then(api).await;
    let int = |key: &str| number(args, key, 0.0) as i64;
    let pid = u32::try_from(int("pid")).unwrap_or(0);
    let shell = Some(text(args, "shell")).filter(|shell| !shell.is_empty()).unwrap_or_else(|| "bash".into());
    let answer = match name {
        "open" => open_sandbox(&conv_id).await,
        "run" => run_command(api, &conv_id, &text(args, "command"), &shell, number(args, "timeout_s", 600.0), crate::store::pyjson::truthy(args.get("background").unwrap_or(&Value::Null))).await,
        "output" => Ok(output(&conv_id, &text(args, "session_id"), int("offset"))),
        // The plugin host's owned_ports (Browser tools) asks here: Rust launches the programs, so
        // Python's own list is empty and every sandbox page was refused (Dec 13 2026).
        "ports" => Ok(json!({"ok": true, "ports": owned_ports(&conv_id).await})),
        "launch" => {
            ensure_socket_guard(api);
            let object = |key: &str| args.get(key).and_then(Value::as_object).cloned().unwrap_or_default();
            let memory_mb = number(args, "memory_mb", DEFAULT_MEMORY_MB) as i64;
            launch(&conv_id, &text(args, "program"), strings(args.get("args")), &text(args, "cwd"), &text(args, "name"), strings(args.get("ports")), object("env"), object("files"), memory_mb).await
        }
        "look" => {
            let tail = if args.contains_key("tail_chars") { int("tail_chars") } else { 4000 };
            Ok(look(api, &conv_id, pid, crate::store::pyjson::truthy(args.get("capture_window").unwrap_or(&Value::Null)), int("hwnd"), tail).await)
        }
        "stop" => Ok(programs::stop(&conv_id, pid).await),
        "clear" => clear(api, &conv_id).await,
        "http" => {
            let headers = args.get("headers").and_then(Value::as_object).cloned().unwrap_or_default();
            let path = Some(text(args, "path")).filter(|path| !path.is_empty()).unwrap_or_else(|| "/".into());
            Ok(http(&conv_id, int("port"), &text(args, "method"), &path, args.get("body"), &headers, number(args, "timeout_s", 30.0)).await)
        }
        "status" => status(&conv_id).await,
        "relaunch" => relaunch(&conv_id, &text(args, "name")).await,
        "worktree" => {
            let commit = Some(text(args, "commit")).filter(|commit| !commit.is_empty()).unwrap_or_else(|| "HEAD".into());
            gitops::worktree(api, &conv_id, &text(args, "repo_path"), &commit, &text(args, "name"), &strings(args.get("copy")), &text(args, "copy_from")).await.map_err(|error| format!("GitError: {error}"))
        }
        "clone" => gitops::clone(&conv_id, &text(args, "repo"), &text(args, "ref"), &text(args, "name")).await.map_err(|error| format!("GitError: {error}")),
        "fetch" => fetch_into(&conv_id, &text(args, "url"), &text(args, "name"), &text(args, "sha256"), number(args, "max_mb", 800.0)).await,
        "setup" => setup(&conv_id, &text(args, "runtime")).await,
        "mcp" => {
            let env = args.get("env").and_then(Value::as_object).cloned().unwrap_or_default();
            let calls = args.get("calls").and_then(Value::as_array).cloned().unwrap_or_default();
            let owned = if text(args, "url").is_empty() { Vec::new() } else { owned_ports(&conv_id).await };
            let list_tools = crate::store::pyjson::truthy(args.get("list_tools").unwrap_or(&Value::Null));
            Ok(mcp::call(api, &conv_id, &text(args, "command"), strings(args.get("args")), &text(args, "url"), calls, list_tools, env, &text(args, "cwd"), number(args, "timeout_s", 300.0), &owned).await)
        }
        _ => Err(format!("unknown sandbox call '{name}'")),
    };
    match answer {
        Ok(out) if out.is_object() => out,
        Ok(out) => json!({"ok": true, "result": out}),
        Err(error) => fail(error),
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
    let out = runtimes::setup(runtime).await;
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

/// This area's methods, by their names in `api_contract.json` (all `OFF_PC_DENY`).
pub fn methods() -> HashMap<&'static str, Method> {
    macro_rules! table {
        ($($name:ident,)*) => {
            HashMap::from([$((stringify!($name), Method { run: |api, args| Box::pin($name(api, args)), reach: Reach::ThisPc }),)*])
        };
    }
    table! {
        sandbox_apps,
        sandbox_call,
        sandbox_delete,
        sandbox_open_folder,
        sandbox_relaunch,
        sandbox_status,
        sandbox_stop_program,
    }
}

/// Every sandbox program ends with the backend.
pub async fn shutdown() -> usize {
    programs::stop_everything().await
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
    fn a_background_run_notice_names_the_run_and_its_last_lines() {
        let out = (1..=30).map(|i| format!("line {i}")).collect::<Vec<_>>().join("\n");
        let body = background_notice("npm ci", "s1", "sandbox run finished, exit ?, 21 s (shell ended)", &out);
        assert!(body.starts_with("[Background] sandbox run `npm ci` ended: sandbox run finished, exit ?"), "{body}");
        assert!(body.contains("sandbox_output(session_id=\"s1\")"), "{body}");
        assert!(body.contains("line 11") && body.contains("line 30") && !body.contains("line 10\n"), "{body}");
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
    }

    #[test]
    fn a_port_a_program_tree_listens_on_is_its_own_and_no_other() {
        let listening = BTreeMap::from([(7, vec![4300]), (99, vec![5000])]);
        assert_eq!(ports_owned(vec![4301], &[5, 7], &listening), vec![4301, 4300]);
        assert_eq!(ports_owned(vec![], &[], &listening), Vec::<i64>::new());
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
        if cfg!(windows) {
            // The bug (Dec 12 2026): Windows keeps a folder that is a live shell's current folder.
            assert!(!paths::remove_tree(&sandbox).is_empty(), "work stays while its shell runs");
        }
        close_shells_in(&api, &sandbox).await.unwrap();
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
