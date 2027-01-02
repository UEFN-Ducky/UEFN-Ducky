//! Ducky looking at itself (`frontend/self_health.py`): what uses this PC's CPU and memory,
//! which of it is Ducky, why the app may feel slow, and the safe fixes.
//!
//! One report reads the whole process table twice, a second apart (CPU), and asks only
//! Ducky's own few processes for their command lines. Every probe that touches the disk
//! or other processes runs on a blocking thread under its own limit: one that hangs (a
//! dead network drive) leaves its part empty and the report still answers.
//!
//! What the Python backend measured of itself is measured of this one:
//! - `core_wait_ms`: how late the async runtime wakes a task that sleeps 10 ms;
//! - `inflight`: the requests this backend is answering now ([`guard::in_flight`]).
//!
//! ponytail: `hot_threads` stays empty (no per-thread CPU here: a busy backend shows in
//! `core_wait_ms`); add thread times when a hot thread needs a name.
//! The terminals are this backend's own ([`crate::terminals`]); the perf report is the
//! one the app window last saved (`cache_docs/perf_report_latest`).
//! Sandbox programs are [`crate::sandbox`]'s and running agents this backend's turns
//! ([`crate::agent::turn::state::RUNS`]), each in the state `agent_state.classify` names.
//! The graphics card is [`crate::app_services::low_memory::gpu_read`]'s, the one reading of it.
//! ponytail: `agent_hosts` stays empty (turns run in this process, no host processes);
//! agents in the window and the window's last hour (the Python window kept them) and when
//! a plugin was last called (the Python plugin pool) are empty until those are answered here.

#[path = "health_admission.rs"]
pub mod admission;
mod findings;
mod memory;

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};

use super::Api;
use crate::guard;
use crate::proc::{self, Proc, Table};
use crate::store::pyjson::{float, int, pystr, truthy};
use findings::{plural, round_to, HealState, BLOBS_MAX_MB, DB_MAX_MB, IDLE_PROCESS_MB, PARTS, PLUGIN_IDLE_MIN};

type Fields = Map<String, Value>;
/// A process's command line and program file.
type Asked = (Vec<String>, String);

const MB: f64 = 1024.0 * 1024.0;
const GB: f64 = 1024.0 * MB;
const DUCKY_NAME: &str = "uefn-ducky";
/// This backend and the launcher that starts it.
const OWN_NAMES: [&str; 2] = ["ducky-launcher", "ducky-backend"];
const UEFN_NAMES: [&str; 2] = ["unrealeditorfortnite", "unrealeditor"];
const SHELLS: [&str; 7] = ["bash.exe", "sh.exe", "powershell.exe", "pwsh.exe", "cmd.exe", "wsl.exe", "openconsole.exe"];
const AGENT_CLIS: [&str; 4] = ["claude", "codex", "cursor-agent", "gemini"];
pub const ACTIONS: [&str; 10] = [
    "stop_sandbox", "close_idle_terminals", "stop_orphan_bridges", "trim_caches", "prune_sandboxes", "collect_garbage", "free_ducky_memory", "free_uefn_memory",
    "restart_plugin_host", "compact_history",
];
/// `compact_history` keeps what the daily file-history pass keeps (`router::file_history_housekeeping`).
const HISTORY_KEEP_DAYS: i64 = 30;
const HISTORY_KEEP_RUNS: usize = 300;
/// Auto-heal looks first this long after start, then this often; it keeps this many records.
const HEAL_FIRST: Duration = Duration::from_secs(600);
const HEAL_EVERY: Duration = Duration::from_secs(600);
const HEAL_KEEP: usize = 20;
const FREE_UEFN_NOTE: &str = "Moved UEFN's idle memory out of RAM (Windows EmptyWorkingSet): the PC gets that RAM back, UEFN pages back in what it touches. UEFN's private bytes stay the same; only reopening UEFN lowers them. The undo history is left as it is.";
/// `agent_state`: a Ducky tool running longer than this is named; output this fresh is working.
const TOOL_SLOW_S: f64 = 30.0;
const OUTPUT_FRESH_S: f64 = 60.0;
const AGENT_ORDER: [&str; 5] = ["needs_answer", "needs_approval", "running_command", "silent", "working"];
/// `close_idle_terminals` closes every agent terminal that is done: "now" is pushed past the
/// quiet time of an empty one, never past what a running command gets (a day until Dec 25 2026:
/// it ended every background command whose chat had finished its turn).
const ALL_QUIET_S: f64 = crate::terminals::manager::AGENT_EMPTY_CLOSE_S;
/// A perf report longer than this is cut to an excerpt (`_perf`).
const PERF_MAX: usize = 6000;
/// % of a core over the sample: a worker this busy is in a call.
const WORKER_BUSY_CPU: f64 = 0.5;
/// The process look: a one second CPU sample and a few command lines.
const LOOK_LIMIT: Duration = Duration::from_secs(8);
/// Folder sizes and the small files read for a report.
const FILES_LIMIT: Duration = Duration::from_secs(3);
/// The VM's part (`sandbox_vm`): its state and a `podman ps` in the machine, whose own limit
/// is 60 s. `ducky_health` is a 30 s read: on the Intel Mac's 1-CPU VM a slow `ps` stopped the
/// whole call ("did not answer within 30 s"). A VM that doesn't answer in time reads null.
const VM_LIMIT: Duration = Duration::from_secs(10);
/// Folder sizes are walked at most this often: tens of thousands of chat files take
/// seconds on a busy disk.
const STORAGE_TTL: Duration = Duration::from_secs(600);
const STORAGE_FOLDERS: [&str; 6] = ["chats", "sandboxes", "cache", "perf", "logs", "tools"];
const FOLDER_CAP_FILES: usize = 60_000;
/// The meter runs this long after the last report asked for it.
const CORE_WAIT_KEEP: Duration = Duration::from_secs(180);
const CORE_WAIT_SAMPLES: usize = 6000;

fn mb(bytes: f64) -> f64 {
    round_to(bytes / MB, 1)
}

use crate::clock::now;

fn ducky_named(proc: &Proc) -> bool {
    proc.name.to_lowercase().starts_with(DUCKY_NAME)
}

fn own_named(name: &str) -> bool {
    OWN_NAMES.iter().any(|own| name.starts_with(own))
}

/// A blocking probe on its own thread under its own limit: one that hangs answers
/// nothing (`T::default()`) and holds the report no longer.
async fn probe<T: Default + Send + 'static>(limit: Duration, work: impl FnOnce() -> T + Send + 'static) -> T {
    tokio::time::timeout(limit, tokio::task::spawn_blocking(work)).await.ok().and_then(Result::ok).unwrap_or_default()
}

// ----------------------------------------------------------------------- the core-wait meter

/// How long work waits for the runtime: lateness of a 10 ms sleep beyond the idle
/// baseline (the median of the first 200 wakes), last ~60 s.
struct Meter {
    until: Option<Instant>,
    running: bool,
    baseline: Option<f64>,
    samples: VecDeque<f64>,
}

static METER: Mutex<Meter> = Mutex::new(Meter { until: None, running: false, baseline: None, samples: VecDeque::new() });

/// Start the meter, or keep it running: each report moves its end out. Left running
/// for good it would wake 100 times a second in an idle app.
fn start_core_wait() {
    let Ok(mut meter) = METER.lock() else { return };
    meter.until = Some(Instant::now() + CORE_WAIT_KEEP);
    if !meter.running {
        meter.running = true;
        tokio::spawn(core_wait_loop());
    }
}

async fn core_wait_loop() {
    let mut first: Vec<f64> = Vec::new();
    loop {
        let started = Instant::now();
        tokio::time::sleep(Duration::from_millis(10)).await;
        let late = (started.elapsed().as_secs_f64() - 0.010) * 1000.0;
        let Ok(mut meter) = METER.lock() else { return };
        if meter.until.is_none_or(|until| Instant::now() >= until) {
            meter.running = false;
            return;
        }
        match meter.baseline {
            Some(baseline) => {
                if meter.samples.len() == CORE_WAIT_SAMPLES {
                    meter.samples.pop_front();
                }
                meter.samples.push_back((late - baseline).max(0.0));
            }
            None => {
                first.push(late);
                if first.len() >= 200 {
                    first.sort_by(f64::total_cmp);
                    meter.baseline = Some((first[99] + first[100]) / 2.0);
                }
            }
        }
    }
}

/// p50 / p95 / max lateness in ms over `samples`.
fn core_wait_stats(samples: &[f64]) -> Value {
    let mut vals = samples.to_vec();
    vals.sort_by(f64::total_cmp);
    let Some(max) = vals.last() else { return json!({"p50": null, "p95": null, "max": null, "samples": 0}) };
    let pct = |q: f64| round_to(vals[((q * vals.len() as f64).ceil() as usize).saturating_sub(1)], 1);
    json!({"p50": pct(0.50), "p95": pct(0.95), "max": round_to(*max, 1), "samples": vals.len()})
}

/// The busiest requests in flight, most calls first, then oldest (`inflight.top`), and
/// how many there are in all.
fn inflight() -> (Vec<Value>, usize) {
    let live = guard::in_flight();
    let mut rows: Vec<(String, i64, f64)> = Vec::new();
    for (path, age) in &live {
        let method = path.rsplit('/').next().unwrap_or(path);
        let age = round_to(age.as_secs_f64(), 1);
        match rows.iter_mut().find(|row| row.0 == method) {
            Some(row) => *row = (row.0.clone(), row.1 + 1, row.2.max(age)),
            None => rows.push((method.to_string(), 1, age)),
        }
    }
    rows.sort_by(|a, b| b.1.cmp(&a.1).then(b.2.total_cmp(&a.2)));
    let top = rows.into_iter().take(5).map(|(method, count, oldest)| json!({"source": "rust", "method": method, "count": count, "oldest_s": oldest}));
    (top.collect(), live.len())
}

// ----------------------------------------------------------------------- whose process is it

/// What a Ducky process is, from its command line.
pub(super) fn role(cmdline: &[String]) -> &'static str {
    let args = cmdline.iter().skip(1).map(String::as_str).collect::<Vec<_>>().join(" ").to_lowercase();
    let spaced = format!(" {args}");
    if args.contains("--shared-daemon") {
        "shared tool server"
    } else if args.contains("--adapter") {
        "IDE adapter"
    } else if spaced.contains(" agent-host") {
        "agent host"
    } else if spaced.contains(" bridge") {
        "tool server (bridge)"
    } else if args.contains("--multiprocessing-fork") {
        // A process another Ducky process started for work of its own.
        "worker"
    } else {
        "app"
    }
}

fn word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// The first `…<before><name><after>…` in `text`, whatever the case of `before` and
/// `after`: `name` is the longest run of `keep` characters, and is never empty. With
/// `slashes`, more `/` may follow `before`.
fn between(text: &[char], before: &str, slashes: bool, keep: impl Fn(char) -> bool, after: &str) -> Option<String> {
    let at = |from: usize, lit: &str| lit.chars().enumerate().all(|(i, c)| text.get(from + i).is_some_and(|have| have.eq_ignore_ascii_case(&c)));
    (0..text.len()).find_map(|start| {
        if !at(start, before) {
            return None;
        }
        let mut from = start + before.chars().count();
        if slashes {
            from += text[from..].iter().take_while(|c| **c == '/').count();
        }
        let length = text[from..].iter().take_while(|c| keep(**c)).count();
        (length > 0 && at(from + length, after)).then(|| text[from..from + length].iter().collect())
    })
}

/// The plugin whose folder a command line runs in ('forge' from `…\uefn_plugins\forge\…`
/// or `…\forge-engine\…`), or '' when it runs in no plugin folder.
fn plugin_home(cmd: &[String]) -> String {
    let text: Vec<char> = cmd.join(" ").replace('\\', "/").chars().collect();
    let hit = between(&text, "/uefn_plugins/", true, |c| c != '/' && c != '"' && !c.is_whitespace(), "/")
        .or_else(|| between(&text, "uefn-plugin-", false, |c| word(c) || c == '-', ""))
        .or_else(|| between(&text, "/", false, word, "-engine/"))
        .unwrap_or_default();
    let prefix = "uefn-plugin-";
    if hit.get(..prefix.len()).is_some_and(|head| head.eq_ignore_ascii_case(prefix)) { hit[prefix.len()..].to_string() } else { hit }
}

/// The plugin a worker belongs to, from its command line.
fn plugin_of(cmd: &[String]) -> String {
    let home = plugin_home(cmd);
    if !home.is_empty() {
        return home;
    }
    let text: Vec<char> = cmd.join(" ").replace('\\', "/").chars().collect();
    if let Some(hit) = between(&text, "/plugins/", false, |c| c != '/' && !c.is_whitespace(), "/") {
        return hit;
    }
    let script = cmd.iter().rev().find(|arg| arg.to_lowercase().ends_with(".py"));
    let folder = script.and_then(|script| Some(Path::new(script).parent()?.file_name()?.to_string_lossy().into_owned()));
    script.map_or("plugin".into(), |_| folder.unwrap_or_default())
}

/// What a footprint is told besides the process table.
#[derive(Default)]
struct Told {
    /// pid -> (role, program file), already read.
    known: HashMap<i64, (String, String)>,
    host_pids: HashSet<i64>,
    idle: bool,
    now: f64,
    /// Plugin id -> seconds since 1970 of its last tool call.
    last_used: HashMap<String, f64>,
    /// pid -> plugin, for the process a plugin runs its own work in.
    own_workers: HashMap<i64, String>,
}

/// Everything Ducky holds (`ducky_footprint`): `me`'s own process tree (never UEFN or another
/// program it opened for the person) plus Ducky's other processes (shared tool servers), in
/// parts (MB of private memory). Command lines are asked only for Python children (plugin
/// workers).
fn footprint(procs: &Table, me: i64, told: &Told, cmdline: &dyn Fn(i64) -> Asked) -> Value {
    let tree = proc::own_tree(procs, me);
    let mine: HashSet<i64> = tree.iter().copied().collect();
    let others = procs.values().filter(|proc| ducky_named(proc) && !mine.contains(&proc.pid)).map(|proc| proc.pid);
    let pids: Vec<i64> = tree.iter().copied().chain(others).collect();
    let mut parts: Vec<(&str, f64)> = PARTS.iter().map(|(key, _)| (*key, 0.0)).collect();
    let (mut servers, mut workers, mut big, mut conhosts) = (Vec::new(), Vec::new(), Vec::new(), 0);
    for pid in pids {
        let proc = &procs[&pid];
        let (name, size) = (proc.name.to_lowercase(), mb(proc.private as f64));
        let (role, exe) = told.known.get(&pid).map(|(role, exe)| (role.as_str(), exe.as_str())).unwrap_or_default();
        let python = name.starts_with("python");
        let part = if pid == me || own_named(&name) {
            "app"
        } else if told.host_pids.contains(&pid) || role == "agent host" {
            "agent_hosts"
        } else if told.own_workers.contains_key(&pid) && ducky_named(proc) && ["", "worker"].contains(&role) {
            // The plugin's own process: it closes itself when idle, so it is never a
            // leftover to stop (idle_min stays null).
            workers.push(json!({"pid": pid, "plugin": told.own_workers[&pid], "mb": size, "idle_min": null}));
            "plugin_workers"
        } else if ducky_named(proc) {
            if role == "shared tool server" {
                let version = Path::new(exe).parent().and_then(Path::file_name).map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
                servers.push(json!({"pid": pid, "exe": exe, "version": version, "mb": size}));
            }
            "tool_servers"
        } else if name.contains("webview2") {
            "webview2"
        } else if name == "conhost.exe" {
            conhosts += 1;
            "conhosts"
        } else if let Some(cmd) = python.then(|| cmdline(pid).0).filter(|cmd| cmd.iter().any(|arg| arg.to_lowercase().contains("worker")) || !plugin_home(cmd).is_empty()) {
            let plugin = plugin_of(&cmd);
            let joined = cmd.join(" ").to_lowercase();
            let used = told.last_used.iter().filter(|(key, _)| joined.contains(&key.to_lowercase()) || key.to_lowercase().contains(&plugin.to_lowercase())).map(|(_, at)| *at).fold(0.0, f64::max);
            let idle_min = (used != 0.0).then(|| round_to((told.now - used) / 60.0, 0) as i64);
            workers.push(json!({"pid": pid, "plugin": plugin, "mb": size, "idle_min": idle_min}));
            "plugin_workers"
        } else if SHELLS.contains(&name.as_str()) {
            "terminals"
        } else {
            "agents"
        };
        if let Some(slot) = parts.iter_mut().find(|slot| slot.0 == part) {
            slot.1 = round_to(slot.1 + size, 1);
        }
        if told.idle && size > IDLE_PROCESS_MB {
            big.push(json!({"pid": pid, "name": proc.name, "part": part, "private_mb": size}));
        }
    }
    big.sort_by(|a, b| b["private_mb"].as_f64().unwrap_or(0.0).total_cmp(&a["private_mb"].as_f64().unwrap_or(0.0)));
    let total = round_to(parts.iter().map(|part| part.1).sum(), 1);
    let parts: Fields = parts.into_iter().map(|(key, size)| (key.to_string(), size.into())).collect();
    json!({"total_mb": total, "parts": parts, "idle": told.idle, "conhosts": conhosts, "shared_tool_servers": servers, "plugin_workers": workers, "big_idle_processes": big})
}

/// Ducky tool servers whose IDE or agent is gone (never the app or a shared tool server,
/// never a process outside Ducky): `[{pid, role, mb}]`, and each one's name.
fn orphan_bridges(procs: &Table, me: i64, cmdline: &dyn Fn(i64) -> Asked) -> Vec<(Value, String)> {
    let mut out = Vec::new();
    for proc in procs.values().filter(|proc| proc.pid != me && ducky_named(proc) && proc::orphan(procs, proc.pid)) {
        let role = role(&cmdline(proc.pid).0);
        if !["app", "shared tool server"].contains(&role) {
            out.push((json!({"pid": proc.pid, "role": role, "mb": mb(proc.private as f64)}), proc.name.clone()));
        }
    }
    out
}

/// Plugin worker processes Ducky may stop (`idle_plugin_workers`): descendants of a Ducky
/// process whose command line runs in a plugin folder, never an agent CLI, terminal,
/// console host or WebView2. Idle means its plugin had no tool call in PLUGIN_IDLE_MIN
/// (or, with no call on record, the worker is that old) and its whole tree used no CPU
/// over the sample. `[{pid, plugin, tree, mb}]`, one row per top-most worker.
fn idle_plugin_workers(procs: &Table, cpu: &HashMap<i64, f64>, me: i64, now: f64, last_used: &HashMap<String, f64>, cmdline: &dyn Fn(i64) -> Asked) -> Vec<Value> {
    let mut under: Vec<i64> = procs.values().filter(|proc| proc.pid == me || ducky_named(proc)).flat_map(|root| proc::tree(procs, root.pid).into_iter().skip(1)).collect();
    under.sort_unstable();
    under.dedup();
    let mut workers: Vec<(i64, String)> = Vec::new();
    for pid in under {
        let proc = &procs[&pid];
        let name = proc.name.to_lowercase();
        let cli = name.strip_suffix(".exe").unwrap_or(&name);
        if ducky_named(proc) || SHELLS.contains(&name.as_str()) || name == "conhost.exe" || name.contains("webview2") || AGENT_CLIS.iter().any(|agent| cli.starts_with(agent)) {
            continue;
        }
        let plugin = plugin_home(&cmdline(pid).0);
        if !plugin.is_empty() {
            workers.push((pid, plugin));
        }
    }
    let mut out = Vec::new();
    for (pid, plugin) in &workers {
        // A worker under a worker is stopped with it.
        if workers.iter().any(|(parent, _)| *parent == procs[pid].ppid) {
            continue;
        }
        let tree = proc::tree(procs, *pid);
        if tree.iter().any(|pid| cpu.get(pid).copied().unwrap_or(0.0) > WORKER_BUSY_CPU) {
            continue;
        }
        let wanted = plugin.to_lowercase();
        let called = last_used.iter().filter(|(key, _)| key.to_lowercase().contains(&wanted)).map(|(_, at)| *at).fold(0.0, f64::max);
        // A worker younger than its last call counts from its start.
        let started = procs[pid].started;
        let quiet_since = called.max(if started != 0.0 { started } else { now });
        if now - quiet_since < (PLUGIN_IDLE_MIN * 60) as f64 {
            continue;
        }
        let size = round_to(tree.iter().map(|pid| mb(procs[pid].private as f64)).sum(), 1);
        out.push(json!({"pid": pid, "plugin": plugin, "tree": tree, "mb": size}));
    }
    out
}

// ----------------------------------------------------------------------- files

/// A folder's size in bytes (`sandbox.paths.dir_size`): links are counted once, never
/// followed, and the walk stops after `cap` files.
/// ponytail: past the cap, which files were counted depends on the walk's order.
#[allow(clippy::disallowed_methods)] // only ever run by spawn_blocking
fn dir_size(root: &Path, cap: usize) -> u64 {
    let (mut total, mut seen, mut folders) = (0u64, 0usize, vec![root.to_path_buf()]);
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(&folder).into_iter().flatten().flatten() {
            let Ok(kind) = entry.file_type() else { continue };
            if kind.is_dir() {
                folders.push(entry.path());
            } else if !(kind.is_symlink() && entry.path().is_dir()) {
                seen += 1;
                if seen > cap {
                    return total;
                }
                total += entry.metadata().map(|meta| meta.len()).unwrap_or(0);
            }
        }
    }
    total
}

fn folder_sizes(base: &Path) -> Fields {
    let size = |name: &str| mb(dir_size(&base.join(name), FOLDER_CAP_FILES) as f64);
    STORAGE_FOLDERS.iter().map(|name| (format!("{name}_mb"), size(name).into())).collect()
}

/// The storage walk: the app's folders, and the sandbox VM (`vm`) with its removal offer when a
/// machine was made. It can hold many GB outside those folders; removing it stays the
/// person's click.
fn walk_storage(base: &Path, vm: impl FnOnce() -> Option<Value>) -> Fields {
    let mut sizes = folder_sizes(base);
    if let Some(row) = vm() {
        sizes.insert("sandbox_vm".into(), row);
    }
    sizes
}

/// This PC's sandbox VM row, from the facts its removal decides from: they only read, and a
/// stopped machine is never started to look.
fn sandbox_vm_row() -> Option<Value> {
    use crate::sandbox::vm::uninstall;
    let (place, blockers) = crate::cli::vm_removal(&crate::cli::read_vm_facts());
    uninstall::self_care_row(&place, &blockers, uninstall::size_of)
}

/// When the folders were last walked, and their sizes.
static STORAGE: Mutex<Option<(Instant, Fields)>> = Mutex::new(None);
/// Checks that arrive together share one walk.
static WALK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Folder sizes: walked at most every ten minutes, and waited for [`FILES_LIMIT`] at
/// most. A walk that takes longer goes on by itself and shows in the next report.
async fn folders(base: PathBuf) -> Fields {
    let walk = tokio::spawn(async move {
        let _one = WALK.lock().await;
        let fresh = STORAGE.lock().is_ok_and(|seen| seen.as_ref().is_some_and(|(at, _)| at.elapsed() < STORAGE_TTL));
        if !fresh {
            if let Ok(sizes) = tokio::task::spawn_blocking(move || walk_storage(&base, sandbox_vm_row)).await {
                if let Ok(mut seen) = STORAGE.lock() {
                    *seen = Some((Instant::now(), sizes));
                }
            }
        }
    });
    let _ = tokio::time::timeout(FILES_LIMIT, walk).await;
    STORAGE.lock().ok().and_then(|seen| seen.as_ref().map(|(_, sizes)| sizes.clone())).unwrap_or_default()
}

/// Agent starts that loaded a tool server of their own because they could not join
/// Ducky's (`tool_fallbacks`): `shared_mcp_fallbacks.json` counts them and keeps the
/// latest with their reason.
fn tool_fallbacks(data: &Value, now: f64) -> Value {
    if !data.is_object() {
        return json!({"count": 0, "last_hour": 0, "reason": ""});
    }
    let at = |row: &Value| float(&row["at"]).unwrap_or(0.0);
    let mut rows: Vec<Value> = data["recent"].as_array().into_iter().flatten().filter(|row| row.is_object()).cloned().collect();
    if rows.is_empty() {
        // Written before the latest ones were kept.
        rows.push(json!({"at": data["last_at"], "reason": data["reason"]}));
    }
    let hour: Vec<&Value> = rows.iter().filter(|row| now - at(row) < 3600.0).collect();
    let count = match &data["count"] {
        count if !truthy(count) => 0,
        Value::String(text) => text.trim().parse().unwrap_or(rows.len() as i64),
        count @ (Value::Number(_) | Value::Bool(_)) => int(count),
        _ => rows.len() as i64,
    };
    let last = hour.last().copied().or(rows.last()).map(|row| &row["reason"]).filter(|reason| truthy(reason)).map(pystr).unwrap_or_default();
    json!({"count": count, "last_hour": hour.len(), "reason": last})
}

/// What a report reads from small files: the database's sizes, the fallbacks file, how
/// many chats have a sandbox.
#[allow(clippy::disallowed_methods)] // only ever run by spawn_blocking
fn small_files(base: &Path) -> (Fields, Value, usize) {
    let mut sizes = Fields::new();
    for (file, key) in [("ducky.db", "ducky_db_mb"), ("ducky.db-wal", "ducky_db_wal_mb")] {
        if let Ok(meta) = std::fs::metadata(base.join(file)) {
            sizes.insert(key.into(), mb(meta.len() as f64).into());
        }
    }
    let db_mb = sizes.get("ducky_db_mb").and_then(Value::as_f64).unwrap_or(0.0);
    if db_mb > 0.0 {
        sizes.extend(db_stats(&base.join("ducky.db"), db_mb));
    }
    let falls = std::fs::read_to_string(base.join("shared_mcp_fallbacks.json")).ok().and_then(|text| serde_json::from_str::<Value>(&text).ok()).unwrap_or_default();
    // A sandbox is a chat's folder with its marker, or its own layout (`is_chat_sandbox`).
    let sandbox = |folder: &Path| folder.join(".last_used").is_file() || ["work", "home", "logs"].iter().all(|sub| folder.join(sub).is_dir());
    let named = |name: &str| (1..=80).contains(&name.len()) && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b));
    // This Ducky's own sandboxes stand where the person put them.
    let root = if base == crate::app_data_dir() { crate::sandbox::paths::root() } else { base.join("sandboxes") };
    let sandboxes = std::fs::read_dir(root).into_iter().flatten().flatten();
    let count = sandboxes.filter(|entry| entry.file_name().to_str().is_some_and(named) && entry.path().is_dir() && sandbox(&entry.path())).count();
    (sizes, tool_fallbacks(&falls, now()), count)
}

/// ducky.db's share of free pages and, when the file's size alone doesn't decide it, how
/// much file history (`blobs`) it holds. Read-only; nothing when it can't be opened.
/// ponytail: SUM(size) scans the blobs table, so only a file between the two limits pays it.
fn db_stats(path: &Path, db_mb: f64) -> Fields {
    use rusqlite::OpenFlags;
    let mut out = Fields::new();
    let Ok(conn) = rusqlite::Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX) else { return out };
    let pragma = |name: &str| conn.query_row(&format!("PRAGMA {name}"), [], |row| row.get::<_, i64>(0)).ok();
    if let (Some(free), Some(pages)) = (pragma("freelist_count"), pragma("page_count")) {
        out.insert("ducky_db_free_share".into(), round_to(if pages > 0 { free as f64 / pages as f64 } else { 0.0 }, 3).into());
    }
    if db_mb > BLOBS_MAX_MB && db_mb <= DB_MAX_MB {
        if let Ok(bytes) = conn.query_row("SELECT coalesce(SUM(size), 0) FROM blobs", [], |row| row.get::<_, i64>(0)) {
            out.insert("blobs_mb".into(), mb(bytes as f64).into());
        }
    }
    out
}

/// pid -> established TCP connections, every process's.
#[cfg(windows)]
fn tcp_established() -> HashMap<i64, i64> {
    {
        use std::ffi::c_void;
        #[link(name = "iphlpapi")]
        unsafe extern "system" {
            fn GetExtendedTcpTable(table: *mut c_void, size: *mut u32, order: i32, family: u32, class: u32, reserved: u32) -> u32;
        }
        const OWNER_PID_ALL: u32 = 5; // TCP_TABLE_OWNER_PID_ALL
        let mut out = HashMap::new();
        // (family, row size, state offset, pid offset) of MIB_TCP(6)ROW_OWNER_PID.
        for (family, row, state_at, pid_at) in [(2u32, 24usize, 0usize, 20usize), (23, 56, 48, 52)] {
            let mut size = 0u32;
            // SAFETY: a null table asks for the size only.
            unsafe { GetExtendedTcpTable(std::ptr::null_mut(), &mut size, 0, family, OWNER_PID_ALL, 0) };
            let mut buf = vec![0u8; size as usize + 4096];
            let mut size = buf.len() as u32;
            // SAFETY: `buf` holds `size` bytes.
            if unsafe { GetExtendedTcpTable(buf.as_mut_ptr().cast(), &mut size, 0, family, OWNER_PID_ALL, 0) } == 0 {
                for (pid, n) in established_counts(&buf[..size as usize], row, state_at, pid_at) {
                    *out.entry(pid).or_insert(0) += n;
                }
            }
        }
        out
    }
}

/// ponytail: Windows only, where the leak was seen; elsewhere the host's threads still count.
#[cfg(not(windows))]
fn tcp_established() -> HashMap<i64, i64> {
    HashMap::new()
}

/// A `MIB_TCP(6)TABLE_OWNER_PID`'s ESTABLISHED rows, counted by owning pid.
#[cfg_attr(not(windows), allow(dead_code))]
fn established_counts(buf: &[u8], row: usize, state_at: usize, pid_at: usize) -> HashMap<i64, i64> {
    const ESTABLISHED: u32 = 5; // MIB_TCP_STATE_ESTAB
    let word = |at: usize| buf.get(at..at + 4).map_or(0, |b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]));
    let mut out = HashMap::new();
    let rows = (0..word(0) as usize).map(|i| 4 + i * row).take_while(|start| start + row <= buf.len());
    for start in rows.filter(|start| word(start + state_at) == ESTABLISHED) {
        *out.entry(i64::from(word(start + pid_at))).or_insert(0) += 1;
    }
    out
}

/// The plugin hosts this backend started (`--plugin-host` in their command line): their
/// pids, threads and established TCP connections.
fn plugin_host_part(procs: &Table, own: i64, cmdline: &dyn Fn(i64) -> Asked, established: &HashMap<i64, i64>) -> Value {
    let host = |pid: &i64| {
        let proc = &procs[pid];
        (ducky_named(proc) || proc.name.to_lowercase().starts_with("python")) && cmdline(*pid).0.iter().any(|arg| arg == "--plugin-host")
    };
    let hosts: Vec<i64> = proc::tree(procs, own).into_iter().skip(1).filter(host).collect();
    let threads: u32 = hosts.iter().map(|pid| threads_of(&procs[pid])).sum();
    let tcp: i64 = hosts.iter().map(|pid| established.get(pid).copied().unwrap_or(0)).sum();
    json!({"pids": hosts, "threads": threads, "tcp": tcp})
}

/// pid -> plugin, for the process a plugin runs its own work in: each one writes its
/// pid to `plugin_local/<plugin>/worker-*.json`.
#[allow(clippy::disallowed_methods)] // only ever run by spawn_blocking
fn own_plugin_workers(base: &Path) -> HashMap<i64, String> {
    let mut out = HashMap::new();
    for plugin in std::fs::read_dir(base.join("plugin_local")).into_iter().flatten().flatten() {
        for file in std::fs::read_dir(plugin.path()).into_iter().flatten().flatten() {
            let name = file.file_name().to_string_lossy().into_owned();
            if !(name.starts_with("worker-") && name.ends_with(".json")) {
                continue;
            }
            let note = std::fs::read_to_string(file.path()).ok().and_then(|text| serde_json::from_str::<Value>(&text).ok());
            if let Some(pid) = note.as_ref().and_then(|note| note.get("pid")).filter(|pid| pid.is_number() || pid.is_string()) {
                out.insert(int(pid), plugin.file_name().to_string_lossy().into_owned());
            }
        }
    }
    out
}

// ----------------------------------------------------------------------- the report

/// The Ducky process everything hangs under: this backend's topmost ancestor that is
/// Ducky's own (the launcher), or this process when something else started it.
fn root(procs: &Table, own: i64) -> i64 {
    let mut pid = own;
    for _ in 0..8 {
        let Some(proc) = procs.get(&pid) else { break };
        let parent = procs.get(&proc.ppid).filter(|parent| parent.pid != pid && parent.started <= proc.started);
        match parent.filter(|parent| ducky_named(parent) || own_named(&parent.name.to_lowercase())) {
            Some(parent) => pid = parent.pid,
            None => break,
        }
    }
    pid
}

/// The parts of a report that come from the process table: `app`, `helpers`,
/// `other_ducky_processes`, `uefn`, `pc` and `ducky_total`.
fn process_parts(procs: &Table, cpu: &HashMap<i64, f64>, memory: (u64, u64), own_workers: HashMap<i64, String>, idle: bool, cmdline: &dyn Fn(i64) -> Asked, established: &HashMap<i64, i64>) -> Fields {
    let own = i64::from(std::process::id());
    let backend = procs.get(&own).map_or(json!({}), |proc| json!({"pid": own, "cpu_percent": cpu.get(&own).copied().unwrap_or(0.0), "threads": threads_of(proc)}));
    let plugin_host = plugin_host_part(procs, own, cmdline, established);
    let me_pid = root(procs, own);
    let fallback = Proc { pid: me_pid, ..Proc::default() };
    let me = procs.get(&me_pid).unwrap_or(&fallback);
    let used = |pid: i64| cpu.get(&pid).copied().unwrap_or(0.0);
    let info = |proc: &Proc| json!({"pid": proc.pid, "name": proc.name, "memory_mb": mb(proc.rss as f64), "private_mb": mb(proc.private as f64), "cpu_percent": used(proc.pid)});
    let uptime = (me.started != 0.0).then(|| round_to((now() - me.started) / 60.0, 1));
    let app = json!({
        "pid": me_pid,
        "memory_mb": mb(me.rss as f64),
        "private_mb": mb(me.private as f64),
        "threads": threads_of(me),
        "handles": (me.handles != 0).then_some(me.handles),
        "cpu_percent": used(me_pid),
        "uptime_min": uptime,
    });
    // name -> (count, memory_mb, cpu_percent), in the order the names came.
    let mut helpers: Vec<(String, i64, f64, f64)> = Vec::new();
    for pid in proc::own_tree(procs, me_pid).into_iter().skip(1) {
        let proc = &procs[&pid];
        let (size, busy) = (mb(proc.rss as f64), used(pid));
        match helpers.iter_mut().find(|slot| slot.0 == proc.name) {
            Some(slot) => *slot = (slot.0.clone(), slot.1 + 1, round_to(slot.2 + size, 1), round_to(slot.3 + busy, 1)),
            None => helpers.push((proc.name.clone(), 1, round_to(size, 1), round_to(busy, 1))),
        }
    }
    helpers.sort_by(|a, b| b.2.total_cmp(&a.2));
    let helpers: Vec<Value> = helpers.into_iter().take(12).map(|(name, count, size, busy)| json!({"name": name, "count": count, "memory_mb": size, "cpu_percent": busy})).collect();

    let mut ducky: Vec<&Proc> = procs.values().filter(|proc| ducky_named(proc) && proc.pid != me_pid).collect();
    ducky.sort_by_key(|proc| std::cmp::Reverse(proc.rss));
    let mut told = Told { now: now(), own_workers, idle, ..Told::default() };
    let mut ducky_rows = Vec::new();
    for proc in ducky.into_iter().take(20) {
        let (cmd, exe) = cmdline(proc.pid);
        let role = role(&cmd);
        let orphan = !["app", "shared tool server", "agent host"].contains(&role) && proc::orphan(procs, proc.pid);
        let mut row = info(proc);
        row["role"] = role.into();
        row["exe"] = exe.clone().into();
        row["orphan"] = orphan.into();
        ducky_rows.push(row);
        told.known.insert(proc.pid, (role.to_string(), exe));
    }
    let total = footprint(procs, me_pid, &told, cmdline);

    let mut merged: Vec<(String, f64)> = Vec::new();
    for proc in procs.values().filter(|proc| proc.pid != 0) {
        let name = if proc.name.is_empty() { "?" } else { &proc.name };
        match merged.iter_mut().find(|slot| slot.0 == name) {
            Some(slot) => slot.1 += proc.rss as f64,
            None => merged.push((name.to_string(), proc.rss as f64)),
        }
    }
    merged.sort_by(|a, b| b.1.total_cmp(&a.1));
    let top_apps: Vec<Value> = merged.into_iter().take(8).map(|(name, bytes)| json!({"name": name, "memory_mb": mb(bytes)})).collect();
    // pid 0 is the idle process.
    let busy: f64 = cpu.iter().filter(|(pid, _)| **pid != 0).map(|(_, used)| *used).sum();
    let ncpu = std::thread::available_parallelism().map_or(1, usize::from);
    let (total_bytes, free_bytes) = (memory.0 as f64, memory.1 as f64);
    let used_percent = if total_bytes > 0.0 { round_to((total_bytes - free_bytes) / total_bytes * 100.0, 1) } else { 0.0 };
    let pc = json!({
        "memory_used_percent": used_percent,
        "memory_total_gb": round_to(total_bytes / GB, 1),
        "memory_free_gb": round_to(free_bytes / GB, 1),
        "cpu_percent": round_to((busy / ncpu as f64).min(100.0), 1),
        "cpus": ncpu,
        "processes": procs.len(),
        "top_apps": top_apps,
    });
    let mut uefn: Vec<&Proc> = procs.values().filter(|proc| UEFN_NAMES.iter().any(|name| proc.name.to_lowercase().starts_with(name))).collect();
    uefn.sort_by_key(|proc| std::cmp::Reverse(proc.private));
    let uefn: Vec<Value> = uefn.into_iter().take(3).map(info).collect();
    let parts = [
        ("app", app), ("helpers", helpers.into()), ("other_ducky_processes", ducky_rows.into()), ("uefn", uefn.into()), ("pc", pc), ("ducky_total", total),
        ("backend", backend), ("plugin_host", plugin_host),
    ];
    parts.into_iter().map(|(key, value)| (key.to_string(), value)).collect()
}

/// A process's thread count. macOS's process table has none (one `ps` cannot say), so
/// there it is asked of the one process the report names.
fn threads_of(proc: &Proc) -> u32 {
    #[cfg(target_os = "macos")]
    if proc.threads == 0 {
        return mac_threads(proc.pid);
    }
    proc.threads
}

/// `proc_pidinfo(PROC_PIDTASKINFO)`'s thread count; 0 when it can't be asked.
#[cfg(target_os = "macos")]
fn mac_threads(pid: i64) -> u32 {
    /// `struct proc_taskinfo` (`<sys/proc_info.h>`).
    #[repr(C)]
    #[derive(Default)]
    #[allow(dead_code)] // the layout the call fills; only the thread count is read
    struct TaskInfo {
        sizes_and_times: [u64; 6],
        counters: [i32; 9],
        threadnum: i32,
        numrunning: i32,
        priority: i32,
    }
    extern "C" {
        fn proc_pidinfo(pid: i32, flavor: i32, arg: u64, buffer: *mut std::ffi::c_void, size: i32) -> i32;
    }
    const PROC_PIDTASKINFO: i32 = 4;
    let mut info = TaskInfo::default();
    let size = std::mem::size_of::<TaskInfo>() as i32;
    let Ok(pid) = i32::try_from(pid) else { return 0 };
    // SAFETY: the buffer is this frame's, of the size passed.
    let wrote = unsafe { proc_pidinfo(pid, PROC_PIDTASKINFO, 0, std::ptr::addr_of_mut!(info).cast(), size) };
    if wrote == size { u32::try_from(info.threadnum).unwrap_or(0) } else { 0 }
}

/// `_terminals`: the terminals this backend runs, and how many an agent owns.
fn terminals() -> Value {
    let (open, agent_owned) = crate::terminals::manager::MANAGER.counts();
    json!({"open": open, "agent_owned": agent_owned})
}

/// `_perf`: the last saved perf report, or an excerpt of it when it is long.
fn perf_part(report: Option<Value>) -> Value {
    let report = report.filter(Value::is_object).unwrap_or_else(|| json!({}));
    let text = crate::store::pyjson::dumps_ascii(&report);
    if text.len() < PERF_MAX {
        return report;
    }
    json!({"note": "perf report trimmed (ducky_perf_report has all of it)", "excerpt": &text[..PERF_MAX]})
}

/// `agent_state.classify`: a running agent's state from what is known of it,
/// `{state, since_s, detail}`. `question` `{prompt, age_s}`, `approval` an Allow card,
/// `tool` `{tool, age_s}`; each null when there is none.
fn classify(question: &Value, approval: &Value, tool: &Value, output_age_s: Option<f64>, now: f64) -> Value {
    // Python's round: halves to even.
    let secs = |value: Option<f64>| value.map(|s| s.round_ties_even() as i64);
    if !question.is_null() {
        return json!({"state": "needs_answer", "since_s": secs(question["age_s"].as_f64()), "detail": super::site::text(&question["prompt"])});
    }
    if !approval.is_null() {
        let created = &approval["created_at"];
        let since = truthy(created).then(|| now - created.as_f64().unwrap_or(0.0));
        return json!({"state": "needs_approval", "since_s": secs(since), "detail": super::site::text(&approval["command"]).chars().take(200).collect::<String>()});
    }
    let tool_age = tool["age_s"].as_f64().unwrap_or(0.0);
    if !tool.is_null() && tool_age > TOOL_SLOW_S {
        return json!({"state": "running_command", "since_s": secs(Some(tool_age)), "detail": super::site::text(&tool["tool"])});
    }
    match output_age_s {
        Some(age) if age <= OUTPUT_FRESH_S => json!({"state": "working", "since_s": secs(Some(age)), "detail": ""}),
        _ => json!({"state": "silent", "since_s": secs(output_age_s), "detail": ""}),
    }
}

/// `_running_agents`: every chat with a turn running here, the ones that need the person first.
async fn running_agents(api: &Api) -> Value {
    use crate::agent::turn::state::RUNS;
    use crate::panel_rest::ui_rpc;
    let cards = crate::terminals::manager::MANAGER.pending_cards();
    let at = now();
    let mut rows: Vec<Value> = Vec::new();
    for cid in RUNS.running() {
        let question = match ui_rpc::pending_question(api, &cid).await {
            Ok(Some(found)) => json!({"prompt": super::site::text(&found["text"]), "age_s": at - found["since"].as_f64().filter(|s| *s != 0.0).unwrap_or(at)}),
            // Another kind of window request (a Show me).
            _ if ui_rpc::has_pending_for_conv(api, &cid).await.unwrap_or(false) => json!({"prompt": "", "age_s": null}),
            _ => Value::Null,
        };
        let approval = cards.iter().find(|card| card["conv_id"] == cid.as_str() || card["lead_conv_id"] == cid.as_str()).cloned().unwrap_or_default();
        let tool = RUNS.running_tool(&cid).map(|tool| json!({"tool": tool["name"], "age_s": at - tool["started_at"].as_f64().filter(|s| *s != 0.0).unwrap_or(at)})).unwrap_or_default();
        let mut row = json!({"id": cid});
        if let (Some(row), Value::Object(state)) = (row.as_object_mut(), classify(&question, &approval, &tool, RUNS.last_output_age_s(&cid), at)) {
            row.extend(state);
        }
        rows.push(row);
    }
    let rank = |row: &Value| AGENT_ORDER.iter().position(|state| row["state"] == *state).unwrap_or(9);
    rows.sort_by_key(rank);
    json!({"count": rows.len(), "agents": rows})
}

/// `service.all_programs`: every running sandbox program with its chat, memory, ports and
/// CPU over the report's sample. Call from a blocking thread.
fn program_rows(progs: &[Arc<crate::sandbox::programs::Program>], procs: &Table, cpu: &HashMap<i64, f64>) -> Vec<Value> {
    if progs.is_empty() {
        return Vec::new();
    }
    let trees: Vec<Vec<i64>> = progs.iter().map(|prog| prog.tree(procs)).collect();
    let listening = crate::sandbox::programs::listening(&trees.concat());
    let row = |(prog, tree): (&Arc<crate::sandbox::programs::Program>, &Vec<i64>)| {
        let mut out = Fields::from_iter([("conv_id".to_string(), json!(prog.conv_id))]);
        if let Value::Object(row) = prog.row(Some((procs, &listening))) {
            out.extend(row);
        }
        out.insert("cpu_percent".into(), round_to(tree.iter().map(|pid| cpu.get(pid).copied().unwrap_or(0.0)).sum(), 1).into());
        Value::Object(out)
    };
    progs.iter().zip(&trees).map(row).collect()
}

/// `stop_sandbox` (one chat's programs, or every chat's for `all` or none) and
/// `prune_sandboxes`, with the app's memory before and after.
async fn sandbox_care(api: &Arc<Api>, action: &str, target: &str) -> Value {
    let rss = || async { tokio::task::spawn_blocking(own_rss).await.unwrap_or(0.0) };
    let before = rss().await;
    let mut done = Fields::from_iter([("ok".to_string(), true.into()), ("action".to_string(), action.into())]);
    if action == "prune_sandboxes" {
        let (removed, kept) = match crate::sandbox::prune(api).await {
            Ok(removed) => (removed, None),
            Err(why) => (Vec::new(), Some(why)),
        };
        done.insert("removed".into(), removed.into());
        if let Some(why) = kept {
            done.insert("note".into(), why.into());
        }
    } else if !target.is_empty() && target != "all" {
        if let Value::Object(said) = crate::sandbox::programs::stop(target, 0).await {
            done.extend(said);
        }
    } else {
        done.insert("stopped".into(), crate::sandbox::programs::stop_everything().await.into());
    }
    done.insert("app_memory_mb".into(), json!({"before": mb(before), "after": mb(rss().await)}));
    done.into()
}

/// `ducky_health` from an agent's tool server, and the health page of Settings, which asks for
/// `detail` "memory": only who uses the memory ([`memory::look`]), a cheap look it may repeat.
pub async fn ducky_health_snapshot(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    if args.get("detail").is_some_and(|detail| detail == "memory") {
        return Ok(json!({"ok": true, "memory": memory::look(&api).await}));
    }
    start_core_wait();
    let (report, who) = tokio::join!(snapshot(Arc::clone(&api), args), memory::look(&api));
    let mut report = report?;
    if let Some(out) = report.as_object_mut() {
        // The findings stay last.
        let found = out.remove("findings").unwrap_or_default();
        out.insert("memory".into(), who);
        out.insert("findings".into(), found);
    }
    Ok(report)
}

/// The report itself. Auto-heal asks it without the core-wait meter, which would wake 100
/// times a second for three minutes after every check.
async fn snapshot(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let base = api.repos.data_dir().to_path_buf();
    let (plugins, files) = (base.clone(), base.clone());
    let running = running_agents(&api).await;
    let idle = running["count"] == 0;
    crate::sandbox::programs::reap().await;
    let progs = crate::sandbox::programs::all();
    let look = probe(LOOK_LIMIT, move || {
        let (procs, cpu) = proc::sample(Duration::from_secs(1));
        Some((process_parts(&procs, &cpu, proc::memory(), own_plugin_workers(&plugins), idle, &proc::cmdline, &tcp_established()), program_rows(&progs, &procs, &cpu)))
    });
    let small = probe(FILES_LIMIT, move || Some(small_files(&files)));
    let gpu = probe(LOOK_LIMIT, crate::app_services::low_memory::gpu_read);
    let promise = probe(LOOK_LIMIT, crate::api::reports::boot::promise_left_gb);
    let (look, small, mut storage, gpu, promise) = tokio::join!(look, small, folders(base), gpu, promise);
    // A look that hung: the same parts, of an empty table.
    let (mut parts, programs) = look.unwrap_or_else(|| (process_parts(&Table::new(), &HashMap::new(), (0, 0), HashMap::new(), idle, &|_| Asked::default(), &HashMap::new()), Vec::new()));
    let programs_mb = round_to(programs.iter().map(|row| row["memory_mb"].as_f64().unwrap_or(0.0)).sum(), 1);
    let (sizes, falls, sandboxes) = small.unwrap_or_else(|| (Fields::new(), tool_fallbacks(&Value::Null, 0.0), 0));
    storage.extend(sizes);
    let (calls, calls_total) = inflight();
    let waits: Vec<f64> = METER.lock().map(|meter| meter.samples.iter().copied().collect()).unwrap_or_default();
    if let Some(app) = parts.get_mut("app").and_then(Value::as_object_mut) {
        app.extend([("hot_threads".to_string(), json!([])), ("core_wait_ms".to_string(), core_wait_stats(&waits)), ("inflight".to_string(), calls.into()), ("inflight_total".to_string(), calls_total.into())]);
    }
    let running_now = parts.get("pc").and_then(|pc| pc["processes"].as_u64()).unwrap_or_default() as usize;
    let ended = probe(LOOK_LIMIT, move || proc::ended_held(running_now)).await;
    if let Some(pc) = parts.get_mut("pc").and_then(Value::as_object_mut) {
        pc.insert("ended_held".into(), ended.into());
        // What the system may still promise to programs, where it keeps a limit.
        if let Some((left, limit)) = promise {
            pc.insert("promise_left_gb".into(), round_to(left, 1).into());
            pc.insert("promise_limit_gb".into(), round_to(limit, 1).into());
        }
    }
    let mut take = |key: &str| parts.remove(key).unwrap_or_default();
    let mut out = json!({
        "ok": true,
        "app": take("app"),
        "helpers": take("helpers"),
        "other_ducky_processes": take("other_ducky_processes"),
        "uefn": take("uefn"),
        "pc": take("pc"),
        "sandboxes": {"count": sandboxes, "programs": programs.into_iter().take(20).collect::<Vec<_>>(), "programs_memory_mb": programs_mb},
        "terminals": terminals(),
        "storage": storage,
        "running_agents": running,
        "agent_hosts": [],
        "ducky_total": take("ducky_total"),
        "backend": take("backend"),
        "plugin_host": take("plugin_host"),
        "gpu": gpu,
        "agents_in_window": [],
        "ui_last_hour": {},
        "auto_heal": HEALED.lock().map(|healed| healed.clone()).unwrap_or_default(),
        "tool_fallbacks": falls,
    });
    if args.get("detail").is_some_and(truthy) {
        let report = match api.repos.store().await {
            Ok(store) => crate::store::kv::get_doc(store, "cache_docs", "perf_report_latest".into()).await.map_err(|failed| failed.0),
            Err(failed) => Err(failed.0),
        };
        out["perf"] = match report {
            Ok(report) => perf_part(report),
            Err(failed) => json!({"error": failed}),
        };
    }
    let vm = probe(VM_LIMIT, crate::sandbox::vm::idle::health_snapshot).await;
    out["sandbox_idle"] = tokio::task::spawn_blocking(move || sandbox_idle(vm)).await.unwrap_or(Value::Null);
    if let Ok(store) = api.repos.store().await {
        let lock = super::reports::tools::db_lock_since(store, 1.0).await;
        if !lock.is_null() {
            out["db_lock"] = lock;
        }
    }
    let found = findings::findings(&out, now());
    out["findings"] = found.into();
    Ok(out)
}

/// The idle check's sources: the VM's state (`sandbox_vm`, which starts nothing) and the
/// sandbox counters (`sampler_ticks`, `engine_calls`, `watchdog`). Reading them is all.
fn sandbox_idle(vm: Value) -> Value {
    use crate::sandbox::inventory::{ENGINE_CALLS, SAMPLER_TICKS};
    use std::sync::atomic::Ordering::SeqCst;
    json!({
        "sandbox_vm": vm,
        "sampler_ticks": SAMPLER_TICKS.load(SeqCst),
        "engine_calls": ENGINE_CALLS.load(SeqCst),
        "watchdog": crate::sandbox::watchdog::health(),
        // Programs and file cache apart, so nobody reads the cache as use.
        "vm_memory": crate::sandbox::vm::memory_back::health(),
    })
}

// ----------------------------------------------------------------------- self-care

/// Delete the downloaded-video cache; MB freed on disk.
#[allow(clippy::disallowed_methods)] // only ever run by spawn_blocking
fn trim_caches(base: &Path) -> f64 {
    let cache = base.join("cache").join("web_video");
    let _ = std::fs::create_dir_all(&cache);
    let mut freed = 0u64;
    for entry in std::fs::read_dir(&cache).into_iter().flatten().flatten() {
        if let Some(meta) = std::fs::metadata(entry.path()).ok().filter(|meta| meta.is_file()) {
            freed += meta.len();
            let _ = std::fs::remove_file(entry.path());
        }
    }
    mb(freed as f64)
}

/// `'Forge Engine'` from `'forge-engine'` (`str.title`).
fn title(name: &str) -> String {
    let mut out = String::new();
    let mut inside = false;
    for c in name.replace('-', " ").chars() {
        if c.is_alphabetic() {
            out.extend(if inside { c.to_lowercase().collect::<Vec<_>>() } else { c.to_uppercase().collect() });
        } else {
            out.push(c);
        }
        inside = c.is_alphabetic();
    }
    out
}

/// `['4 idle Forge workers']`, one per plugin.
fn workers_text(rows: &[Value]) -> Vec<String> {
    let mut counts: Vec<(String, i64)> = Vec::new();
    for row in rows {
        let plugin = pystr(&row["plugin"]);
        match counts.iter_mut().find(|slot| slot.0 == plugin) {
            Some(slot) => slot.1 += 1,
            None => counts.push((plugin, 1)),
        }
    }
    counts.iter().map(|(plugin, n)| plural(*n, &format!("idle {} worker", title(plugin)), &format!("idle {} workers", title(plugin)))).collect()
}

fn own_rss() -> f64 {
    proc::table().get(&i64::from(std::process::id())).map_or(0.0, |me| me.rss as f64)
}

fn stop_orphan_bridges() -> Vec<Value> {
    let procs = proc::table();
    let found = orphan_bridges(&procs, i64::from(std::process::id()), &proc::cmdline);
    found.into_iter().filter(|(row, name)| proc::terminate(int(&row["pid"]), name)).map(|(row, _)| row).collect()
}

/// Free what Ducky itself holds and no longer uses (`free_ducky_memory`): orphaned
/// bridges and tool servers, idle plugin workers, the video cache. Never a running
/// turn, UEFN, or anything outside Ducky. `{freed_mb, did: [..]}`.
/// `terminals_closed`: the idle agent terminals closed just before (it needs the runtime).
fn free_ducky_memory(base: &Path, terminals_closed: usize) -> Fields {
    let before = own_rss();
    let mut did: Vec<String> = Vec::new();
    let bridges = stop_orphan_bridges();
    if !bridges.is_empty() {
        did.push(plural(bridges.len() as i64, "leftover bridge", "leftover bridges"));
    }
    if terminals_closed > 0 {
        did.push(plural(terminals_closed as i64, "idle terminal", "idle terminals"));
    }
    let (procs, cpu) = proc::sample(Duration::from_secs(1));
    let idle = idle_plugin_workers(&procs, &cpu, i64::from(std::process::id()), now(), &HashMap::new(), &proc::cmdline);
    let workers: Vec<Value> = idle.into_iter().filter(|row| procs.get(&int(&row["pid"])).is_some_and(|proc| proc::terminate_tree(proc.pid, &proc.name))).collect();
    did.extend(workers_text(&workers));
    trim_caches(base);
    let stopped: f64 = bridges.iter().chain(&workers).map(|row| row["mb"].as_f64().unwrap_or(0.0)).sum();
    let freed = stopped + if before > 0.0 { mb(before - own_rss()).max(0.0) } else { 0.0 };
    Fields::from_iter([("freed_mb".to_string(), round_to(freed, 1).into()), ("did".to_string(), did.into())])
}

/// `editor_gateway.free_uefn_memory`: trim the biggest UEFN's working set. Never touches
/// its objects, level or undo history, so it is safe while UEFN works.
fn free_uefn_memory() -> Value {
    let procs = proc::table();
    let Some(uefn) = procs.values().filter(|p| UEFN_NAMES.iter().any(|name| p.name.to_lowercase().starts_with(name))).max_by_key(|p| p.private) else {
        return json!({"ok": false, "error": "UEFN isn't running."});
    };
    if !proc::trim(uefn.pid) {
        return json!({"ok": false, "error": "Windows refused to trim UEFN's memory."});
    }
    let after = proc::table().get(&uefn.pid).map_or(uefn.rss, |p| p.rss) as f64;
    let before = uefn.rss as f64;
    json!({
        "ok": true, "freed_gb": round_to((before - after).max(0.0) / GB, 1), "at": now(), "pid": uefn.pid, "why": "on request",
        "working_set_gb": {"before": round_to(before / GB, 1), "after": round_to(after / GB, 1)},
        "private_gb": round_to(uefn.private as f64 / GB, 1), "note": FREE_UEFN_NOTE,
    })
}

/// One self-care action, on a blocking thread. `closed`: the agent terminals the caller
/// closed first, for the actions that close them.
fn care(base: &Path, action: &str, closed: Vec<String>) -> Value {
    if action == "free_uefn_memory" {
        return free_uefn_memory();
    }
    let before = own_rss();
    let mut done = Fields::from_iter([("ok".to_string(), true.into()), ("action".to_string(), action.into())]);
    match action {
        "stop_orphan_bridges" => {
            let stopped: Vec<Value> = stop_orphan_bridges().iter().map(|row| json!({"pid": row["pid"], "role": row["role"]})).collect();
            done.insert("stopped".into(), stopped.into());
        }
        "trim_caches" => {
            done.insert("freed_mb".into(), trim_caches(base).into());
        }
        "close_idle_terminals" => {
            done.insert("closed".into(), closed.into());
            // ponytail: Python also says why each one stayed open (`kept`); this manager keeps no reasons.
            done.insert("kept".into(), json!({}));
        }
        // Nothing here waits for a collector: memory is given back when its owner goes, so
        // there is never anything to free. Kept so an agent's call still answers.
        "collect_garbage" => {
            done.insert("objects_freed".into(), 0.into());
        }
        "free_ducky_memory" => done.extend(free_ducky_memory(base, closed.len())),
        _ => return json!({"ok": false, "error": format!("action must be one of: {}.", ACTIONS.join(", "))}),
    }
    done.insert("app_memory_mb".into(), json!({"before": mb(before), "after": mb(own_rss())}));
    done.into()
}

/// `restart_plugin_host`: stop every plugin host (its process is killed with whatever it
/// leaked); the next plugin call starts a fresh one.
fn restart_plugin_host() -> Value {
    let Some(pool) = crate::plugins::pool() else { return json!({"ok": false, "error": "No plugin host runs in this backend."}) };
    pool.stop();
    json!({"ok": true, "action": "restart_plugin_host", "did": "stopped the plugin host; the next plugin call starts a fresh one"})
}

/// `compact_history`: every project's file history pruned and capped (`Ledger::prune_all`),
/// then ducky.db rebuilt at the next start (the vacuum marker) to give the space back.
async fn compact_history(api: &Arc<Api>) -> Value {
    let store = match api.repos.store().await {
        Ok(store) => store.clone(),
        Err(failed) => return json!({"ok": false, "error": failed.0}),
    };
    let ledger = crate::files::journal::Ledger::new(store, tokio::runtime::Handle::current());
    let folder = api.repos.data_dir().to_path_buf();
    let done = tokio::task::spawn_blocking(move || (ledger.prune_all(HISTORY_KEEP_DAYS, HISTORY_KEEP_RUNS), crate::store::backups::request_vacuum(&folder).is_ok())).await;
    match done {
        Ok((Ok(pruned), marked)) => json!({
            "ok": true, "action": "compact_history", "pruned": pruned, "vacuum_at_next_start": marked,
            "did": format!("freed {} MB of file history{}", mb(pruned["freed_bytes"].as_f64().unwrap_or(0.0)), if marked { "; ducky.db is rebuilt at the next start" } else { "" }),
        }),
        Ok((Err(failed), _)) => json!({"ok": false, "error": failed}),
        Err(stopped) => json!({"ok": false, "error": stopped.to_string()}),
    }
}

/// What auto-heal did, newest last (the report's `auto_heal`).
static HEALED: Mutex<Vec<Value>> = Mutex::new(Vec::new());
static HEAL_STATE: Mutex<HealState> = Mutex::new(HealState { leak_checks: 0, last_compact: 0.0 });

/// Auto-heal: every [`HEAL_EVERY`], a health check; the fixes it calls for
/// ([`findings::due_heals`]) run by themselves and are recorded. While this API lives.
pub async fn auto_heal_ticker(api: Weak<Api>) {
    tokio::time::sleep(HEAL_FIRST).await;
    loop {
        let Some(alive) = api.upgrade() else { return };
        if let Ok(snap) = snapshot(Arc::clone(&alive), Fields::new()).await {
            let idle = snap["running_agents"]["count"] == 0;
            let found = snap["findings"].as_array().cloned().unwrap_or_default();
            let due = HEAL_STATE.lock().map(|mut state| findings::due_heals(&mut state, &found, idle, now())).unwrap_or_default();
            for action in due {
                let fields = Fields::from_iter([("action".to_string(), json!(action))]);
                let out = ducky_self_care_run(Arc::clone(&alive), fields).await.unwrap_or_else(|error| json!({"ok": false, "error": error}));
                let said = if out["ok"] == true { pystr(&out["did"]) } else { format!("failed: {}", pystr(&out["error"])) };
                if let Ok(mut healed) = HEALED.lock() {
                    healed.push(json!({"at": now(), "action": action, "fixed": format!("{action} {said}").trim().to_string()}));
                    let extra = healed.len().saturating_sub(HEAL_KEEP);
                    healed.drain(..extra);
                }
            }
        }
        drop(alive);
        tokio::time::sleep(HEAL_EVERY).await;
    }
}

/// `ducky_self_care` from an agent's tool server.
pub async fn ducky_self_care_run(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let action = args.get("action").filter(|action| truthy(action)).map(pystr).unwrap_or_default().trim().to_string();
    match action.as_str() {
        "restart_plugin_host" => return Ok(restart_plugin_host()),
        "compact_history" => return Ok(compact_history(&api).await),
        _ => {}
    }
    let target = args.get("target").map(super::site::text).unwrap_or_default();
    if action == "stop_chat" {
        return Ok(memory::stop_chat(&api, &target).await);
    }
    if ["stop_sandbox", "prune_sandboxes"].contains(&action.as_str()) {
        return Ok(sandbox_care(&api, &action, &target).await);
    }
    let base = api.repos.data_dir().to_path_buf();
    let closed = if ["close_idle_terminals", "free_ducky_memory"].contains(&action.as_str()) {
        crate::terminals::manager::MANAGER.close_idle(&api, now() + ALL_QUIET_S).await
    } else {
        Vec::new()
    };
    tokio::task::spawn_blocking(move || care(&base, &action, closed)).await.map_err(|stopped| stopped.to_string())
}

// ----------------------------------------------------------------------- the tests' way in

pub(super) fn table_of(rows: &Value) -> Table {
    let row = |p: &Value| Proc {
        pid: int(&p["pid"]),
        ppid: int(&p["ppid"]),
        name: pystr(&p["name"]),
        rss: p["rss"].as_u64().unwrap_or(0),
        private: p["private"].as_u64().unwrap_or(0),
        shown: p["private"].as_u64().unwrap_or(0),
        threads: int(&p["threads"]) as u32,
        handles: int(&p["handles"]) as u32,
        cpu_s: p["cpu_s"].as_f64().unwrap_or(0.0),
        started: p["started"].as_f64().unwrap_or(0.0),
    };
    rows.as_array().into_iter().flatten().map(|p| (int(&p["pid"]), row(p))).collect()
}

/// `{"<pid>": value}` by pid.
fn by_pid<T>(map: &Value, read: impl Fn(&Value) -> T) -> HashMap<i64, T> {
    map.as_object().into_iter().flatten().filter_map(|(pid, value)| Some((pid.parse().ok()?, read(value)))).collect()
}

fn strings(value: &Value) -> Vec<String> {
    value.as_array().into_iter().flatten().map(pystr).collect()
}

/// The parity tests' way in (`/__rs/health/<what>`): the pure parts, on the process
/// table and command lines a test gives. Nothing here looks at this PC or stops anything.
pub fn check(what: &str, body: &Value) -> Value {
    let procs = table_of(&body["procs"]);
    let cmds = by_pid(&body["cmdlines"], strings);
    let cmdline = |pid: i64| (cmds.get(&pid).cloned().unwrap_or_default(), String::new());
    let seconds = |map: &Value| -> HashMap<String, f64> { map.as_object().into_iter().flatten().map(|(key, at)| (key.clone(), at.as_f64().unwrap_or(0.0))).collect() };
    let (me, at) = (int(&body["me"]), body["now"].as_f64().unwrap_or(0.0));
    match what {
        "findings" => findings::findings(&body["snap"], at).into(),
        "core_wait" => core_wait_stats(&body["samples"].as_array().into_iter().flatten().filter_map(Value::as_f64).collect::<Vec<_>>()),
        "tool_fallbacks" => tool_fallbacks(&body["data"], at),
        "plugin" => json!({"role": role(&strings(&body["cmd"])), "home": plugin_home(&strings(&body["cmd"])), "of": plugin_of(&strings(&body["cmd"]))}),
        "footprint" => {
            let told = Told {
                known: by_pid(&body["known"], |pair| (pystr(&pair[0]), pystr(&pair[1]))),
                host_pids: body["host_pids"].as_array().into_iter().flatten().map(int).collect(),
                idle: truthy(&body["idle"]),
                now: at,
                last_used: seconds(&body["last_used"]),
                own_workers: by_pid(&body["own_workers"], pystr),
            };
            footprint(&procs, me, &told, &cmdline)
        }
        "orphans" => orphan_bridges(&procs, me, &cmdline).into_iter().map(|(row, _)| row).collect(),
        "idle_workers" => idle_plugin_workers(&procs, &by_pid(&body["cpu"], |used| used.as_f64().unwrap_or(0.0)), me, at, &seconds(&body["last_used"]), &cmdline).into(),
        "workers_text" => workers_text(body["rows"].as_array().map(Vec::as_slice).unwrap_or_default()).into(),
        "agent_state" => classify(&body["question"], &body["approval"], &body["tool"], body["output_age_s"].as_f64(), at),
        _ => Value::Null,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_vm_that_does_not_answer_in_time_reads_null_and_holds_nothing_up() {
        // Inside the tool's own limit, with room for the rest of the report.
        assert!(VM_LIMIT.as_secs_f64() < crate::mcp::limits::QUICK_READ_LIMIT_S / 2.0);
        let begun = Instant::now();
        let vm: Value = probe(Duration::from_millis(100), || {
            std::thread::sleep(Duration::from_secs(2));
            json!({"state": "ready"})
        })
        .await;
        assert!(vm.is_null() && begun.elapsed() < Duration::from_secs(1), "{vm} after {:?}", begun.elapsed());
        // The idle part still carries its counters with an unknown VM.
        let idle = sandbox_idle(vm);
        assert!(idle["sandbox_vm"].is_null() && idle["sampler_ticks"].is_u64());
    }

    #[test]
    fn the_idle_sources_are_in_the_snapshot_and_move_with_their_counters() {
        use crate::sandbox::inventory::{ENGINE_CALLS, SAMPLER_TICKS};
        use std::sync::atomic::Ordering::SeqCst;
        let before = sandbox_idle(json!({"state": "stopped"}));
        for key in ["sandbox_vm", "sampler_ticks", "engine_calls", "watchdog", "vm_memory"] {
            assert!(before.get(key).is_some(), "{key}: {before}");
        }
        assert_eq!(before["sandbox_vm"]["state"], "stopped");
        SAMPLER_TICKS.fetch_add(1, SeqCst);
        ENGINE_CALLS.fetch_add(2, SeqCst);
        let after = sandbox_idle(Value::Null);
        let n = |v: &Value, k: &str| v[k].as_u64().unwrap();
        assert!(n(&after, "sampler_ticks") > n(&before, "sampler_ticks"));
        assert!(n(&after, "engine_calls") >= n(&before, "engine_calls") + 2);
    }

    #[test]
    fn the_storage_walk_lists_the_sandbox_vm_only_when_there_is_one() {
        let base = std::env::temp_dir().join(format!("ducky-health-storage-{}", crate::api::uuid4()));
        let row = json!({"name": "Sandbox VM", "total_mb": 3584, "offer": {"action": "sandbox_vm_remove"}});
        let with = walk_storage(&base, || Some(row.clone()));
        assert_eq!(with["sandbox_vm"]["offer"]["action"], "sandbox_vm_remove");
        assert!(with.contains_key("chats_mb"), "the folders are still listed");
        assert!(!walk_storage(&base, || None).contains_key("sandbox_vm"), "no machine, no row");
        // The cached walk the report reads is the one that asks for it.
        let source = include_str!("health.rs");
        let walk = &source[source.find("async fn folders(").expect("the walk")..];
        assert!(walk[..walk.find("\n}\n").expect("its end")].contains("walk_storage(&base, sandbox_vm_row)"));
    }

    #[test]
    fn closing_the_idle_terminals_leaves_a_running_command_alone() {
        // A finished chat's terminal that was quiet for five minutes when the clean-up came.
        let quiet = 300.0 + ALL_QUIET_S;
        let closes = |quiet, busy, background, children| crate::terminals::manager::should_close_idle(false, false, true, quiet, busy, Some(background), children);
        assert!(closes(ALL_QUIET_S, false, false, false), "nothing runs in it");
        assert!(!closes(quiet, false, true, true), "a background command");
        assert!(!closes(quiet, true, false, true), "a command it waits for");
    }

    fn args(words: &[&str]) -> Vec<String> {
        words.iter().map(|word| word.to_string()).collect()
    }

    #[test]
    fn the_plugin_host_is_found_by_its_command_line_with_its_threads_and_connections() {
        // MIB_TCPTABLE_OWNER_PID: a count, then 24-byte rows (state at 0, pid at 20).
        let mut table = 3u32.to_le_bytes().to_vec();
        for (state, pid) in [(5u32, 11u32), (5, 11), (2, 11)] {
            let mut row = [0u8; 24];
            row[..4].copy_from_slice(&state.to_le_bytes());
            row[20..].copy_from_slice(&pid.to_le_bytes());
            table.extend(row);
        }
        let established = established_counts(&table, 24, 0, 20);
        assert_eq!(established, HashMap::from([(11, 2)]), "a listening socket is no connection");
        let procs = table_of(&json!([
            {"pid": 10, "ppid": 1, "name": "Ducky-Backend.exe", "threads": 50},
            {"pid": 11, "ppid": 10, "name": "UEFN-Ducky.exe", "threads": 600},
            {"pid": 12, "ppid": 10, "name": "UEFN-Ducky.exe", "threads": 30},
            {"pid": 13, "ppid": 10, "name": "bash.exe", "threads": 4},
        ]));
        let cmdline = |pid: i64| (if pid == 11 { args(&["UEFN-Ducky.exe", "--plugin-host"]) } else { args(&["x", "mcp"]) }, String::new());
        let host = plugin_host_part(&procs, 10, &cmdline, &established);
        assert_eq!(host, json!({"pids": [11], "threads": 600, "tcp": 2}));
    }

    #[test]
    fn uefn_opened_from_ducky_is_in_its_own_section_and_not_in_duckys_total() {
        let gb = 1024.0 * 1024.0 * 1024.0;
        let mut procs = table_of(&json!([
            {"pid": 10, "ppid": 1, "name": "UEFN-Ducky.exe"},
            {"pid": 11, "ppid": 10, "name": "UEFN-Ducky.exe"},
            {"pid": 12, "ppid": 11, "name": "UnrealEditorFortnite-Win64-Shipping.exe"},
            {"pid": 13, "ppid": 12, "name": "FortniteClient-Win64-Shipping.exe"},
            {"pid": 14, "ppid": 11, "name": "claude.exe"},
        ]));
        for (pid, size) in [(10, 0.25), (11, 0.5), (12, 24.0), (13, 12.0), (14, 0.25)] {
            procs.get_mut(&pid).unwrap().private = (size * gb) as u64;
        }
        let total = footprint(&procs, 10, &Told { idle: true, ..Told::default() }, &|_| Asked::default());
        assert_eq!((total["total_mb"].clone(), total["parts"]["agents"].clone()), (json!(1024.0), json!(256.0)), "{total}");
        assert_eq!(total["big_idle_processes"].as_array().unwrap().len(), 1, "the backend, never UEFN: {total}");
    }

    #[test]
    fn a_command_line_says_the_role_and_the_plugin() {
        assert_eq!(role(&args(&["x", "bridge", "--shared-daemon"])), "shared tool server");
        assert_eq!(role(&args(&["x", "Bridge", "--port", "1"])), "tool server (bridge)");
        assert_eq!((role(&args(&["bridge"])), role(&args(&["x", "agent-host"])), role(&args(&["x", "--multiprocessing-fork"]))), ("app", "agent host", "worker"));
        let forge = args(&["python.exe", "C:\\Users\\x\\AppData\\Local\\UEFN-Ducky\\UEFN_Plugins\\\\forge\\forge-engine\\worker.py"]);
        assert_eq!((plugin_home(&forge), plugin_of(&forge)), ("forge".into(), "forge".into()));
        assert_eq!(plugin_home(&args(&["python", "D:/repos/uefn-plugin-city-builder/run.py"])), "city-builder");
        assert_eq!(plugin_home(&args(&["python", "D:/tools/blend_3-Engine/run.py"])), "blend_3");
        assert_eq!((plugin_home(&args(&["python", "D:/uefn_plugins/"])), plugin_of(&args(&["python", "D:/x/plugins/atlas/w.py"]))), (String::new(), "atlas".into()));
        assert_eq!((plugin_of(&args(&["python", "D:/tools/jobs/w.py", "-v"])), plugin_of(&args(&["python", "-m", "worker"]))), ("jobs".into(), "plugin".into()));
        assert_eq!(workers_text(&[json!({"plugin": "forge-3d"}), json!({"plugin": "atlas"}), json!({"plugin": "forge-3d"})]), ["2 idle Forge 3D workers", "1 idle Atlas worker"]);
    }

    #[test]
    fn percentiles_and_fallbacks_read_as_python_reads_them() {
        let samples: Vec<f64> = (1..=100).rev().map(f64::from).collect();
        assert_eq!(core_wait_stats(&samples), json!({"p50": 50.0, "p95": 95.0, "max": 100.0, "samples": 100}));
        assert_eq!(core_wait_stats(&[])["samples"], 0);
        let recent = json!([{"at": 2800.0, "reason": "old"}, {"at": 9940.0, "reason": "one"}, "junk", {"at": "9995", "reason": "two"}]);
        assert_eq!(tool_fallbacks(&json!({"count": 91, "recent": recent}), 10_000.0), json!({"count": 91, "last_hour": 2, "reason": "two"}));
        assert_eq!(tool_fallbacks(&json!({"count": "x", "last_at": 9970, "reason": "r"}), 10_000.0), json!({"count": 1, "last_hour": 1, "reason": "r"}));
        assert_eq!(tool_fallbacks(&json!([1]), 10_000.0), json!({"count": 0, "last_hour": 0, "reason": ""}));
    }

    #[tokio::test]
    async fn a_probe_that_hangs_does_not_hold_the_report() {
        let started = Instant::now();
        #[allow(clippy::disallowed_methods)] // on a blocking thread
        let slow = probe(Duration::from_millis(50), || {
            std::thread::sleep(Duration::from_secs(2));
            Some(1)
        });
        assert_eq!((slow.await, probe(Duration::from_secs(5), || Some(2)).await), (None, Some(2)));
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[tokio::test]
    async fn the_meter_runs_while_reports_ask_for_it() {
        start_core_wait();
        start_core_wait();
        let meter = METER.lock().unwrap();
        assert!(meter.running && meter.until.is_some());
    }

    #[tokio::test]
    async fn health_terminals_reports_real_agent_owned_count() {
        use crate::terminals::manager::MANAGER;
        let dir = std::env::temp_dir().join(format!("health-terms-{}", crate::api::uuid4()));
        let api = crate::api::Api::new(Arc::new(crate::store::http::Repos::new(dir.clone())), std::collections::HashMap::new());
        let cwd = std::env::temp_dir().to_string_lossy().to_string();

        let chat_t = MANAGER.spawn(&api, "bash", &cwd, "h-chat", false, "health-chat", false, false, true, &[]).await;
        let run_t = MANAGER.spawn(&api, "bash", &cwd, "h-run", false, "", false, false, true, &[]).await;
        let user_t = MANAGER.spawn(&api, "bash", &cwd, "h-user", false, "", false, false, false, &[]).await;
        let ids: Vec<String> = [&chat_t, &run_t, &user_t].iter().map(|v| v["session_id"].as_str().unwrap().to_string()).collect();

        let report = terminals();
        assert!(report["open"].as_u64().unwrap_or(0) >= 3, "{report}");
        assert!(report["agent_owned"].as_u64().unwrap_or(0) >= 2, "{report}");

        for sid in ids {
            let _ = MANAGER.kill(&api, &sid, false);
        }
        let _ = std::fs::remove_dir_all(dir);
    }
}
