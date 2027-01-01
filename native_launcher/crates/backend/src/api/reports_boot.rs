//! The crash report a start writes when the last run ended badly, and this run's own
//! record (`frontend/boot_report.py`: `begin`, `build_report`, `mark` and what they read).
//!
//! `crash/boot.json` is the record of the run: version, start, pid and state (`ok` while
//! it runs, `closed` once it exits on purpose); the launcher adds its own `launcher` part.
//! A start that finds the record of a run that is gone and never said it closed keeps a
//! `kept-` report for Settings → Support ([`begin`]). Nothing is sent from here: the
//! person sends it from there. Python's pop-up at start asked to send it; now one
//! notification says a report was kept and a click opens Settings → Support
//! ([`crash_question`]).
//! Each crash dump since the run started is read down to a summary and a cause
//! ([`super::minidump`]); the three newest of each folder are kept.
//! While the run goes, [`run_heartbeat`] writes a memory sample into the record every
//! 30 s and [`stage`] each startup stage, so a crash with no dump still says how big
//! things were and how far the start got. Each beat carries the PC's commit charge
//! (`commit_gb`, `commit_limit_gb`) and is also appended to `crash/memory`
//! (`memory_history`: the last ten runs, two 1 MiB files each, numbers only, never sent).
#![allow(clippy::disallowed_methods)] // runs on a blocking thread at start, or in a test probe

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::UNIX_EPOCH;

use regex::Regex;
use serde_json::{json, Map, Value};

use super::disk;
use crate::api::privacy::scrub;
use crate::store::pyjson::{dumps_ascii, py_eq, pystr, truthy};
use crate::store::{now, sealed_file};

type Fields = Map<String, Value>;

const FORM_ID: &str = "uefn-ducky-feedback";
/// The form keeps about 8 KB per field.
const FIELD_MAX: usize = 7900;
const KEEP_REPORTS: usize = 10;
const QUIET_STATES: [&str; 4] = ["ok", "handoff", "closed", "stopped"];
/// States only a deliberate exit writes.
const CLEAN_ENDS: [&str; 3] = ["handoff", "closed", "stopped"];
pub const NO_TRACE: &str = "No crash trace: Ducky ended outside Python code (WebView2, a DLL, running out of \
                            memory) or was ended from Task Manager.";
const HEARTBEAT_S: f64 = 30.0;
/// A launcher fallback starts this run within its hello wait; an older entry is another launch's.
const LAUNCHER_CARRY_S: f64 = 120.0;
const LAUNCHER_CARRIED_KEY: &str = "launcher_carried";
const NATIVE_MAX: usize = 5000;
const CRASHED_STACK_MAX: usize = 2000;
const OTHER_STACK_MAX: usize = 1200;
const EARLIER_MAX: usize = 600;
const CRASHED_HEADS: [&str; 2] = ["Current thread ", "Stack (most recent call first):"];
static FAULT_HEAD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?m)^(?:Windows fatal exception|Fatal Python error)").expect("a fixed pattern"));
static CRASHED_TOP: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?m)^(?:Current thread [^\n]*|Stack \(most recent call first\):)\n((?:[ \t]+File[^\n]*(?:\n|$)){1,3})").expect("a fixed pattern")
});

/// This run's record has one writer at a time: each reads it, changes it and writes it
/// whole. Holds the stages named before [`begin`] wrote it (reading a crash's dumps can
/// take it longer than the page takes to start), each with its note.
static RECORD: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());

fn record_lock() -> std::sync::MutexGuard<'static, Vec<(String, String)>> {
    RECORD.lock().unwrap_or_else(|e| e.into_inner())
}

fn crash_dir() -> PathBuf {
    #[cfg(test)]
    if let Some(dir) = tests::DIR.with(|dir| dir.borrow().clone()) {
        return dir;
    }
    disk::dir()
}

/// Python's `float(value)` of what a record holds; `None` where it raises.
fn num(value: &Value) -> Option<f64> {
    match value {
        Value::Number(n) => n.as_f64(),
        Value::Bool(b) => Some(f64::from(u8::from(*b))),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

/// `float(record.get(name) or 0.0)`.
fn num_or_0(record: &Fields, name: &str) -> f64 {
    record.get(name).filter(|v| truthy(v)).and_then(num).unwrap_or(0.0)
}

/// `value is not None`.
fn given<'a>(record: &'a Fields, name: &str) -> Option<&'a Value> {
    record.get(name).filter(|v| !v.is_null())
}

fn clen(text: &str) -> usize {
    text.chars().count()
}

fn head(text: &str, n: usize) -> &str {
    text.char_indices().nth(n).map_or(text, |(at, _)| &text[..at])
}

fn tail(text: &str, n: usize) -> &str {
    let len = clen(text);
    if len <= n {
        return text;
    }
    text.char_indices().nth(len - n).map_or(text, |(at, _)| &text[at..])
}

/// Local times as `time.strftime(format, time.localtime(at))` gives them, by SQLite (it
/// knows the PC's zone); `?` where it can't say.
pub fn local_all(format: &str, ats: &[f64]) -> Vec<String> {
    let stamps = rusqlite::Connection::open_in_memory().and_then(|conn| {
        let mut query = conn.prepare("SELECT strftime(?1, ?2, 'unixepoch', 'localtime')")?;
        let out = ats.iter().map(|at| query.query_row(rusqlite::params![format, at.trunc() as i64], |r| r.get::<_, Option<String>>(0))).collect::<rusqlite::Result<Vec<_>>>();
        out
    });
    let stamps = stamps.unwrap_or_default();
    (0..ats.len()).map(|n| stamps.get(n).cloned().flatten().unwrap_or_else(|| "?".to_string())).collect()
}

fn local(format: &str, at: f64) -> String {
    local_all(format, &[at]).swap_remove(0)
}

fn read_json(path: &Path) -> Fields {
    disk::read(path)
}

/// `_scrub`: personal data out; on macOS any `/Users/<name>` too (`_MAC_HOME`; the
/// group stands in for Python's look-behind).
fn scrub_report(text: &str) -> String {
    static MAC_HOME: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"(^|[^\w:])/Users/[^/\s'"]+"#).expect("a fixed pattern"));
    let text = scrub(text);
    if cfg!(target_os = "macos") {
        MAC_HOME.replace_all(&text, "${1}~").into_owned()
    } else {
        text
    }
}

/// `_stage_rows`: `[[name, seconds], ...]`; a row of any other shape is skipped.
fn stage_rows(stages: Option<&Value>) -> Vec<(String, f64)> {
    let rows = stages.and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default();
    rows.iter().filter_map(|row| Some((pystr(row.as_array().filter(|row| row.len() >= 2)?.first()?), num(&row[1])?))).collect()
}

/// What the main window says of itself (`__window_stage`): its browser is there, its page's
/// files are in.
pub const WINDOW_STAGES: [&str; 2] = ["webview_ready", "page_loaded"];

/// The stage a run is counted by: the last one. The window's own come in any order with the
/// backend's (a page reports its start before its load is over), so among those the furthest
/// counts, and `hello` or `page_missing` give way to where the window stood.
fn furthest(rows: &[(String, f64)]) -> String {
    let last = rows.last().map(|(name, _)| name.as_str()).unwrap_or_default();
    if !["hello", "page_missing"].contains(&last) && !WINDOW_STAGES.contains(&last) {
        return last.into();
    }
    ["page_started", "page_error", "page_loaded", "webview_ready"].into_iter().find(|name| rows.iter().any(|(known, _)| known == name)).unwrap_or(last).into()
}

fn stage_list(rows: &[(String, f64)]) -> String {
    rows[rows.len().saturating_sub(25)..].iter().map(|(name, at)| format!("{name} {at:.1}s")).collect::<Vec<_>>().join(", ")
}

/// The run's own stages for the report: a stage written with a note (`page_error`'s
/// message) prints it after its time, so a blank window says what the page hit.
fn run_stage_list(stages: Option<&Value>) -> String {
    let rows = stages.and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default();
    let listed: Vec<String> = rows
        .iter()
        .filter_map(|row| {
            let row = row.as_array().filter(|row| row.len() >= 2)?;
            let (name, at) = (pystr(row.first()?), num(&row[1])?);
            Some(match row.get(2).and_then(Value::as_str).filter(|note| !note.is_empty()) {
                Some(note) => format!("{name} {at:.1}s: {note}"),
                None => format!("{name} {at:.1}s"),
            })
        })
        .collect();
    listed[listed.len().saturating_sub(25)..].join(", ")
}

/// The page's error report as a stage note: its first line, each path or URL cut to its
/// file name (a folder path can hold the person's name), at most 200 characters.
pub fn page_error_line(raw: &str) -> String {
    // A full path or URL goes up to the line's last separator first: a folder's name can hold a
    // space ("C:\Users\Ann Lee\…"), which the cut by words below would split and keep a part of.
    static FULL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?:[A-Za-z]:[\\/]|[A-Za-z][A-Za-z0-9+.-]*://)(?:.*[\\/])?").expect("a fixed pattern"));
    static ROOTED: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"(^|[\s("'])/(?:.*/)?"#).expect("a fixed pattern"));
    let first = raw.trim().lines().next().unwrap_or_default();
    let first = FULL.replace_all(first, "");
    let first = ROOTED.replace_all(&first, "$1");
    let words: Vec<&str> = first
        .split_whitespace()
        .map(|word| if word.contains(['/', '\\']) { word.rsplit(['/', '\\']).find(|part| !part.is_empty()).unwrap_or_default() } else { word })
        .filter(|word| !word.is_empty())
        .collect();
    head(&scrub_report(&words.join(" ")), 200).to_string()
}

/// `_own_launcher`: the launcher's part is about this run: its backend is this process, or it
/// ended before a backend said hello and had started before this run did. What an earlier
/// launch left in the record, or a later one added, is another launch's (Dec 3 2026: a run
/// that had started fine read `exit 22 crash_loop`).
fn own_launcher(record: &Fields, launcher: &Fields) -> bool {
    if let Some(backend) = given(launcher, "backend_pid") {
        return record.get("pid").is_some_and(|pid| py_eq(backend, pid));
    }
    let carried = given(launcher, "started").is_some_and(|at| record.get(LAUNCHER_CARRIED_KEY).is_some_and(|carried| py_eq(at, carried)));
    !carried && num_or_0(launcher, "started") <= num_or_0(record, "started")
}

/// `_launcher_line`: the native launcher's part of the record.
fn launcher_line(record: &Fields) -> String {
    let Some(launcher) = record.get("launcher").and_then(Value::as_object) else { return String::new() };
    let mut parts = Vec::new();
    if let Some(code) = given(launcher, "exit_code") {
        let reason = launcher.get("exit_reason").filter(|v| truthy(v)).map(pystr).unwrap_or_default();
        parts.push(format!("exit {} {reason}", pystr(code)).trim().to_string());
    }
    let stages = stage_rows(launcher.get("stages"));
    if !stages.is_empty() {
        parts.push(format!("stages {}", stage_list(&stages)));
    }
    if let Some(error) = launcher.get("error").filter(|v| truthy(v)) {
        parts.push(format!("error {}", tail(&pystr(error), 500)));
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!("{}: {}", if own_launcher(record, launcher) { "Launcher" } else { "Another launch" }, parts.join("; "))
    }
}

fn permissions_line(perms: Option<&Value>) -> String {
    let Some(perms) = perms.and_then(Value::as_object) else { return String::new() };
    let words: Vec<String> = ["mic", "screen", "automation"]
        .iter()
        .filter_map(|key| perms.get(*key).and_then(Value::as_str).filter(|word| ["granted", "denied", "unknown"].contains(word)).map(|word| format!("{key} {word}")))
        .collect();
    if words.is_empty() {
        String::new()
    } else {
        format!("Permissions: {}", words.join(", "))
    }
}

/// `_loading_plugins`: plugins the ended process was loading (the crash guard's markers).
fn loading_plugins(process: i64) -> Vec<String> {
    let folder = crate::app_data_dir().join("uefn_plugins").join(".loading");
    let suffix = format!(".{process}.json");
    let markers = fs::read_dir(folder).into_iter().flatten().flatten().map(|entry| entry.path());
    markers
        .filter(|path| path.file_name().is_some_and(|name| name.to_string_lossy().ends_with(&suffix) && name.len() > suffix.len()))
        .filter_map(|path| {
            let info = read_json(&path);
            let plugin = info.get("plugin").filter(|v| truthy(v))?;
            let version = info.get("version").filter(|v| truthy(v)).map(pystr).unwrap_or_default();
            Some(format!("{} {version}", pystr(plugin)).trim().to_string())
        })
        .collect()
}

/// `size_bucket`: a size the report can carry without an exact number.
pub fn size_bucket(mb: Option<&Value>) -> &'static str {
    let Some(n) = mb.and_then(num) else { return "?" };
    let bounds = [(512.0, "under 0.5 GB"), (1024.0, "0.5-1 GB"), (2048.0, "1-2 GB"), (4096.0, "2-4 GB"), (8192.0, "4-8 GB")];
    bounds.iter().find(|(bound, _)| n < *bound).map_or("over 8 GB", |(_, label)| label)
}

/// `_heartbeat_lines`: the last memory heartbeat, and a cause when memory was nearly out.
fn heartbeat_lines(beat: &Fields, ended: Option<f64>) -> Vec<String> {
    let at = num_or_0(beat, "at");
    let secs = ended.filter(|ended| *ended != 0.0).map(|ended| format!("{:.0} s", (ended - at).max(0.0))).unwrap_or_default();
    let age = if secs.is_empty() { format!("at most {HEARTBEAT_S:.0} s before the end") } else { format!("{secs} before the end") };
    let gb = |name: &str| given(beat, name).and_then(num);
    let mut parts = Vec::new();
    let free = gb("free_gb");
    if let Some(free) = free {
        let total = beat.get("total_gb").filter(|v| truthy(v)).and_then(num).map(|total| format!(" of {total:.0} GB")).unwrap_or_default();
        parts.push(format!("{free:.1} GB free{total}"));
    }
    if let Some(commit) = gb("commit_gb") {
        parts.push(format!("commit {commit:.0} of {:.0} GB", num_or_0(beat, "commit_limit_gb")));
    }
    if let Some(app) = gb("app_gb") {
        parts.push(format!("app {app:.1} GB"));
    }
    if let Some(webview) = gb("webview_gb") {
        parts.push(format!("WebView2 {webview:.1} GB"));
    }
    if let Some(agents) = gb("agents") {
        parts.push(format!("{} agents", agents as i64));
    }
    if let Some(count) = gb("agents_n") {
        parts.push(format!("agent processes {}, {}", count as i64, size_bucket(beat.get("agents_mb"))));
    }
    if let Some(threads) = gb("threads") {
        parts.push(format!("{} threads", threads as i64));
    }
    let mut lines = vec![format!("Last heartbeat {age}: {}.", parts.join(", "))];
    let others: Vec<String> = beat
        .get("top_other")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|row| row.as_array().filter(|row| row.len() == 2))
        .map(|row| format!("{} {}", scrub_report(&pystr(&row[0])), size_bucket(Some(&row[1]))))
        .collect();
    if !others.is_empty() {
        lines.push(format!("Biggest other programs: {}.", others.join(", ")));
    }
    if let Some(free) = free.filter(|free| *free < 1.0) {
        let when = if secs.is_empty() { format!("less than {HEARTBEAT_S:.0} s before") } else { format!("{secs} before") };
        lines.push(format!("Why: The PC had {free:.1} GB free {when} Ducky closed."));
    }
    lines
}

/// `_trend_line`: how memory moved between the run's first and last heartbeat.
fn trend_line(beats: Option<&Value>) -> String {
    let beats: Vec<&Fields> = beats.and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_object).filter(|beat| beat.get("at").is_some_and(truthy)).collect();
    let (Some(first), Some(last)) = (beats.first(), beats.last()) else { return String::new() };
    if beats.len() < 2 {
        return String::new();
    }
    let parts: Vec<String> = [("app_gb", "app"), ("webview_gb", "WebView2"), ("free_gb", "free")]
        .iter()
        .filter_map(|(key, label)| Some(format!("{label} {:.1} -> {:.1} GB", given(first, key).and_then(num)?, given(last, key).and_then(num)?)))
        .collect();
    let minutes = ((num_or_0(last, "at") - num_or_0(first, "at")) / 60.0).round_ties_even().max(1.0) as i64;
    if parts.is_empty() {
        String::new()
    } else {
        format!("Memory trend over {minutes} min: {}.", parts.join(", "))
    }
}

/// `_launcher_exited_clean`: the launcher wrote exit 0 for this record's backend.
fn launcher_exited_clean(previous: &Fields) -> bool {
    let Some(launcher) = previous.get("launcher").and_then(Value::as_object) else { return false };
    if !launcher.get("exit_code").is_some_and(|code| py_eq(code, &json!(0))) {
        return false;
    }
    if let Some(started) = given(launcher, "started") {
        if previous.get(LAUNCHER_CARRIED_KEY).is_some_and(|carried| py_eq(started, carried)) {
            return false;
        }
    }
    given(launcher, "backend_pid").is_none_or(|backend| previous.get("pid").is_some_and(|pid| py_eq(backend, pid)))
}

/// `ended_on_purpose`: why a run left at `ok` ended without being a crash, `""` when it may
/// have crashed.
pub fn ended_on_purpose(previous: &Fields, restarted: bool, dumps: &[Value]) -> &'static str {
    if previous.is_empty() || !dumps.is_empty() {
        return "";
    }
    if restarted {
        return "restart";
    }
    if launcher_exited_clean(previous) {
        let reason = previous["launcher"].get("exit_reason").and_then(Value::as_str);
        return if reason == Some("endsession") { "signout" } else { "launcher" };
    }
    ""
}

/// `_earlier_faults`: one short line per earlier dump of the run.
fn earlier_faults(text: &str, starts: &[usize]) -> String {
    let lines: Vec<String> = starts
        .windows(2)
        .map(|pair| {
            let dump = text[pair[0]..pair[1]].trim();
            let first = dump.lines().next().unwrap_or_default();
            let stripped = FAULT_HEAD.replace_all(first, "");
            let stripped = stripped.trim_start_matches([' ', ':']);
            let fault = if stripped.is_empty() { first } else { stripped };
            let frames: Vec<String> = CRASHED_TOP.captures(dump).map(|top| top[1].lines().map(str::trim).filter(|frame| !frame.is_empty()).map(str::to_string).collect()).unwrap_or_default();
            std::iter::once(fault.to_string()).chain(frames).collect::<Vec<_>>().join("; ")
        })
        .collect();
    let out = format!("Earlier in this launch ({}): {}", lines.len(), lines.join(" | "));
    if clen(&out) <= EARLIER_MAX {
        out
    } else {
        format!("{}…", head(&out, EARLIER_MAX - 1))
    }
}

/// `trim_native`: the last crash dump in the native log, cut to about `limit` without
/// losing the fault line, the crashing thread or the main thread.
pub fn trim_native(native: &str, limit: usize) -> String {
    let mut text = native.trim();
    let starts: Vec<usize> = FAULT_HEAD.find_iter(text).map(|m| m.start()).collect();
    let mut note = if starts.len() > 1 { earlier_faults(text, &starts) } else { String::new() };
    if let Some(last) = starts.last() {
        text = &text[*last..];
    }
    if !starts.is_empty() && !CRASHED_HEADS.iter().any(|head| text.contains(&format!("\n{head}"))) {
        let native_note = "(The crash was in a thread that runs no Python code: native code such as WebView2, .NET or a DLL.)";
        note = if note.is_empty() { native_note.to_string() } else { format!("{note}\n{native_note}") };
    }
    if clen(text) + clen(&note) <= limit {
        return [note.as_str(), text].into_iter().filter(|part| !part.is_empty()).collect::<Vec<_>>().join("\n\n");
    }
    let blocks: Vec<&str> = text.split("\n\n").filter(|block| !block.trim().is_empty()).map(|block| block.trim_matches('\n')).collect();
    let cap = |block: &str, size: usize| -> String {
        if clen(block) <= size {
            return block.to_string();
        }
        let cut = head(block, size);
        format!("{}\n  …", cut.rsplit_once('\n').map_or(cut, |(kept, _)| kept))
    };
    let mut kept: BTreeMap<usize, String> = BTreeMap::new();
    kept.insert(0, cap(blocks[0], 400));
    for (at, block) in blocks.iter().enumerate() {
        if CRASHED_HEADS.iter().any(|head| block.starts_with(head)) {
            kept.insert(at, cap(block, CRASHED_STACK_MAX));
        }
    }
    kept.insert(blocks.len() - 1, cap(blocks[blocks.len() - 1], OTHER_STACK_MAX));
    let mut budget = limit as i64 - clen(&note) as i64 - 40 - kept.values().map(|block| clen(block) as i64 + 2).sum::<i64>();
    for (at, block) in blocks.iter().enumerate() {
        if kept.contains_key(&at) {
            continue;
        }
        let piece = cap(block, OTHER_STACK_MAX);
        if clen(&piece) as i64 + 2 <= budget {
            budget -= clen(&piece) as i64 + 2;
            kept.insert(at, piece);
        }
    }
    let dropped = blocks.len() - kept.len();
    let mut out: Vec<String> = kept.into_values().collect();
    if dropped > 0 {
        let at = out.len() - 1;
        out.insert(at, format!("({dropped} more thread{} not shown)", if dropped == 1 { "" } else { "s" }));
    }
    if !note.is_empty() {
        out.insert(0, note);
    }
    out.join("\n\n")
}

/// `build_report`: the form body for a run that crashed or never finished starting;
/// `None` when it was fine. `dumps` were written since it started (`{"name", "at",
/// "summary", "cause"}`); `ended` is when it ended, if a dump or the native log says so.
pub fn build_report(previous: &Fields, native: &str, restarted: bool, dumps: &[Value], ended: Option<f64>) -> Option<Value> {
    let state = previous.get("state").filter(|v| truthy(v)).map(pystr).unwrap_or_default();
    let native = native.trim();
    if previous.is_empty() || (CLEAN_ENDS.contains(&state.as_str()) && native.is_empty()) {
        return None;
    }
    if state == "ok" && native.is_empty() && !ended_on_purpose(previous, restarted, dumps).is_empty() {
        return None; // a PC restart, a sign-out, or the launcher's Exit
    }
    if state == "stuck" && previous.get("reported").is_some_and(truthy) && native.is_empty() {
        return None; // the pop-up already asked while that run was open
    }
    let started = num_or_0(previous, "started");
    let stages = stage_rows(previous.get("stages"));
    let last = stages.last().map_or("launch", |(name, _)| name.as_str());
    let what = if !native.is_empty() {
        let when = if QUIET_STATES.contains(&state.as_str()) { "while running" } else { "while starting" };
        format!("Ducky crashed {when} (last stage: {last})")
    } else {
        match state.as_str() {
            "fatal" => format!("Ducky showed a startup error (last stage: {last})"),
            "stuck" => format!("Ducky got stuck on its loading screen (last stage: {last})"),
            "ok" => "Ducky closed by itself while running".to_string(),
            _ => format!("Ducky closed while starting, last stage reached: {last}"),
        }
    };
    let field = |name: &str| previous.get(name).filter(|v| truthy(v)).map(pystr).unwrap_or_else(|| "?".to_string());
    let mut lines = vec![
        what.clone(),
        format!("App {} | {} | Python {}", field("version"), field("os"), field("python")),
        format!("Started {}", if started != 0.0 { local("%Y-%m-%d %H:%M:%S", started) } else { "?".to_string() }),
        format!("Stages: {}", run_stage_list(previous.get("stages"))),
    ];
    for line in [launcher_line(previous), permissions_line(previous.get("permissions"))] {
        if !line.is_empty() {
            lines.push(line);
        }
    }
    let pid = previous.get("pid").filter(|v| truthy(v)).and_then(num).map_or(0, |pid| pid as i64);
    let plugins = loading_plugins(pid);
    if !plugins.is_empty() {
        lines.push(format!("Loading when it closed: {}", plugins.join(", ")));
    }
    for (name, heading) in [("error", "Error:"), ("managed_error", ".NET exception:")] {
        if let Some(error) = previous.get(name).filter(|v| truthy(v)) {
            lines.extend([String::new(), heading.to_string(), pystr(error)]);
        }
    }
    for dump in &dumps[dumps.len().saturating_sub(3)..] {
        let said = |name: &str| dump.get(name).map_or_else(|| "None".to_string(), pystr);
        lines.push(format!("Crash dump {}: {}", said("name"), said("summary")));
    }
    if let Some(cause) = dumps.iter().filter_map(|dump| dump.get("cause").filter(|v| truthy(v))).next_back() {
        lines.push(format!("Why: {}", pystr(cause)));
    }
    if let Some(beat) = previous.get("heartbeat").and_then(Value::as_object).filter(|beat| beat.get("at").is_some_and(truthy)) {
        lines.extend(heartbeat_lines(beat, ended));
    }
    let trend = trend_line(previous.get("beats"));
    if !trend.is_empty() {
        lines.push(trend);
    }
    if !native.is_empty() {
        lines.extend([String::new(), "Crash traceback:".to_string(), trim_native(native, NATIVE_MAX)]);
    } else if state == "ok" && dumps.is_empty() {
        lines.push(NO_TRACE.to_string());
    }
    let version = previous.get("version").filter(|v| truthy(v)).map(pystr).unwrap_or_default();
    Some(json!({
        "formId": FORM_ID,
        "message": format!("Crash report: {what}"),
        "source": "crash",
        "app_version": version,
        "error_log": tail(&scrub_report(&lines.join("\n")), FIELD_MAX),
        "_hp": "",
    }))
}

/// `_save`: the report as `<prefix>-<date>-<time>[-n].json`; only the newest ten stay.
/// Its id, or `""` when the folder can't be written.
fn save(body: &Value, prefix: &str) -> String {
    let dir = crash_dir();
    let base = format!("{prefix}-{}", local("%Y%m%d-%H%M%S", now()));
    let mut id = base.clone();
    let mut n = 0;
    while dir.join(format!("{id}.json")).exists() {
        n += 1;
        id = format!("{base}-{n}");
    }
    if fs::write(dir.join(format!("{id}.json")), dumps_ascii(body)).is_err() {
        return String::new();
    }
    let mut files: Vec<PathBuf> = fs::read_dir(&dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "json") && path.file_stem().is_some_and(|stem| disk::REPORT_ID.is_match(&stem.to_string_lossy())))
        .collect();
    files.sort();
    for old in &files[..files.len().saturating_sub(KEEP_REPORTS)] {
        let _ = fs::remove_file(old);
    }
    id
}

/// `_still_running`: `pid` is another copy of this program, still running.
#[cfg(windows)]
fn still_running(pid: i64) -> bool {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{GetExitCodeProcess, OpenProcess, QueryFullProcessImageNameW, PROCESS_QUERY_LIMITED_INFORMATION};
    const STILL_ACTIVE: u32 = 259;
    if pid <= 0 || pid == i64::from(std::process::id()) {
        return false;
    }
    let Ok(pid) = u32::try_from(pid) else { return false };
    // SAFETY: the handle is checked before use and closed once; the buffers are this frame's.
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return false;
        }
        let mut code = 0u32;
        let mut name = [0u16; 1024];
        let mut size = name.len() as u32;
        let alive = GetExitCodeProcess(handle, &mut code) != 0 && code == STILL_ACTIVE && QueryFullProcessImageNameW(handle, 0, name.as_mut_ptr(), &mut size) != 0;
        CloseHandle(handle);
        // A reused process id belongs to some other program.
        let file = |path: &Path| path.file_name().map(|name| name.to_string_lossy().to_lowercase());
        alive && std::env::current_exe().ok().as_deref().and_then(file) == file(Path::new(&String::from_utf16_lossy(&name[..size as usize])))
    }
}

#[cfg(not(windows))]
fn still_running(pid: i64) -> bool {
    extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    let Ok(pid) = i32::try_from(pid) else { return false };
    // SAFETY: signal 0 only asks whether the process is there.
    pid > 0 && pid as u32 != std::process::id() && unsafe { kill(pid, 0) } == 0
}

/// Days since 1970-01-01 of a civil date.
#[cfg(any(windows, test))]
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let of_era = year - era * 400;
    let of_year = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let of_cycle = of_era * 365 + of_era / 4 - of_era / 100 + of_year;
    era * 146_097 + of_cycle - 719_468
}

/// When Windows last started, by the System log (EventLog 6005, Kernel-Boot 27, which a
/// Fast Startup boot writes too); 0 when it can't be read.
#[cfg(windows)]
fn last_boot_event() -> f64 {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    static AT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"SystemTime=['"](\d{4})-(\d\d)-(\d\d)T(\d\d):(\d\d):(\d\d)"#).expect("a fixed pattern"));
    let query = "*[System[(Provider[@Name='EventLog'] and EventID=6005) or (Provider[@Name='Microsoft-Windows-Kernel-Boot'] and EventID=27)]]";
    let out = std::process::Command::new("wevtutil").args(["qe", "System", &format!("/q:{query}"), "/rd:true", "/c:1", "/f:xml"]).creation_flags(CREATE_NO_WINDOW).output();
    let text = out.map(|out| String::from_utf8_lossy(&out.stdout).into_owned()).unwrap_or_default();
    let Some(hit) = AT.captures(&text) else { return 0.0 };
    let n = |at: usize| hit[at].parse::<i64>().unwrap_or(0);
    (days_from_civil(n(1), n(2), n(3)) * 86_400 + n(4) * 3600 + n(5) * 60 + n(6)) as f64
}

/// `_pc_restarted_since`: the PC started after `when`, so its restart ended that run.
fn pc_restarted_since(when: f64) -> bool {
    if when <= 0.0 {
        return false;
    }
    #[cfg(windows)]
    {
        // SAFETY: no arguments; it only reads the tick count.
        let up = unsafe { windows_sys::Win32::System::SystemInformation::GetTickCount64() } as f64 / 1000.0;
        // Fast Startup resumes the kernel, so its tick count keeps running: the System log says it.
        now() - up > when || last_boot_event() > when
    }
    #[cfg(target_os = "linux")]
    {
        let stat = fs::read_to_string("/proc/stat").unwrap_or_default();
        let booted = stat.lines().find_map(|line| line.strip_prefix("btime ")).and_then(|at| at.trim().parse::<f64>().ok());
        booted.unwrap_or(0.0) > when
    }
    #[cfg(target_os = "macos")]
    {
        let out = std::process::Command::new("sysctl").args(["-n", "kern.boottime"]).output();
        let text = out.map(|out| String::from_utf8_lossy(&out.stdout).into_owned()).unwrap_or_default();
        let booted = text.split("sec").nth(1).and_then(|rest| rest.trim_start_matches([' ', '=']).split(|ch: char| !ch.is_ascii_digit()).next()?.parse::<f64>().ok());
        booted.unwrap_or(0.0) > when
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    {
        false
    }
}

/// `crash_dumps`: dumps written since `since`, oldest first.
/// `_dump_folders`: (folder, name prefix, suffix, the app's own dumps).
fn dump_folders() -> Vec<(PathBuf, &'static str, &'static str, bool)> {
    if cfg!(windows) {
        let webview = crate::app_data_dir().join("webview").join("EBWebView").join("Crashpad").join("reports");
        vec![(webview, "", ".dmp", false), (crash_dir(), "ducky-", ".dmp", true)]
    } else {
        // A child process a crash signal ended.
        vec![(crash_dir(), "ducky-", ".sigcrash", false)]
    }
}

/// `crash_dumps`: each dump written since `since`, read down to its summary and cause.
fn crash_dumps(since: f64) -> Vec<Value> {
    let mut out: Vec<(f64, Value)> = Vec::new();
    for (folder, prefix, suffix, app) in dump_folders() {
        for (at, path) in super::minidump::dumps_in(&folder, prefix, suffix).into_iter().filter(|(at, _)| *at >= since) {
            let info = super::minidump::read(&path);
            let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
            out.push((at, json!({"name": name, "at": at, "code": super::minidump::code_word(&info), "summary": super::minidump::summary(&info), "cause": super::minidump::cause(&info, app)})));
        }
    }
    out.sort_by(|a, b| a.0.total_cmp(&b.0));
    out.into_iter().map(|(_, dump)| dump).collect()
}

/// `prune_dumps`: the newest few of each folder stay.
fn prune_dumps() {
    for (folder, prefix, suffix, _app) in dump_folders() {
        super::minidump::prune(&folder, prefix, suffix, super::minidump::KEEP_DUMPS);
    }
}

/// `_recent_launcher`: the launcher's part of the last record when it is from this start.
fn recent_launcher(launcher: Option<&Value>, now: f64, carried: Option<&Value>) -> Option<Value> {
    let launcher = launcher?.as_object()?;
    let started = match launcher.get("started") {
        None | Some(Value::Null) => 0.0,
        Some(value) => num(value)?,
    };
    if carried.is_some_and(|carried| !carried.is_null() && py_eq(carried, launcher.get("started").unwrap_or(&Value::Null))) {
        return None;
    }
    (0.0..=LAUNCHER_CARRY_S).contains(&(now - started)).then(|| Value::Object(launcher.clone()))
}

/// How the run before this one ended (`boot_report.previous_end` / `previous_how`).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Before {
    /// `closed`, `restart`, `signout`, `launcher`, or `""` when it may have crashed.
    pub end: String,
    /// One word (`usage_events.APP_ENDS`); `alive` while it still runs, `""` with no record.
    pub how: String,
    /// The startup stage it reached (`launch`, `hello`, `page_started`; [`furthest`]).
    pub stage: String,
    /// The `kept-` report this start saved, if any.
    pub report: String,
    /// What a native crash was, as one word (`xc0000005`, `xe0000008`), `""` when nothing
    /// recorded it. Never where: a path or module stays in the report.
    pub code: String,
}

static NATIVE_CODE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?mi)^Windows fatal exception: (?:code 0x([0-9a-f]{1,8})\b|(access violation|stack overflow|illegal instruction))").expect("a fixed pattern"));

/// The crash's exception code: the newest dump's, else the last one `native.log` names.
fn native_code(native: &str, dumps: &[Value]) -> String {
    if let Some(code) = dumps.iter().rev().filter_map(|dump| dump["code"].as_str()).find(|code| !code.is_empty()) {
        return code.into();
    }
    let Some(found) = NATIVE_CODE.captures_iter(native).last() else { return String::new() };
    match (found.get(1), found.get(2).map(|name| name.as_str().to_lowercase()).as_deref()) {
        (Some(code), _) => format!("x{:0>8}", code.as_str().to_lowercase()),
        (_, Some("access violation")) => "xc0000005".into(),
        (_, Some("stack overflow")) => "xc00000fd".into(),
        _ => "xc000001d".into(),
    }
}

/// Where a click on [`crash_question`] goes: Settings → Support lists the kept reports.
pub const SUPPORT_TAB: &str = "Support";

/// `ask_pending`'s question, as one notification for the start that kept a report. Nothing
/// is sent from here: a click opens Settings → Support, where the person reads it and sends
/// it if they want to. None when this start kept no report.
pub fn crash_question(before: &Before) -> Option<crate::notify::Alert> {
    if before.report.is_empty() {
        return None;
    }
    Some(crate::notify::Alert {
        title: "UEFN Ducky".into(),
        status: "Ducky closed unexpectedly last time.".into(),
        level: "info".into(),
        kind: "settings".into(),
        target_id: SUPPORT_TAB.into(),
        detail: "A crash report was kept on this PC. Open Settings > Support to read it and send it, if you want to.".into(),
    })
}

fn write_record(record: &Fields) {
    let _ = sealed_file::write_whole(&crash_dir().join("boot.json"), dumps_ascii(&Value::Object(record.clone())).as_bytes());
}

/// `begin`: the backend's start. If the last run ended badly its report is kept; then
/// this run's record is written (`state` `ok`). A run still going (this start hands
/// off to it) owns both files: nothing is written.
pub fn begin(version: &str) -> Before {
    let dir = crash_dir();
    if fs::create_dir_all(&dir).is_err() {
        return Before::default();
    }
    let boot = dir.join("boot.json");
    let native_path = dir.join("native.log");
    let mut previous = read_json(&boot);
    let native = fs::read(&native_path).map(|raw| String::from_utf8_lossy(&raw).into_owned()).unwrap_or_default();
    let pid = |record: &Fields| record.get("pid").filter(|v| truthy(v)).and_then(num).map_or(0, |pid| pid as i64);
    if !previous.is_empty() && still_running(pid(&previous)) {
        return Before { how: "alive".into(), ..Before::default() };
    }
    let stopped = read_json(&dir.join("stopped.json"));
    if !previous.is_empty() && pid(&stopped) == previous.get("pid").and_then(num).map_or(-1, |pid| pid as i64) {
        previous.insert("state".into(), json!("stopped"));
    }
    let _ = fs::remove_file(dir.join("stopped.json"));
    let started = num_or_0(&previous, "started");
    let restarted = !previous.is_empty() && pc_restarted_since(started);
    let dumps = if started != 0.0 { crash_dumps(started) } else { Vec::new() };
    let mut ends: Vec<f64> = dumps.iter().filter_map(|dump| dump.get("at").filter(|v| truthy(v)).and_then(num)).collect();
    if !native.trim().is_empty() {
        if let Ok(at) = fs::metadata(&native_path).and_then(|meta| meta.modified()) {
            ends.push(at.duration_since(UNIX_EPOCH).map_or(0.0, |at| at.as_secs_f64()));
        }
    }
    let state = previous.get("state").filter(|v| truthy(v)).map(pystr).unwrap_or_default();
    let clean = CLEAN_ENDS.contains(&state.as_str()) && native.trim().is_empty();
    let mut before = Before::default();
    if !previous.is_empty() {
        before.end = if clean { "closed".into() } else { ended_on_purpose(&previous, restarted, &dumps).into() };
        before.how = if clean {
            state.clone()
        } else if !before.end.is_empty() {
            before.end.clone()
        } else if !native.trim().is_empty() || !dumps.is_empty() {
            "native".into()
        } else {
            match state.as_str() {
                "fatal" | "stuck" => state.clone(),
                "ok" => "running".into(),
                _ => "starting".into(),
            }
        };
        before.stage = furthest(&stage_rows(previous.get("stages")));
        if before.how == "native" {
            before.code = native_code(&native, &dumps);
        }
        let ended = ends.iter().copied().reduce(f64::max);
        let body = build_report(&previous, &native, restarted, &dumps, ended);
        prune_dumps();
        if let Some(body) = body {
            // The record goes first: a start that fails while saving must not report it again.
            let _ = fs::remove_file(&boot);
            let _ = fs::write(&native_path, "");
            before.report = save(&body, "kept");
        }
    }
    let at = now();
    let mut record = Fields::new();
    for (name, value) in [
        ("version", json!(version)),
        ("started", json!(at)),
        ("pid", json!(std::process::id())),
        ("os", json!(format!("{} {}", std::env::consts::OS, std::env::consts::ARCH))),
        ("state", json!("ok")),
        ("stages", json!([["launch", 0.0]])),
    ] {
        record.insert(name.into(), value);
    }
    if let Some(launcher) = recent_launcher(previous.get("launcher"), at, previous.get(LAUNCHER_CARRIED_KEY)) {
        record.insert(LAUNCHER_CARRIED_KEY.into(), launcher.get("started").cloned().unwrap_or(Value::Null));
        record.insert("launcher".into(), launcher);
    }
    let mut early = record_lock();
    for (name, note) in early.drain(..) {
        add_stage(&mut record, &name, &note);
    }
    write_record(&record);
    before
}

/// `mark`: `closed` on an exit on purpose, `handoff` when another copy took over, `fatal`
/// with the error a failed start showed. Only this run's record is changed; a `fatal` or
/// `stuck` run keeps its state when it then closes.
pub fn mark(state: &str, error: &str) {
    let _one = record_lock();
    let dir = crash_dir();
    let mut record = read_json(&dir.join("boot.json"));
    if record.get("pid").and_then(num) != Some(f64::from(std::process::id())) {
        return;
    }
    let was = record.get("state").and_then(Value::as_str).unwrap_or_default();
    if !(state == "closed" && ["fatal", "stuck"].contains(&was)) {
        record.insert("state".into(), json!(state));
    }
    if !error.is_empty() {
        record.insert("error".into(), json!(tail(&scrub_report(error), 4000)));
    }
    write_record(&record);
    if ["handoff", "closed"].contains(&state) {
        // Exiting on purpose: the crash file must not look like a crash next time.
        let _ = fs::write(dir.join("native.log"), "");
    }
}

/// The run's own record, when it is this process's (another copy that took over owns it).
fn own_record() -> Option<Fields> {
    let record = read_json(&crash_dir().join("boot.json"));
    (record.get("pid").and_then(num) == Some(f64::from(std::process::id()))).then_some(record)
}

/// `round(value, digits)`: the exact value rounded, halves to even.
fn round(value: f64, digits: usize) -> f64 {
    format!("{value:.digits$}").parse().unwrap_or(value)
}

const GB: f64 = 1024.0 * 1024.0 * 1024.0;
const MB: f64 = 1024.0 * 1024.0;
/// The launch's first beat plus the last ~4.5 minutes.
const BEATS_KEPT: usize = 10;
const TOP_OTHER_N: usize = 3;
/// Windows' own memory accounting, not programs anyone can close.
const NOT_PROGRAMS: [&str; 7] = ["system", "registry", "memory compression", "secure system", "idle", "system idle process", ""];
const STAGES_KEPT: usize = 60;
/// `memory_history`: a run's file is set aside at this size and a new one started.
const HISTORY_FILE_MAX: usize = 1024 * 1024;
/// `memory_history`: the runs whose samples are kept, this one included.
const HISTORY_RUNS: usize = 10;

/// The PC's commit charge and its limit in GB: what every program has asked for, against RAM
/// plus the page file (a full commit ends programs while RAM still looks free). None where it
/// can't be read.
#[cfg(windows)]
fn commit_gb() -> Option<(f64, f64)> {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    // SAFETY: a zeroed plain struct with its length set; the call only fills it.
    let mut stat: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    stat.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
    // SAFETY: a valid pointer to the struct above.
    if unsafe { GlobalMemoryStatusEx(&mut stat) } == 0 {
        return None;
    }
    Some((stat.ullTotalPageFile.saturating_sub(stat.ullAvailPageFile) as f64 / GB, stat.ullTotalPageFile as f64 / GB))
}

#[cfg(target_os = "linux")]
fn commit_gb() -> Option<(f64, f64)> {
    meminfo_commit(&fs::read_to_string("/proc/meminfo").ok()?)
}

#[cfg(not(any(windows, target_os = "linux")))]
fn commit_gb() -> Option<(f64, f64)> {
    None
}

/// What the system may still promise to programs, and its limit, in GB, with what Windows can
/// still add to its page file (it does when a program asks for more than is left). None where
/// it keeps no limit: on a Mac, and on Linux unless it is told to (`vm.overcommit_memory` 2),
/// where `Committed_AS` passes `CommitLimit` on a healthy PC.
pub fn promise_left_gb() -> Option<(f64, f64)> {
    if cfg!(target_os = "linux") && fs::read_to_string("/proc/sys/vm/overcommit_memory").ok()?.trim() != "2" {
        return None;
    }
    let room = crate::proc::page_file_room()? as f64 / GB;
    commit_gb().map(|(commit, limit)| ((limit - commit).max(0.0) + room, limit + room))
}

/// `Committed_AS` and `CommitLimit` of a `/proc/meminfo` text, in GB.
#[cfg_attr(not(any(test, target_os = "linux")), allow(dead_code))]
fn meminfo_commit(text: &str) -> Option<(f64, f64)> {
    let kb = |name: &str| text.lines().find_map(|line| line.strip_prefix(name)?.strip_prefix(':')?.split_whitespace().next()?.parse::<f64>().ok());
    let per_gb = 1024.0 * 1024.0;
    Some((kb("Committed_AS")? / per_gb, kb("CommitLimit")? / per_gb))
}

/// A history file's run key (`<started µs, 20 digits>-<pid>`), for `memory-<key>[-previous].jsonl`.
fn history_key(name: &str) -> Option<&str> {
    let stem = name.strip_prefix("memory-")?.strip_suffix(".jsonl")?;
    let stem = stem.strip_suffix("-previous").unwrap_or(stem);
    let (micros, pid) = stem.split_once('-')?;
    let digits = |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
    (micros.len() == 20 && digits(micros) && digits(pid)).then_some(stem)
}

/// `memory_history.append`: one beat's numbers, with the run's version, pid and start, as a
/// line of this run's file in `folder`. Over [`HISTORY_FILE_MAX`] the file becomes the run's
/// `-previous` one; only the newest [`HISTORY_RUNS`] runs stay. No names, no paths: numbers.
fn append_memory_history(folder: &Path, record: &Fields, beat: &Fields) -> std::io::Result<()> {
    let started = num_or_0(record, "started");
    let pid = record.get("pid").and_then(num).unwrap_or(0.0) as i64;
    let key = format!("{:020}-{pid}", (started * 1_000_000.0) as i64);
    let mut sample: Fields = beat.iter().filter(|(_, value)| value.is_number()).map(|(name, value)| (name.clone(), value.clone())).collect();
    let version: String = record.get("version").map(pystr).unwrap_or_default().chars().take(64).collect();
    sample.insert("version".into(), json!(version));
    sample.insert("pid".into(), json!(pid));
    sample.insert("started".into(), json!(started));
    let line = format!("{}\n", Value::Object(sample));
    if line.len() > HISTORY_FILE_MAX {
        return Ok(());
    }
    fs::create_dir_all(folder)?;
    let path = folder.join(format!("memory-{key}.jsonl"));
    let size = fs::metadata(&path).map_or(0, |meta| meta.len() as usize);
    let rotated = size + line.len() > HISTORY_FILE_MAX;
    if rotated {
        fs::rename(&path, folder.join(format!("memory-{key}-previous.jsonl")))?;
    }
    let mut file = fs::OpenOptions::new().create(true).append(true).open(&path)?;
    std::io::Write::write_all(&mut file, line.as_bytes())?;
    if size == 0 || rotated {
        prune_memory_history(folder, &key);
    }
    Ok(())
}

/// The newest [`HISTORY_RUNS`] runs' files stay; this run's always, even if the clock went back.
fn prune_memory_history(folder: &Path, current: &str) {
    let mut runs: BTreeMap<String, Vec<PathBuf>> = BTreeMap::new();
    for entry in fs::read_dir(folder).into_iter().flatten().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if let Some(key) = history_key(&name).filter(|_| entry.path().is_file()) {
            runs.entry(key.to_string()).or_default().push(entry.path());
        }
    }
    // Keys are zero-padded start times: the newest sort last.
    let mut keep: HashSet<&str> = runs.keys().rev().filter(|key| *key != current).take(HISTORY_RUNS - 1).map(String::as_str).collect();
    keep.insert(current);
    for (key, paths) in &runs {
        if !keep.contains(key.as_str()) {
            for path in paths {
                let _ = fs::remove_file(path);
            }
        }
    }
}

/// `_is_webview`: a WebView helper process (WebView2; WebKitGTK's on Linux, WebKit's on macOS).
pub(crate) fn is_webview(name: &str) -> bool {
    let name = name.to_lowercase();
    if name == "msedgewebview2.exe" {
        return true;
    }
    if cfg!(target_os = "macos") {
        return name.starts_with("com.apple.webkit");
    }
    cfg!(target_os = "linux") && ["webkitwebproc", "webkitnetworkp", "webkitgpuproc"].iter().any(|prefix| name.starts_with(prefix))
}

/// The window's process: the nearest one above `pid` that is the same program (the window and
/// its backend are both `UEFN-Ducky.exe`), or the older layout's `Ducky-Launcher.exe`. Looked
/// for under that old name alone, WebView2 (its child, our sibling) read 0 GB in every report.
pub(crate) fn window_of(procs: &crate::proc::Table, pid: i64) -> Option<i64> {
    let own = procs.get(&pid)?;
    let names = [own.name.as_str(), "Ducky-Launcher.exe", "Ducky-Launcher"];
    let mut at = own.ppid;
    for _ in 0..16 {
        let proc = procs.get(&at)?;
        if names.iter().any(|name| proc.name.eq_ignore_ascii_case(name)) {
            return Some(at);
        }
        at = proc.ppid;
    }
    None
}

/// `process_census`: what else held memory at a beat. `agents_mb` / `agents_n`: every
/// process of Ducky's own (`proc::own_tree`) but WebView2; `top_other`: the biggest programs
/// outside Ducky, summed by name, `[name, MB]` (kept on this PC; only a report the
/// person sends names them).
pub fn census(procs: &crate::proc::Table, root: i64, mine: &[i64], launcher: Option<i64>) -> Fields {
    let agents: Vec<&crate::proc::Proc> = mine.iter().filter(|pid| **pid != root && Some(**pid) != launcher).filter_map(|pid| procs.get(pid)).filter(|p| !is_webview(&p.name)).collect();
    let mut by_name: Vec<(String, u64)> = Vec::new();
    let mut pids: Vec<&i64> = procs.keys().collect();
    pids.sort_unstable();
    for pid in pids {
        let proc = &procs[pid];
        if mine.contains(pid) || NOT_PROGRAMS.contains(&proc.name.to_lowercase().as_str()) {
            continue;
        }
        let name = if proc.name.to_lowercase().ends_with(".exe") { &proc.name[..proc.name.len() - 4] } else { &proc.name };
        match by_name.iter_mut().find(|(known, _)| known == name) {
            Some(slot) => slot.1 += proc.private,
            None => by_name.push((name.to_string(), proc.private)),
        }
    }
    // Python's sort is stable: equal sizes keep their first-seen order.
    by_name.sort_by(|a, b| b.1.cmp(&a.1));
    let agents_mb: u64 = agents.iter().map(|p| p.private).sum();
    let top: Vec<Value> = by_name.into_iter().take(TOP_OTHER_N).map(|(name, size)| json!([name, (size as f64 / MB).round_ties_even() as i64])).collect();
    Fields::from_iter([
        ("agents_mb".to_string(), json!((agents_mb as f64 / MB).round_ties_even() as i64)),
        ("agents_n".to_string(), json!(agents.len())),
        ("top_other".to_string(), json!(top)),
    ])
}

/// `_memory_sample`: the PC's free memory, the app's and its WebView2's private bytes,
/// threads, handles, what else held memory, and the running agents. What can't be
/// read is left out. Call from a blocking thread.
pub fn memory_sample(agents: Option<usize>) -> Fields {
    let mut beat = Fields::from_iter([("at".to_string(), json!(round(now(), 1)))]);
    let (total, free) = crate::proc::memory();
    if total > 0 {
        beat.insert("free_gb".into(), json!(round(free as f64 / GB, 2)));
        beat.insert("total_gb".into(), json!(round(total as f64 / GB, 1)));
    }
    if let Some((commit, limit)) = commit_gb() {
        beat.insert("commit_gb".into(), json!(round(commit, 1)));
        beat.insert("commit_limit_gb".into(), json!(round(limit, 1)));
    }
    let procs = crate::proc::table();
    let me = i64::from(std::process::id());
    if let Some(own) = procs.get(&me) {
        beat.insert("app_gb".into(), json!(round(own.private as f64 / GB, 2)));
        beat.insert("app_mb".into(), json!(round(own.private as f64 / MB, 1)));
        beat.insert("threads".into(), json!(own.threads));
        beat.insert("handles".into(), json!(own.handles));
        let launcher = window_of(&procs, me);
        let mine = crate::proc::own_tree(&procs, launcher.unwrap_or(me));
        let webview: u64 = mine.iter().filter_map(|pid| procs.get(pid)).filter(|p| is_webview(&p.name)).map(|p| p.private).sum();
        beat.insert("webview_gb".into(), json!(round(webview as f64 / GB, 2)));
        beat.insert("webview_mb".into(), json!(round(webview as f64 / MB, 1)));
        if let Some(launcher) = launcher.and_then(|pid| procs.get(&pid)) {
            beat.insert("launcher_mb".into(), json!(round(launcher.private as f64 / MB, 1)));
        }
        beat.extend(census(&procs, me, &mine, launcher));
    }
    if let Some(agents) = agents {
        beat.insert("agents".into(), json!(agents));
    }
    beat
}

/// `heartbeat`: one memory sample into this run's record, and the last few kept for the
/// report's trend. False once the run ended on purpose or the record is another's.
pub fn heartbeat(agents: Option<usize>) -> bool {
    let going = |record: &Fields| !record.get("state").and_then(Value::as_str).is_some_and(|state| CLEAN_ENDS.contains(&state));
    if !own_record().is_some_and(|record| going(&record)) {
        return false;
    }
    // Measured first: counting every process takes long enough for a stage to be written
    // in between, and a record read before that would put the old one back.
    let beat = memory_sample(agents);
    let _one = record_lock();
    let Some(mut record) = own_record().filter(going) else { return false };
    let kept: Fields = ["at", "free_gb", "app_gb", "webview_gb"].iter().filter_map(|key| Some((key.to_string(), beat.get(*key)?.clone()))).collect();
    let beats = record.get("beats").and_then(Value::as_array).cloned().unwrap_or_default();
    // The launch's first beat stays, so the trend covers the whole run.
    let rest = beats.get(1..).unwrap_or_default();
    let mut kept_beats: Vec<Value> = beats.first().cloned().into_iter().collect();
    kept_beats.extend(rest[rest.len().saturating_sub(BEATS_KEPT - 2)..].iter().cloned());
    kept_beats.push(Value::Object(kept));
    let sample = beat.clone();
    record.insert("heartbeat".into(), Value::Object(beat));
    record.insert("beats".into(), kept_beats.into());
    write_record(&record);
    // A full disk never stops the beat: the history is a local extra.
    let _ = append_memory_history(&crash_dir().join("memory"), &record, &sample);
    true
}

/// `start_heartbeat`: a beat every 30 s until the run ends on purpose. `agents` counts
/// the turns running now.
pub async fn run_heartbeat(agents: impl Fn() -> usize + Send + 'static) {
    loop {
        let count = agents();
        if !tokio::task::spawn_blocking(move || heartbeat(Some(count))).await.unwrap_or(false) {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_secs_f64(HEARTBEAT_S)).await;
    }
}

/// `stage`: one startup stage, seconds since the run started, the last 60 kept.
pub fn stage(name: &str) {
    stage_note(name, "");
}

/// [`stage`] with a short note the report prints after the stage's time (`[name, s, note]`).
pub fn stage_note(name: &str, note: &str) {
    let mut early = record_lock();
    let Some(mut record) = own_record() else {
        early.push((name.to_string(), note.to_string()));
        return;
    };
    add_stage(&mut record, name, note);
    write_record(&record);
}

fn add_stage(record: &mut Fields, name: &str, note: &str) {
    let offset = now() - num_or_0(record, "started");
    let mut stages = record.get("stages").and_then(Value::as_array).cloned().unwrap_or_default();
    stages.push(if note.is_empty() { json!([name, round(offset, 2)]) } else { json!([name, round(offset, 2), note]) });
    let cut = stages.len().saturating_sub(STAGES_KEPT);
    record.insert("stages".into(), stages.split_off(cut).into());
}

/// The window page's last memory numbers (`utils/memoryStats.ts`: `js_heap_mb`,
/// `dom_nodes`, `cached_chats`, `cached_chat_mb`, `mounted_chat_panes`), sent once a
/// minute in its `report_ui_perf` batch as a `ui_memory` entry.
static WINDOW_MEMORY: std::sync::Mutex<Option<Value>> = std::sync::Mutex::new(None);

/// Keep the window's latest `ui_memory` entry, without its perf-entry fields.
pub fn note_window_memory(entry: &Fields) {
    let mut stats = entry.clone();
    for key in ["kind", "name", "duration_ms"] {
        stats.remove(key);
    }
    stats.insert("at".into(), json!(round(now(), 1)));
    *WINDOW_MEMORY.lock().unwrap_or_else(|e| e.into_inner()) = Some(Value::Object(stats));
}

/// The last memory numbers the window sent; None until its first.
pub fn window_memory() -> Option<Value> {
    WINDOW_MEMORY.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// The parity tests' way in: `build_report` / `trim_native` on what the test lays out.
pub fn check(what: &str, given: &Value) -> Value {
    let none = Fields::new();
    let previous = given["previous"].as_object().unwrap_or(&none);
    let native = given["native"].as_str().unwrap_or_default();
    let dumps = given["dumps"].as_array().cloned().unwrap_or_default();
    let restarted = given["restarted"].as_bool().unwrap_or(false);
    match what {
        "trim_native" => json!(trim_native(native, given["limit"].as_u64().map_or(NATIVE_MAX, |n| n as usize))),
        "ended_on_purpose" => json!(ended_on_purpose(previous, restarted, &dumps)),
        "minidump" => super::minidump::check(given),
        "census" => {
            let procs = crate::api::health::table_of(&given["procs"]);
            let root = crate::store::pyjson::int(&given["root"]);
            let mine = crate::proc::own_tree(&procs, root);
            Value::Object(census(&procs, root, &mine, given["launcher"].as_i64()))
        }
        _ => build_report(previous, native, restarted, &dumps, given["ended"].as_f64()).unwrap_or(Value::Null),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    thread_local! {
        /// The crash folder of the test on this thread; never the PC's own.
        pub(super) static DIR: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
    }

    /// [`RECORD`] is the whole process's: another test's `begin` would take the early stages of
    /// this one, so the tests that begin a run go one after the other.
    fn turn() -> std::sync::MutexGuard<'static, ()> {
        static TURN: Mutex<()> = Mutex::new(());
        TURN.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[test]
    fn a_stage_said_before_the_record_is_written_is_in_it() {
        let _turn = turn();
        let dir = std::env::temp_dir().join(format!("ducky-boot-record-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        DIR.with(|at| *at.borrow_mut() = Some(dir.clone()));
        let stages = || own_record().map(|record| stage_rows(record.get("stages")).into_iter().map(|(name, _)| name).collect::<Vec<_>>()).unwrap_or_default();
        stage("page_early");
        assert!(own_record().is_none(), "no record yet: nothing is written");
        assert_eq!(begin("1.2.3").how, "", "no run before this one");
        assert_eq!(stages().first().map(String::as_str), Some("launch"));
        assert!(stages().iter().any(|name| name == "page_early"), "{:?}", stages());
        stage("hello");
        assert!(heartbeat(Some(0)) && stages().iter().any(|name| name == "hello"), "a beat keeps the stages");
        mark("closed", "");
        assert!(!heartbeat(Some(0)), "a run that closed beats no more");
        DIR.with(|at| *at.borrow_mut() = None);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_page_error_is_kept_in_the_record_and_printed_with_its_stage() {
        let _turn = turn();
        let dir = std::env::temp_dir().join(format!("ducky-boot-page-error-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        DIR.with(|at| *at.borrow_mut() = Some(dir.clone()));
        begin("1.2.3");
        stage("hello");
        stage_note("page_error", &page_error_line("boot.js: Cannot read properties of undefined\n    at f (index.js:1)"));
        let record = own_record().expect("this run's record");
        let rows = record["stages"].as_array().unwrap();
        let error = rows.iter().find(|row| row[0] == "page_error").expect("the page's error is a stage");
        assert_eq!(error[2], "boot.js: Cannot read properties of undefined", "its first line only");
        assert!(rows.iter().filter(|row| row[0] == "hello").all(|row| row.as_array().unwrap().len() == 2), "a plain stage carries no note");
        // The window stayed blank and the run then died: the report says what the page hit.
        let body = build_report(&record, "", false, &[], None).unwrap();
        let log = body["error_log"].as_str().unwrap();
        let listed = log.lines().find(|line| line.starts_with("Stages: ")).unwrap_or_default();
        assert!(listed.contains(", page_error ") && listed.ends_with("s: boot.js: Cannot read properties of undefined"), "{log}");
        DIR.with(|at| *at.borrow_mut() = None);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_run_closed_by_a_sign_out_signal_is_no_crash_at_the_next_start() {
        let _turn = turn();
        let dir = std::env::temp_dir().join(format!("ducky-boot-signal-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        DIR.with(|at| *at.borrow_mut() = Some(dir.clone()));
        begin("1.2.3");
        stage("hello");
        // What the signal's handler runs, before the graceful end that may never come.
        mark("closed", "");
        let record = own_record().unwrap();
        assert_eq!(record["state"], "closed");
        // What the next start's `begin` reads: a clean end (`CLEAN_ENDS`, an empty native log)
        // builds no report. A second `begin` here would prune the PC's own dump folders.
        assert_eq!(fs::read_to_string(dir.join("native.log")).unwrap_or_default(), "");
        assert!(CLEAN_ENDS.contains(&"closed"));
        assert_eq!(build_report(&record, "", false, &[], None), None, "no crash counted");
        DIR.with(|at| *at.borrow_mut() = None);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_run_is_counted_by_how_far_its_window_got() {
        let of = |names: &[&str]| furthest(&names.iter().map(|name| (name.to_string(), 0.0)).collect::<Vec<_>>());
        assert_eq!(of(&["launch", "hello"]), "hello");
        // The window speaks before or after the backend's own `hello`.
        assert_eq!(of(&["launch", "webview_ready", "hello"]), "webview_ready");
        assert_eq!(of(&["launch", "hello", "webview_ready", "page_loaded", "page_missing"]), "page_loaded");
        assert_eq!(of(&["launch", "hello", "page_missing"]), "page_missing", "no browser at all");
        // A page reports its start before its load is over, and its error too.
        assert_eq!(of(&["hello", "webview_ready", "page_started", "page_loaded"]), "page_started");
        assert_eq!(of(&["hello", "webview_ready", "page_error", "page_loaded"]), "page_error");
        assert_eq!(of(&["launch", "hello", "in_tray"]), "in_tray");
        assert_eq!(of(&[]), "");
    }

    #[test]
    fn a_native_crash_is_one_code_and_never_a_place() {
        assert_eq!(native_code("Windows fatal exception: access violation\n  File \"C:/Users/x/a.py\"", &[]), "xc0000005");
        assert_eq!(native_code("Windows fatal exception: code 0x8001010d\n\nWindows fatal exception: code 0xC000001D\n", &[]), "xc000001d", "the last one ended the run");
        assert_eq!(native_code("Windows fatal exception: access violation", &[json!({"code": "xe0000008"}), json!({"code": ""})]), "xe0000008", "a dump knows better");
        assert_eq!(native_code("something else at 0xdeadbeef", &[json!({"summary": "no exception recorded"})]), "");
    }

    #[test]
    fn a_start_that_kept_a_report_asks_once_and_sends_nothing() {
        assert!(crash_question(&Before::default()).is_none(), "no report: no question");
        let kept = Before { report: "kept-20261224-101500".into(), ..Before::default() };
        let ask = crash_question(&kept).expect("the question");
        assert_eq!((ask.kind.as_str(), ask.target_id.as_str()), ("settings", SUPPORT_TAB), "a click opens Settings > Support");
        assert!(ask.detail.contains("Settings > Support") && ask.status.contains("closed unexpectedly"));
    }

    #[test]
    fn a_beat_carries_the_commit_charge_and_the_report_prints_it() {
        let meminfo = "MemTotal:       16303916 kB\nCommitLimit:    20449152 kB\nCommitted_AS:   18874368 kB\n";
        let (commit, limit) = meminfo_commit(meminfo).expect("both lines");
        assert_eq!((round(commit, 1), round(limit, 1)), (18.0, 19.5));
        assert_eq!(meminfo_commit("MemTotal: 1 kB\n"), None);
        let beat = json!({"at": 100.0, "free_gb": 0.4, "total_gb": 16.0, "commit_gb": 18.0, "commit_limit_gb": 19.5}).as_object().unwrap().clone();
        assert!(heartbeat_lines(&beat, Some(110.0))[0].contains("commit 18 of 20 GB"), "{:?}", heartbeat_lines(&beat, Some(110.0)));
        if cfg!(any(windows, target_os = "linux")) {
            let sample = memory_sample(None);
            assert!(sample.contains_key("commit_gb") && sample.contains_key("commit_limit_gb"), "{sample:?}");
        }
        let promise = promise_left_gb();
        assert!(promise.is_some() || !cfg!(windows), "Windows always has a limit");
        if let Some((left, limit)) = promise {
            assert!(left >= 0.0 && left <= limit && limit > 0.0, "{left} of {limit}");
        }
    }

    #[test]
    fn the_memory_history_keeps_numbers_rotates_at_one_mib_and_keeps_ten_runs() {
        let dir = std::env::temp_dir().join(format!("ducky-memory-history-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let record = json!({"version": "1.2.3", "pid": 42, "started": 1000.5}).as_object().unwrap().clone();
        let beat = json!({"at": 1030.0, "app_mb": 123.4, "top_other": [["private-name", 4]], "os": "windows"}).as_object().unwrap().clone();
        append_memory_history(&dir, &record, &beat).unwrap();
        let file = dir.join("memory-00000000001000500000-42.jsonl");
        let line: Value = serde_json::from_str(fs::read_to_string(&file).unwrap().trim()).unwrap();
        assert_eq!(line, json!({"at": 1030.0, "app_mb": 123.4, "version": "1.2.3", "pid": 42, "started": 1000.5}), "numbers only: no names");
        // A full file becomes the run's previous one.
        fs::write(&file, "x".repeat(HISTORY_FILE_MAX - 10)).unwrap();
        append_memory_history(&dir, &record, &beat).unwrap();
        assert!(dir.join("memory-00000000001000500000-42-previous.jsonl").is_file());
        assert_eq!(fs::read_to_string(&file).unwrap().lines().count(), 1);
        // Eleven older runs: the newest nine stay beside this one.
        for run in 1..=11 {
            fs::write(dir.join(format!("memory-{:020}-7.jsonl", run)), "{}\n").unwrap();
        }
        fs::write(dir.join("notes.txt"), "not ours").unwrap();
        prune_memory_history(&dir, "00000000001000500000-42");
        let mut left: Vec<String> = fs::read_dir(&dir).unwrap().flatten().map(|entry| entry.file_name().to_string_lossy().into_owned()).collect();
        left.sort();
        assert_eq!(left.len(), 12, "{left:?}");
        assert!(!left.contains(&format!("memory-{:020}-7.jsonl", 1)) && !left.contains(&format!("memory-{:020}-7.jsonl", 2)), "the two oldest went");
        assert!(left.contains(&"notes.txt".to_string()), "other files are left alone");
        assert_eq!(history_key("memory-123-4.jsonl"), None);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_page_error_keeps_file_names_and_drops_folders() {
        assert_eq!(page_error_line("Could not load http://127.0.0.1:4199/assets/index-x.js"), "Could not load index-x.js");
        assert_eq!(page_error_line("Failed at C:\\Users\\someone\\AppData\\app\\boot.js:3:9 now"), "Failed at boot.js:3:9 now");
        // A name with a space in it leaves no part behind, on any system.
        assert_eq!(page_error_line("Failed at C:\\Users\\Ann Lee\\AppData\\app\\boot.js:3:9 now"), "Failed at boot.js:3:9 now");
        assert_eq!(page_error_line("Failed at /home/ann lee/app/boot.js now"), "Failed at boot.js now");
        assert_eq!(page_error_line("Failed (file:///C:/Users/Ann Lee/x/a.js) in assets/index-x.js"), "Failed (index-x.js");
        assert_eq!(page_error_line(&"x".repeat(500)).chars().count(), 200);
        assert_eq!(page_error_line("  \n"), "");
    }

    #[test]
    fn window_memory_returns_the_last_stats_sent() {
        let entry = |heap: i64| json!({"kind": "ui_memory", "name": "window", "duration_ms": 0, "js_heap_mb": heap, "dom_nodes": 48210, "cached_chats": 9}).as_object().unwrap().clone();
        note_window_memory(&entry(310));
        note_window_memory(&entry(280));
        let kept = window_memory().unwrap();
        assert_eq!(kept["js_heap_mb"], 280);
        assert_eq!(kept["dom_nodes"], 48210);
        assert!(kept.get("kind").is_none() && kept.get("duration_ms").is_none() && kept["at"].as_f64().is_some());
    }

    #[test]
    fn the_window_is_found_whatever_its_program_is_called() {
        let table = |rows: &[(i64, i64, &str)]| -> crate::proc::Table {
            rows.iter().map(|(pid, ppid, name)| (*pid, crate::proc::Proc { pid: *pid, ppid: *ppid, name: name.to_string(), ..Default::default() })).collect()
        };
        // 1.2.551 on Windows: the window, its backend and its WebView2, all under Explorer.
        let now = table(&[(1, 0, "explorer.exe"), (10, 1, "UEFN-Ducky.exe"), (11, 10, "UEFN-Ducky.exe"), (12, 10, "msedgewebview2.exe")]);
        assert_eq!(window_of(&now, 11), Some(10));
        assert!(crate::proc::tree(&now, 10).contains(&12), "its WebView2 is counted");
        let older = table(&[(10, 1, "ducky-launcher.exe"), (11, 10, "Ducky-Backend.exe")]);
        assert_eq!(window_of(&older, 11), Some(10));
        assert_eq!(window_of(&table(&[(5, 0, "cargo.exe"), (11, 5, "backend-test.exe")]), 11), None);
    }

    #[test]
    fn a_report_says_which_launch_its_launcher_line_is_about() {
        let line = |launcher: Value, carried: Value| {
            launcher_line(json!({"pid": 42, "started": 1000.0, "launcher": launcher, "launcher_carried": carried}).as_object().unwrap())
        };
        let none = Value::Null;
        assert_eq!(line(json!({"backend_pid": 42, "started": 998.0, "exit_code": 0, "exit_reason": "ok"}), none.clone()), "Launcher: exit 0 ok");
        // It gave up on this backend before the hello: still this run's launcher.
        assert_eq!(line(json!({"started": 998.0, "exit_code": 23, "exit_reason": "no_hello"}), none.clone()), "Launcher: exit 23 no_hello");
        // Dec 3 2026: the entry of a launch 40 s before, on a run that had started fine.
        assert_eq!(line(json!({"started": 960.0, "exit_code": 22, "exit_reason": "crash_loop"}), json!(960.0)), "Another launch: exit 22 crash_loop");
        // A second launch that failed while this one ran, and one with another backend.
        assert_eq!(line(json!({"started": 1900.0, "exit_code": 23, "exit_reason": "no_hello"}), none.clone()), "Another launch: exit 23 no_hello");
        assert_eq!(line(json!({"backend_pid": 7, "started": 998.0, "exit_code": 0, "exit_reason": "ok"}), none), "Another launch: exit 0 ok");
    }

    #[test]
    fn a_civil_date_counts_its_days_from_1970() {
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(days_from_civil(2000, 3, 1), 11_017);
        assert_eq!(days_from_civil(2026, 11, 28), 20_785);
    }

    #[test]
    fn a_long_native_log_keeps_its_fault_line_and_crashing_thread() {
        let other = format!("Thread 0x2 (most recent call first):\n{}", "  File \"x.py\", line 1 in f\n".repeat(80));
        let log = format!(
            "Windows fatal exception: access violation\n\n{other}\n\nCurrent thread 0x1 (most recent call first):\n  File \"a.py\", line 9 in crash\n\n{other}\n\nThread 0x3 (most recent call first):\n  File \"main.py\", line 1 in <module>"
        );
        // 2000: room for one of the two other threads (each capped at 1200), so one is dropped.
        let out = trim_native(&log, 2000);
        assert!(out.starts_with("Windows fatal exception: access violation"));
        assert!(out.contains("Current thread 0x1") && out.contains("main.py") && out.contains("more thread"));
        assert!(clen(&out) <= 2000);
        assert_eq!(trim_native("Fatal Python error: x\nStack (most recent call first):\n  File \"a\"", 5000), "Fatal Python error: x\nStack (most recent call first):\n  File \"a\"");
    }

    #[test]
    fn a_clean_end_writes_no_report_and_a_run_left_at_ok_does() {
        let record = |state: &str| json!({"state": state, "version": "1.2.3", "started": 0, "stages": [["launch", 0.0], ["window", 1.25]]}).as_object().unwrap().clone();
        assert_eq!(build_report(&record("closed"), "", false, &[], None), None);
        assert_eq!(build_report(&record("ok"), "", true, &[], None), None);
        let body = build_report(&record("ok"), "", false, &[], None).unwrap();
        assert_eq!(body["message"], "Crash report: Ducky closed by itself while running");
        let log = body["error_log"].as_str().unwrap();
        assert!(log.contains("Started ?\nStages: launch 0.0s, window 1.2s") && log.ends_with(NO_TRACE), "{log}");
    }
}
