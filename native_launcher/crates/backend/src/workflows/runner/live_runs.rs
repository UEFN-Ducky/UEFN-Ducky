//! Run state every process can see, and Stop across processes (`automations/live_runs.py`).
//!
//! Each run has `workflow-runs/<sha256(wid\0run)>.json` in AppData (its live events, its
//! process); Stop from any process drops a `.stop` file beside it, which the running
//! process sees at its next step boundary or wait tick.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, SystemTime};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::api::uuid4;
use crate::store::now;

const DAY_S: f64 = 86400.0;
const KINDS: [&str; 3] = ["workflow_run", "workflow_step", "workflow_output"];

static LOCK: Mutex<()> = Mutex::new(());
pub const PROCESS_ENDED: &str = "The process running this workflow ended.";
/// A hidden card's marker is kept this long: its run left the list after a day.
/// ponytail: by age alone; a card hidden a week before its run ended would show again.
const DISMISSAL_KEPT: Duration = Duration::from_secs(7 * 86400);

/// A file's time and size: the same pair means it was not written again.
type Stamp = (Option<SystemTime>, u64);
/// Each run file as last read. The panel asks for every run each second while one is live;
/// with 95 run files and 664 markers that was 759 files opened a second (Dec 10 2026).
static RUN_FILES: LazyLock<Mutex<HashMap<PathBuf, (Stamp, Value)>>> = LazyLock::new(Mutex::default);
/// The files kept there are at most this much text together (parsed, a few times that).
/// ponytail: a file past it is read again each time; keep rows without their outputs if a
/// day of runs is often bigger.
const KEPT_BYTES: u64 = 8 * 1024 * 1024;
/// The hidden cards as last read: (their folder, its time, the rows).
static DISMISSED: Mutex<Option<(PathBuf, SystemTime, Vec<Value>)>> = Mutex::new(None);

fn directory(data_dir: &Path) -> PathBuf {
    data_dir.join("workflow-runs")
}

fn path(data_dir: &Path, workflow_id: &str, run_id: &str, suffix: &str) -> PathBuf {
    let key: String = Sha256::digest(format!("{workflow_id}\0{run_id}").as_bytes()).iter().map(|b| format!("{b:02x}")).collect();
    directory(data_dir).join(key + suffix)
}

#[allow(clippy::disallowed_methods)] // the run's blocking thread
fn write(path: &Path, data: &Value) {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let temporary = path.with_file_name(format!("{}.{}.tmp", path.file_name().unwrap_or_default().to_string_lossy(), uuid4().replace('-', "")));
    // Never answered from what was read before this write, whatever the disk's clock says.
    RUN_FILES.lock().unwrap_or_else(|p| p.into_inner()).remove(path);
    if std::fs::write(&temporary, serde_json::to_vec(data).unwrap_or_default()).is_ok() && std::fs::rename(&temporary, path).is_ok() {
        return;
    }
    let _ = std::fs::remove_file(&temporary);
}

#[cfg(test)]
thread_local! {
    /// Files this thread opened to read: a test counts them.
    static READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[allow(clippy::disallowed_methods)]
fn read(path: &Path) -> Option<Value> {
    #[cfg(test)]
    READS.with(|reads| reads.set(reads.get() + 1));
    serde_json::from_slice::<Value>(&std::fs::read(path).ok()?).ok().filter(Value::is_object)
}

/// A listed run file's content, read again only when its time or size changed.
#[allow(clippy::disallowed_methods)] // the caller's blocking thread
fn read_listed(entry: &std::fs::DirEntry, file: &Path, kept: &mut HashMap<PathBuf, (Stamp, Value)>) -> Option<Value> {
    let stamp: Option<Stamp> = entry.metadata().ok().map(|meta| (meta.modified().ok(), meta.len()));
    if let (Some(stamp), Some((seen, data))) = (&stamp, kept.get(file)) {
        if seen == stamp {
            return Some(data.clone());
        }
    }
    kept.remove(file);
    let data = read(file)?;
    if let Some(stamp) = stamp.filter(|stamp| kept.values().map(|(seen, _)| seen.1).sum::<u64>() + stamp.1 <= KEPT_BYTES) {
        kept.insert(file.to_path_buf(), (stamp, data.clone()));
    }
    Some(data)
}

/// Bytes of the run files kept in memory (`ducky_memory_report`).
pub fn held() -> usize {
    RUN_FILES.lock().unwrap_or_else(|p| p.into_inner()).values().map(|(_, data)| crate::api::reports::heap::held(data)).sum()
}

/// `psutil.Process().create_time()` of a process; None when it isn't running.
#[cfg(windows)]
fn process_started(pid: u32) -> Option<f64> {
    use windows_sys::Win32::Foundation::{CloseHandle, FILETIME};
    use windows_sys::Win32::System::Threading::{GetExitCodeProcess, GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
    const STILL_ACTIVE: u32 = 259;
    // SAFETY: plain Win32 calls on a handle this function opens and closes.
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return None;
        }
        let zero = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
        let (mut created, mut exited, mut kernel, mut user) = (zero, zero, zero, zero);
        let mut code = 0u32;
        let times = GetProcessTimes(handle, &mut created, &mut exited, &mut kernel, &mut user);
        let alive = GetExitCodeProcess(handle, &mut code) != 0 && code == STILL_ACTIVE;
        CloseHandle(handle);
        if times == 0 || !alive {
            return None;
        }
        let ticks = ((created.dwHighDateTime as u64) << 32) | created.dwLowDateTime as u64;
        Some(ticks as f64 / 1e7 - 11_644_473_600.0)
    }
}

#[cfg(not(windows))]
fn process_started(pid: u32) -> Option<f64> {
    // ponytail: no start time off Windows; a live pid counts as the same process.
    // kill(pid, 0) asks without signalling (macOS has no /proc); EPERM is alive too.
    extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    let pid = i32::try_from(pid).ok().filter(|p| *p > 0)?;
    // SAFETY: signal 0 only asks whether the process is there.
    let found = unsafe { kill(pid, 0) } == 0 || std::io::Error::last_os_error().raw_os_error() == Some(1);
    found.then_some(0.0)
}

fn own_start() -> f64 {
    process_started(std::process::id()).unwrap_or(0.0)
}

/// `start`.
pub fn start(data_dir: &Path, workflow_id: &str, run_id: &str) {
    let _held = LOCK.lock().unwrap_or_else(|p| p.into_inner());
    write(
        &path(data_dir, workflow_id, run_id, ".json"),
        &json!({"id": workflow_id, "run": run_id, "pid": std::process::id(), "process_started": own_start(), "started": now(), "state": "started", "events": []}),
    );
}

/// `record`: a live event joins its run's file (one per step and kind; the start stays).
pub fn record(data_dir: &Path, event: &mut Value) {
    let kind = event.get("type").and_then(Value::as_str).unwrap_or_default().to_string();
    if !KINDS.contains(&kind.as_str()) {
        return;
    }
    let (wid, rid) = (event["id"].as_str().unwrap_or_default().to_string(), event["run"].as_str().unwrap_or_default().to_string());
    if wid.is_empty() || rid.is_empty() {
        return;
    }
    let file = path(data_dir, &wid, &rid, ".json");
    let _held = LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let Some(mut data) = read(&file) else { return };
    let sequence = data["sequence"].as_i64().unwrap_or(0) + 1;
    data["sequence"] = json!(sequence);
    event["workflow_sequence"] = json!(sequence);
    let key = |e: &Value| (e["type"].clone(), e.get("node").cloned().unwrap_or(Value::Null), e.get("source").cloned().unwrap_or(Value::Null));
    let mine = key(event);
    let mut events: Vec<Value> = data["events"].as_array().cloned().unwrap_or_default();
    events.retain(|e| key(e) != mine || (e["type"] == "workflow_run" && e["state"] == "started"));
    events.push(event.clone());
    data["events"] = Value::Array(events);
    if kind == "workflow_run" {
        data["state"] = event.get("state").cloned().unwrap_or(Value::Null);
        if data["state"] != "started" {
            data["ended"] = json!(now());
        }
    }
    write(&file, &data);
}

fn alive(data: &Value) -> bool {
    let (Some(pid), Some(started)) = (data["pid"].as_u64(), data["process_started"].as_f64()) else { return false };
    process_started(pid as u32).is_some_and(|found| (found - started).abs() < 0.01 || cfg!(not(windows)))
}

/// `runs`: every run of the last day (of one workflow); one whose process ended shows stopped.
#[allow(clippy::disallowed_methods)]
pub fn runs(data_dir: &Path, workflow_id: &str) -> Vec<Value> {
    let _held = LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let folder = directory(data_dir);
    let Ok(entries) = std::fs::read_dir(&folder) else { return Vec::new() };
    let mut kept = RUN_FILES.lock().unwrap_or_else(|p| p.into_inner());
    let mut listed = HashSet::new();
    let mut found = Vec::new();
    for entry in entries.flatten() {
        let file = entry.path();
        if file.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let Some(mut data) = read_listed(&entry, &file, &mut kept) else { continue };
        listed.insert(file.clone());
        let Some(started) = data["started"].as_f64() else { continue };
        if data["ended"].as_f64().unwrap_or(started) < now() - DAY_S {
            let _ = std::fs::remove_file(&file);
            let _ = std::fs::remove_file(file.with_extension("stop"));
            continue;
        }
        if !workflow_id.is_empty() && data["id"] != workflow_id {
            continue;
        }
        if data["state"] == "started" && !alive(&data) {
            data["state"] = json!("stopped");
            data["ended"] = json!(now());
            let stopped = json!({"type": "workflow_run", "id": data["id"], "run": data["run"], "state": "stopped", "error": PROCESS_ENDED});
            if let Some(events) = data["events"].as_array_mut() {
                events.push(stopped);
            }
        }
        found.push(data);
    }
    // A run file that is gone is forgotten too.
    kept.retain(|file, _| file.parent() != Some(folder.as_path()) || listed.contains(file));
    found.sort_by(|a, b| a["started"].as_f64().unwrap_or(0.0).total_cmp(&b["started"].as_f64().unwrap_or(0.0)));
    found
}

/// Runs whose process ended before they did (Ducky closed or restarted mid-run), each
/// given once: the file is then marked stopped and `told`. (workflow id, run id, the chat
/// that started it: its `workflow_run` start event's `conv`, '' for none).
#[allow(clippy::disallowed_methods)]
pub fn orphans(data_dir: &Path) -> Vec<(String, String, String)> {
    let _held = LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let Ok(entries) = std::fs::read_dir(directory(data_dir)) else { return Vec::new() };
    let mut found = Vec::new();
    for entry in entries.flatten() {
        let file = entry.path();
        if file.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let Some(mut data) = read(&file) else { continue };
        if data["state"] != "started" || data["told"] == true || alive(&data) {
            continue;
        }
        let caller = data["events"].as_array().into_iter().flatten().find(|e| e["type"] == "workflow_run" && e["state"] == "started").and_then(|e| e["conv"].as_str()).unwrap_or_default().to_string();
        let stopped = json!({"type": "workflow_run", "id": data["id"], "run": data["run"], "state": "stopped", "error": PROCESS_ENDED});
        if let Some(events) = data["events"].as_array_mut() {
            events.push(stopped);
        }
        data["state"] = json!("stopped");
        data["ended"] = json!(now());
        data["told"] = json!(true);
        write(&file, &data);
        found.push((data["id"].as_str().unwrap_or_default().to_string(), data["run"].as_str().unwrap_or_default().to_string(), caller));
    }
    found
}

/// `stop`: ask whichever process runs it to stop. True when one was going.
#[allow(clippy::disallowed_methods)]
pub fn stop(data_dir: &Path, workflow_id: &str, run_id: &str) -> bool {
    let mut stopped = false;
    for data in runs(data_dir, workflow_id) {
        let rid = data["run"].as_str().unwrap_or_default();
        if data["state"] == "started" && (run_id.is_empty() || rid == run_id) {
            let _ = std::fs::OpenOptions::new().create(true).append(true).open(path(data_dir, workflow_id, rid, ".stop"));
            stopped = true;
        }
    }
    stopped
}

/// `cancelled`: another process asked this run to stop.
#[allow(clippy::disallowed_methods)]
pub fn cancelled(data_dir: &Path, workflow_id: &str, run_id: &str) -> bool {
    path(data_dir, workflow_id, run_id, ".stop").exists()
}

/// `running`.
pub fn running(data_dir: &Path, workflow_id: &str) -> bool {
    runs(data_dir, workflow_id).iter().any(|d| d["state"] == "started")
}

/// `snapshot`: every live event of every run of the last day.
pub fn snapshot(data_dir: &Path) -> Vec<Value> {
    runs(data_dir, "").into_iter().flat_map(|d| d["events"].as_array().cloned().unwrap_or_default()).collect()
}

// --------------------------------------------------------------------------- chat cards

fn dismissals(data_dir: &Path) -> PathBuf {
    data_dir.join("workflow-card-dismissals")
}

/// `chat_cards.dismiss`: hide a run's card in a chat (every process sees it).
pub fn dismiss(data_dir: &Path, chat_id: &str, run_id: &str) -> Result<(), String> {
    if chat_id.is_empty() || run_id.is_empty() || chat_id.len() > 256 || run_id.len() > 256 {
        return Err("A chat ID and run ID are required".into());
    }
    let key: String = Sha256::digest(crate::store::pyjson::dumps_ascii(&json!([chat_id, run_id])).as_bytes()).iter().map(|b| format!("{b:02x}")).collect();
    write(&dismissals(data_dir).join(key + ".json"), &json!({"chat_id": chat_id, "run_id": run_id}));
    *DISMISSED.lock().unwrap_or_else(|p| p.into_inner()) = None;
    Ok(())
}

/// `chat_cards.dismissed`: every hidden card. The folder is read again only when it
/// changed (hiding a card in any process adds a file, which moves the folder's time);
/// a marker older than [`DISMISSAL_KEPT`] is removed on the way.
#[allow(clippy::disallowed_methods)]
pub fn dismissed(data_dir: &Path) -> Vec<Value> {
    let folder = dismissals(data_dir);
    // Read before the files: a card hidden meanwhile moves the time past this one.
    let stamp = std::fs::metadata(&folder).and_then(|meta| meta.modified()).ok();
    let mut kept = DISMISSED.lock().unwrap_or_else(|p| p.into_inner());
    if let (Some(stamp), Some((seen, at, rows))) = (stamp, kept.as_ref()) {
        if *seen == folder && *at == stamp {
            return rows.clone();
        }
    }
    let Ok(entries) = std::fs::read_dir(&folder) else { return Vec::new() };
    let mut rows = Vec::new();
    for entry in entries.flatten().filter(|e| e.path().extension().and_then(|x| x.to_str()) == Some("json")) {
        let old = entry.metadata().and_then(|meta| meta.modified()).ok().and_then(|at| at.elapsed().ok()).is_some_and(|age| age > DISMISSAL_KEPT);
        if old {
            let _ = std::fs::remove_file(entry.path());
            continue;
        }
        if let Some(item) = read(&entry.path()).filter(|item| item["chat_id"].is_string() && item["run_id"].is_string()) {
            rows.push(json!({"chat_id": item["chat_id"], "run_id": item["run_id"]}));
        }
    }
    *kept = stamp.map(|at| (folder, at, rows.clone()));
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stop_file_reaches_the_run() {
        let dir = std::env::temp_dir().join(format!("wf-live-{}", uuid4()));
        start(&dir, "wf", "r1");
        let mut event = json!({"type": "workflow_step", "id": "wf", "run": "r1", "node": "n", "state": "running"});
        record(&dir, &mut event);
        assert_eq!(event["workflow_sequence"], 1);
        assert!(running(&dir, "wf"));
        assert!(!cancelled(&dir, "wf", "r1"));
        assert!(stop(&dir, "wf", ""));
        assert!(cancelled(&dir, "wf", "r1"));
        assert_eq!(snapshot(&dir).len(), 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    #[allow(clippy::disallowed_methods)]
    fn a_run_file_and_the_hidden_cards_are_read_again_only_when_they_change() {
        let dir = std::env::temp_dir().join(format!("wf-kept-{}", uuid4()));
        let reads = || READS.with(std::cell::Cell::get);
        start(&dir, "wf", "r1");
        start(&dir, "wf", "r2");
        assert_eq!(runs(&dir, "").len(), 2);
        let before = reads();
        assert_eq!(runs(&dir, "").len(), 2);
        assert_eq!(reads(), before, "nothing changed: no run file is opened");
        // This process's own write, then another process's: that one file is read again.
        record(&dir, &mut json!({"type": "workflow_run", "id": "wf", "run": "r1", "state": "done"}));
        let before = reads();
        assert!(runs(&dir, "").iter().any(|run| run["run"] == "r1" && run["state"] == "done"));
        assert_eq!(reads(), before + 1);
        let other = path(&dir, "wf", "r2", ".json");
        std::fs::write(&other, std::fs::read_to_string(&other).unwrap().replace("\"events\":[]", "\"events\":[],\"note\":\"x\"")).unwrap();
        assert!(runs(&dir, "").iter().any(|run| run["run"] == "r2" && run["note"] == "x"));
        assert_eq!(reads(), before + 2);

        dismiss(&dir, "chat-1", "r1").unwrap();
        assert_eq!(dismissed(&dir), [json!({"chat_id": "chat-1", "run_id": "r1"})]);
        let before = reads();
        assert_eq!(dismissed(&dir).len(), 1);
        assert_eq!(reads(), before, "the folder did not change: no marker is opened");
        // A week-old marker goes when the folder is read again; the others stay.
        let old = dismissals(&dir).join("old.json");
        std::fs::write(&old, r#"{"chat_id": "gone", "run_id": "r0"}"#).unwrap();
        std::fs::File::options().write(true).open(&old).unwrap().set_modified(SystemTime::now() - DISMISSAL_KEPT - Duration::from_secs(60)).unwrap();
        dismiss(&dir, "chat-2", "r2").unwrap();
        let mut chats: Vec<String> = dismissed(&dir).iter().map(|row| row["chat_id"].as_str().unwrap().to_string()).collect();
        chats.sort();
        assert_eq!(chats, ["chat-1", "chat-2"]);
        assert!(!old.exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn big_run_files_are_listed_whole_and_not_all_kept() {
        let dir = std::env::temp_dir().join(format!("wf-big-{}", uuid4()));
        let output = "x".repeat(3 * 1024 * 1024);
        for n in 0..5 {
            let run = format!("r{n}");
            start(&dir, "wf", &run);
            record(&dir, &mut json!({"type": "workflow_output", "id": "wf", "run": run, "node": "n", "output": output}));
        }
        for _ in 0..2 {
            let seen = runs(&dir, "wf");
            assert_eq!(seen.len(), 5);
            assert!(seen.iter().all(|run| run["events"][0]["output"].as_str().is_some_and(|text| text.len() == output.len())));
        }
        let kept: u64 = RUN_FILES.lock().unwrap_or_else(|p| p.into_inner()).iter().filter(|(file, _)| file.starts_with(&dir)).map(|(_, (stamp, _))| stamp.1).sum();
        assert!(kept <= KEPT_BYTES, "{kept}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_run_whose_process_ended_is_told_to_its_chat_once() {
        let dir = std::env::temp_dir().join(format!("wf-orphan-{}", uuid4()));
        start(&dir, "wf", "dead");
        start(&dir, "wf", "live");
        for rid in ["dead", "live"] {
            record(&dir, &mut json!({"type": "workflow_run", "id": "wf", "run": rid, "state": "started", "conv": "chat-1"}));
        }
        // The dead run's process is gone: a pid no process has.
        let file = path(&dir, "wf", "dead", ".json");
        let mut data = read(&file).unwrap();
        data["pid"] = json!(u32::MAX - 1);
        write(&file, &data);
        assert_eq!(orphans(&dir), [("wf".to_string(), "dead".to_string(), "chat-1".to_string())]);
        assert!(orphans(&dir).is_empty(), "told once");
        let states: Vec<Value> = runs(&dir, "wf").iter().map(|d| d["state"].clone()).collect();
        assert!(states.contains(&json!("stopped")) && states.contains(&json!("started")));
        let _ = std::fs::remove_dir_all(dir);
    }
}
