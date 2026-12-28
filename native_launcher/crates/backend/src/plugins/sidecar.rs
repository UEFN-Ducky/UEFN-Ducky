//! The plugin sidecar: Python's plugin host on its own (`plugin_host/sidecar.py`,
//! `--plugin-host`), spoken to in JSON lines.
//!
//! A request is `{"id": n, "op": ..., ...}`; its answer `{"id": n, "ok": true, "result": ...}`
//! or `{"id": n, "ok": false, "error": ...}`. A line without an id is the host's own event
//! (`{"t": "event", "event": {...}}`, a plugin's UI push), or one item of a streaming
//! request (`{"t": "stream", "stream": n, "event": {...}}`, before its answer; [`Sidecar::stream`]).
//!
//! - It is started by [`Sidecar::start`] (after the window is drawn), and again by the
//!   next call after it died: a call in flight when it dies gets an error, never a hang.
//! - Tool lists are answered from the last list while it loads ([`Sidecar::list_tools`]).
//! - [`Pool`]: one sidecar per plugin that asks for its own process, one for the rest.
//! - A host nothing called for [`IDLE_STOP`] is stopped ([`Sidecar::stop_if_idle`]); the next
//!   call starts it again, and tool lists come from the last list meanwhile. One over
//!   [`FAT_MB`] is stopped after only [`FAT_QUIET`]: between agent turns, never during one.
//!   A fat one that only its plugins' own background work holds is restarted instead, once
//!   none of those plugins was called for [`HELD_QUIET`].

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot};

/// The contract version both ends speak (`sidecar.PROTOCOL`).
pub const PROTOCOL: i64 = 1;
/// What a call in flight gets when the host goes away.
pub const STOPPED: &str = "the plugin host stopped; the next call starts a new one";
/// A tool list waits this long for a host that is still loading, then answers the last list.
const LIST_WAIT: Duration = Duration::from_millis(300);
/// A host with no call, no request running (a coding agent turn, a stream) and no tool-server
/// traffic for this long is stopped: Dec 8 2026 it held 780 MB with nothing calling it.
pub const IDLE_STOP: Duration = Duration::from_secs(600);
/// How often each host is checked for [`IDLE_STOP`] and [`FAT_QUIET`].
const IDLE_CHECK: Duration = Duration::from_secs(60);
/// A host holding more private memory than this is restarted once quiet for [`FAT_QUIET`]:
/// Dec 10 2026 it held 742 MB with four agents running, so it was never idle ten minutes.
pub const FAT_MB: f64 = 400.0;
pub const FAT_QUIET: Duration = Duration::from_secs(60);
/// A host over [`FAT_MB`] held only by its plugins' own background work (threads, tasks,
/// `"background": true`; never an `api.keep_alive`), none of them called for this long, is
/// restarted: the work starts again in the new host, without what the old one piled up.
/// Dec 11 2026: WoW Pilot's and ROBLOX MCP's watchers held a 572 MB host for 15 hours.
pub const HELD_QUIET: Duration = Duration::from_secs(1800);

pub type Reader = Pin<Box<dyn AsyncRead + Send>>;
pub type Writer = Pin<Box<dyn AsyncWrite + Send>>;

/// One running host: its pipes, and the process when there is one (killed on drop).
pub struct Pipes {
    pub reader: Reader,
    pub writer: Writer,
    pub child: Option<tokio::process::Child>,
}

pub type Spawn = Arc<dyn Fn() -> io::Result<Pipes> + Send + Sync>;
pub type OnEvent = Arc<dyn Fn(Value) + Send + Sync>;

/// A request waiting for its answer, and for a streaming one its items.
struct Waiter {
    answer: oneshot::Sender<Result<Value, String>>,
    items: Option<mpsc::UnboundedSender<Value>>,
}

type Pending = Arc<Mutex<HashMap<u64, Waiter>>>;

/// A lock that outlives a panic elsewhere: what it guards (a link, a table, a list) stays
/// whole, and a poisoned one made every later call to this host panic (1.2.537).
fn held<T>(lock: &Mutex<T>) -> MutexGuard<'_, T> {
    lock.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A streaming request: its id (for `cancel`), its items, then its answer.
pub struct Stream {
    pub id: u64,
    pub items: mpsc::UnboundedReceiver<Value>,
    pub answer: oneshot::Receiver<Result<Value, String>>,
}

struct Link {
    lines: mpsc::UnboundedSender<String>,
    pending: Pending,
    alive: Arc<AtomicBool>,
}

pub struct Sidecar {
    spawn: Spawn,
    on_event: OnEvent,
    link: Mutex<Option<Link>>,
    /// The running host's process id (none for an in-process fake).
    pid: Mutex<Option<u32>>,
    next_id: AtomicU64,
    /// How many hosts this sidecar started (a restart counts).
    pub starts: AtomicU64,
    tools: Mutex<Vec<Value>>,
    /// When a call last started or ended (tool lists and idle checks don't count).
    used: Mutex<Instant>,
    /// Stopped for being idle: tool lists answer the last list instead of starting it again.
    parked: AtomicBool,
    watching: AtomicBool,
}

impl Sidecar {
    pub fn new(spawn: Spawn, on_event: OnEvent) -> Arc<Sidecar> {
        Arc::new(Sidecar {
            spawn,
            on_event,
            link: Mutex::new(None),
            pid: Mutex::new(None),
            next_id: AtomicU64::new(1),
            starts: AtomicU64::new(0),
            tools: Mutex::new(Vec::new()),
            used: Mutex::new(Instant::now()),
            parked: AtomicBool::new(false),
            watching: AtomicBool::new(false),
        })
    }

    /// Start the host now unless it runs; a host that can't start is tried by the next call.
    pub fn start(&self) -> Result<(), String> {
        self.connect().map(|_| ())
    }

    pub fn running(&self) -> bool {
        held(&self.link).as_ref().is_some_and(|link| link.alive.load(Ordering::SeqCst))
    }

    fn connect(&self) -> Result<(mpsc::UnboundedSender<String>, Pending), String> {
        let mut link_slot = held(&self.link);
        if let Some(link) = link_slot.as_ref().filter(|link| link.alive.load(Ordering::SeqCst)) {
            return Ok((link.lines.clone(), Arc::clone(&link.pending)));
        }
        let Pipes { reader, mut writer, child } = (self.spawn)().map_err(|error| format!("the plugin host did not start: {error}"))?;
        self.starts.fetch_add(1, Ordering::SeqCst);
        *held(&self.pid) = child.as_ref().and_then(tokio::process::Child::id);
        self.parked.store(false, Ordering::SeqCst);
        *held(&self.used) = Instant::now();
        let (lines, mut queue) = mpsc::unbounded_channel::<String>();
        let pending: Pending = Arc::default();
        let alive = Arc::new(AtomicBool::new(true));
        tokio::spawn(async move {
            while let Some(line) = queue.recv().await {
                if writer.write_all(line.as_bytes()).await.is_err() || writer.flush().await.is_err() {
                    break;
                }
            }
        });
        let (reads, on_event, is_alive) = (Arc::clone(&pending), Arc::clone(&self.on_event), Arc::clone(&alive));
        tokio::spawn(async move {
            let _child = child; // kill_on_drop: the process ends with this task
            let mut rows = BufReader::new(reader).lines();
            while let Ok(Some(line)) = rows.next_line().await {
                let Ok(mut row) = serde_json::from_str::<Value>(&line) else { continue };
                // Moved out, never copied: a live-view picture or a big list is megabytes.
                match row.get("id").and_then(Value::as_u64) {
                    Some(id) => {
                        let answer = if row["ok"] == Value::Bool(true) { Ok(row["result"].take()) } else { Err(row["error"].as_str().unwrap_or("the plugin host refused").to_string()) };
                        if let Some(waiter) = held(&reads).remove(&id) {
                            let _ = waiter.answer.send(answer);
                        }
                    }
                    None if row["t"] == "event" => on_event(row["event"].take()),
                    None if row["t"] == "stream" => {
                        let id = row["stream"].as_u64().unwrap_or(0);
                        if let Some(items) = held(&reads).get(&id).and_then(|w| w.items.as_ref()) {
                            let _ = items.send(row["event"].take());
                        }
                    }
                    None => {}
                }
            }
            is_alive.store(false, Ordering::SeqCst);
            for (_, waiter) in held(&reads).drain() {
                let _ = waiter.answer.send(Err(STOPPED.to_string()));
            }
        });
        *link_slot = Some(Link { lines: lines.clone(), pending: Arc::clone(&pending), alive });
        Ok((lines, pending))
    }

    /// Send `op`; its answer (and its items, when `items` is given) come to the returned id.
    fn send(&self, op: &str, fields: Value, items: Option<mpsc::UnboundedSender<Value>>) -> Result<(u64, Pending, oneshot::Receiver<Result<Value, String>>), String> {
        let (lines, pending) = self.connect()?;
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let mut request = match fields {
            Value::Object(map) => map,
            _ => Map::new(),
        };
        request.insert("id".into(), id.into());
        request.insert("op".into(), op.into());
        let (tell, answer) = oneshot::channel();
        held(&pending).insert(id, Waiter { answer: tell, items });
        if lines.send(format!("{}\n", Value::Object(request))).is_err() {
            held(&pending).remove(&id);
            return Err(STOPPED.to_string());
        }
        Ok((id, pending, answer))
    }

    /// A streaming request: no time limit (the caller's Stop sends `cancel` with its id).
    pub fn stream(&self, op: &str, fields: Value) -> Result<Stream, String> {
        *held(&self.used) = Instant::now();
        let (tell, items) = mpsc::unbounded_channel();
        let (id, _, answer) = self.send(op, fields, Some(tell))?;
        Ok(Stream { id, items, answer })
    }

    /// One request; `fields` are the op's own (`name`, `arguments`, ...).
    pub async fn call(&self, op: &str, fields: Value, limit: Duration) -> Result<Value, String> {
        *held(&self.used) = Instant::now();
        let answer = self.request(op, fields, limit).await;
        *held(&self.used) = Instant::now();
        answer
    }

    /// [`Sidecar::call`] that doesn't count as use (tool lists, idle checks, memory reports).
    pub(crate) async fn request(&self, op: &str, fields: Value, limit: Duration) -> Result<Value, String> {
        let (id, pending, answer) = self.send(op, fields, None)?;
        match tokio::time::timeout(limit, answer).await {
            Ok(Ok(answer)) => answer,
            Ok(Err(_)) => Err(STOPPED.to_string()),
            Err(_) => {
                held(&pending).remove(&id);
                Err(format!("the plugin host did not answer {op} in {} s", limit.as_secs()))
            }
        }
    }

    /// The host's tools; while it is still loading (or restarting), the last list.
    pub async fn list_tools(&self) -> Vec<Value> {
        if self.parked.load(Ordering::SeqCst) {
            return held(&self.tools).clone();
        }
        if let Ok(Value::Array(rows)) = self.request("list_tools", json!({}), LIST_WAIT).await {
            if !rows.is_empty() || held(&self.tools).is_empty() {
                *held(&self.tools) = rows;
            }
        }
        held(&self.tools).clone()
    }

    /// The list a host answered last (or one kept from the run before).
    pub fn cached_tools(&self) -> Vec<Value> {
        held(&self.tools).clone()
    }

    pub fn seed_tools(&self, rows: Vec<Value>) {
        let mut tools = held(&self.tools);
        if tools.is_empty() {
            *tools = rows;
        }
    }

    /// Stop the host (its process is killed); the next call starts a new one.
    pub fn stop(&self) {
        *held(&self.link) = None;
    }

    /// No request waits on the host (a coding agent turn and its `claude.exe` is one) and no
    /// call came for `quiet` before `now`.
    fn idle_at(&self, now: Instant, quiet: Duration) -> bool {
        let waiting = held(&self.link).as_ref().is_some_and(|link| !held(&link.pending).is_empty());
        !waiting && now.saturating_duration_since(*held(&self.used)) >= quiet
    }

    /// The running host's private memory, MB (0 when unknown).
    async fn private_mb(&self) -> f64 {
        let Some(pid) = *held(&self.pid) else { return 0.0 };
        let row = tokio::task::spawn_blocking(move || crate::proc::table().remove(&i64::from(pid))).await.ok().flatten();
        row.map_or(0.0, |row| row.private as f64 / (1024.0 * 1024.0))
    }

    /// Stop a running host idle at `now` ([`IDLE_STOP`], or [`FAT_QUIET`] when it holds over
    /// [`FAT_MB`]), once it says its tool server (agents' Python tools, which don't pass through
    /// here) is idle as long and runs nothing; restart a fat one that only idle plugins'
    /// background work holds ([`HELD_QUIET`]). True when stopped or restarted.
    pub async fn stop_if_idle(&self, now: Instant) -> bool {
        if !self.running() || !self.idle_at(now, FAT_QUIET) {
            return false;
        }
        let mb = self.private_mb().await;
        self.stop_if_quiet(now, mb).await
    }

    async fn stop_if_quiet(&self, now: Instant, private_mb: f64) -> bool {
        let fat = private_mb > FAT_MB;
        let quiet = if fat { FAT_QUIET } else { IDLE_STOP };
        if !self.running() || !self.idle_at(now, quiet) {
            return false;
        }
        let Ok(status) = self.request("status", json!({}), Duration::from_secs(5)).await else { return false };
        let tools_idle = status["tools_idle_s"].as_f64().is_some_and(|s| s >= quiet.as_secs_f64());
        if !tools_idle || !self.idle_at(now, quiet) {
            return false;
        }
        if status["busy"] == Value::Bool(false) {
            self.parked.store(true, Ordering::SeqCst);
            self.stop();
            return true;
        }
        if fat && held_by_idle_plugins_only(&status) {
            self.stop(); // their watchers start again in the new host
            return self.start().is_ok();
        }
        false // an older host without these fields is never stopped
    }

    /// Check this host for [`IDLE_STOP`] every [`IDLE_CHECK`] while it exists (once per host).
    pub fn watch_idle(self: &Arc<Self>) {
        let Ok(rt) = tokio::runtime::Handle::try_current() else { return };
        if self.watching.swap(true, Ordering::SeqCst) {
            return;
        }
        let weak = Arc::downgrade(self);
        rt.spawn(async move {
            loop {
                tokio::time::sleep(IDLE_CHECK).await;
                let Some(host) = weak.upgrade() else { return };
                host.stop_if_idle(Instant::now()).await;
            }
        });
    }
}

/// The host is busy only with its plugins' own background work, which starts again by itself
/// in a new host, and nobody called any of those plugins for [`HELD_QUIET`].
fn held_by_idle_plugins_only(status: &Value) -> bool {
    let Some(rows) = status["keep_alive"].as_array().filter(|rows| !rows.is_empty()) else { return false };
    status["working"] == Value::Bool(false)
        && rows.iter().all(|row| {
            row["restartable"] == Value::Bool(true)
                && row["plugin"].as_str().is_some_and(|plugin| !plugin.is_empty())
                && row["idle_s"].as_f64().is_some_and(|idle| idle >= HELD_QUIET.as_secs_f64())
        })
}

/// How a real host starts: `program <lead> --plugin-host <args>`, in `dir` when given.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostCommand {
    pub program: PathBuf,
    pub lead: Vec<String>,
    pub dir: Option<PathBuf>,
}

impl HostCommand {
    /// `python -m backend.uefn_plugins.plugin_host.sidecar` from `ducky_app/` (a source run).
    pub fn python(python: PathBuf, app_dir: PathBuf) -> HostCommand {
        HostCommand { program: python, lead: vec!["-m".into(), "backend.uefn_plugins.plugin_host.sidecar".into()], dir: Some(app_dir) }
    }

    /// The built app's own exe (`UEFN-Ducky.exe --plugin-host`, `frontend/__main__.py`).
    pub fn app(exe: PathBuf) -> HostCommand {
        HostCommand { program: exe, lead: Vec::new(), dir: None }
    }
}

/// The real host: `python -m backend.uefn_plugins.plugin_host.sidecar --plugin-host ...`
/// from `ducky_app/`, its stderr the app's log, no window of its own.
pub fn python_host(python: PathBuf, app_dir: PathBuf, args: Vec<String>) -> Spawn {
    host(HostCommand::python(python, app_dir), args)
}

/// A real host started by `cmd`, with this host's `--only` / `--skip` `args`.
pub fn host(cmd: HostCommand, args: Vec<String>) -> Spawn {
    Arc::new(move || {
        let mut command = tokio::process::Command::new(&cmd.program);
        command.args(&cmd.lead).arg("--plugin-host").args(&args);
        if let Some(dir) = &cmd.dir {
            command.current_dir(dir);
        }
        if let Some(origin) = super::ORIGIN.get() {
            command.env("DUCKY_BACKEND_ORIGIN", origin);
        }
        command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::inherit()).kill_on_drop(true);
        #[cfg(windows)]
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        let mut child = command.spawn()?;
        let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            return Err(io::Error::other("the plugin host has no pipes"));
        };
        Ok(Pipes { reader: Box::pin(stdout), writer: Box::pin(stdin), child: Some(child) })
    })
}

/// The plugins that asked for a process of their own: `"isolated": true` in plugin.json.
/// Blocking: call it inside `spawn_blocking`.
#[allow(clippy::disallowed_methods)]
pub fn isolated_plugins(plugins_dir: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(plugins_dir) else { return Vec::new() };
    let mut ids: Vec<String> = entries
        .flatten()
        .filter_map(|entry| {
            let manifest: Value = serde_json::from_slice(&std::fs::read(entry.path().join("plugin.json")).ok()?).ok()?;
            let id = manifest["id"].as_str().map(str::to_string).unwrap_or_else(|| entry.file_name().to_string_lossy().into_owned());
            (manifest["isolated"] == Value::Bool(true)).then(|| id.trim().to_lowercase())
        })
        .collect();
    ids.sort();
    ids
}

/// The shared host, and one per isolated plugin. A call goes to its plugin's host.
pub struct Pool {
    pub shared: Arc<Sidecar>,
    pub own: HashMap<String, Arc<Sidecar>>,
}

impl Pool {
    /// `make(args)` builds a host's spawner from its `--only` / `--skip` arguments.
    pub fn new(isolated: &[String], make: impl Fn(Vec<String>) -> Spawn, on_event: OnEvent) -> Pool {
        let skip = if isolated.is_empty() { Vec::new() } else { vec!["--skip".to_string(), isolated.join(",")] };
        let shared = Sidecar::new(make(skip), Arc::clone(&on_event));
        let own = isolated.iter().map(|id| (id.clone(), Sidecar::new(make(vec!["--only".into(), id.clone()]), Arc::clone(&on_event)))).collect();
        Pool { shared, own }
    }

    pub fn start(&self) {
        let _ = self.shared.start();
        self.shared.watch_idle();
        for host in self.own.values() {
            let _ = host.start();
            host.watch_idle();
        }
    }

    /// Stop every host (their processes end); a later call starts them again.
    pub fn stop(&self) {
        self.shared.stop();
        for host in self.own.values() {
            host.stop();
        }
    }

    pub fn for_plugin(&self, plugin_id: &str) -> &Arc<Sidecar> {
        self.own.get(&plugin_id.trim().to_lowercase()).unwrap_or(&self.shared)
    }

    /// Every host's tools, each from its cache while it loads.
    pub async fn list_tools(&self) -> Vec<Value> {
        let mut rows = self.shared.list_tools().await;
        for host in self.own.values() {
            rows.extend(host.list_tools().await);
        }
        rows
    }

    /// The host whose last list has `name`; the shared one when none does.
    pub fn for_tool(&self, name: &str) -> &Arc<Sidecar> {
        self.own.values().find(|host| host.cached_tools().iter().any(|row| row["name"] == name)).unwrap_or(&self.shared)
    }

    /// `who`: the calling agent's identity (`mcp::passthrough::IDENTITY_ENV`'s fields), which the
    /// host binds around the call: a picture goes to that chat, and a sensitive tool answers only
    /// a model the person allowed. Null for the app's own call, which counts as the person's.
    pub async fn call_tool(&self, name: &str, arguments: Value, who: &Value, limit: Duration) -> Result<Value, String> {
        self.for_tool(name).call("call_tool", json!({"name": name, "arguments": arguments, "identity": who}), limit).await
    }

    pub async fn panel_rpc(&self, plugin_id: &str, method: &str, params: Value, limit: Duration) -> Result<Value, String> {
        self.for_plugin(plugin_id).call("panel_rpc", json!({"plugin_id": plugin_id, "method": method, "params": params}), limit).await
    }

    /// Every host hears it: each keeps its own plugins' listeners.
    pub async fn broadcast(&self, op: &str, fields: Value, limit: Duration) -> Vec<Result<Value, String>> {
        let mut answers = vec![self.shared.call(op, fields.clone(), limit).await];
        for host in self.own.values() {
            answers.push(host.call(op, fields.clone(), limit).await);
        }
        answers
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use tokio::io::{duplex, DuplexStream};

    /// A host in this process: answers `echo`, never answers `hang`, lists one tool, and
    /// stops when `kill` is sent anything. A `coding_agent_turn` with the text "slow" or
    /// "stuck" is held until its `cancel`: "slow" then ends 150 ms later, "stuck" never.
    pub(crate) fn fake_host(starts: Arc<AtomicU64>, kill: Arc<Mutex<Option<oneshot::Sender<()>>>>, seen: Arc<Mutex<Vec<Value>>>) -> Spawn {
        Arc::new(move || {
            let (app_side, host_side): (DuplexStream, DuplexStream) = duplex(1 << 16);
            let (app_read, app_write) = tokio::io::split(app_side);
            let (host_read, mut host_write) = tokio::io::split(host_side);
            let run = starts.fetch_add(1, Ordering::SeqCst) + 1;
            let (tell, stop) = oneshot::channel();
            *kill.lock().unwrap() = Some(tell);
            let seen = Arc::clone(&seen);
            tokio::spawn(async move {
                let mut lines = BufReader::new(host_read).lines();
                let mut stop = stop;
                // keep_alive rows: `keep` (a bot connected) or `watch` (a plugin's own watcher)
                let mut holders = Vec::<Value>::new();
                let mut working = false;
                let mut held: Option<Value> = None; // a coding agent's turn waiting for its cancel
                host_write.write_all(b"{\"t\":\"event\",\"event\":{\"type\":\"hello\"}}\n").await.ok();
                loop {
                    tokio::select! {
                        _ = &mut stop => return,
                        line = lines.next_line() => {
                            let Ok(Some(line)) = line else { return };
                            let row: Value = serde_json::from_str(&line).unwrap();
                            seen.lock().unwrap().push(row.clone());
                            let answer = match row["op"].as_str() {
                                Some("hang") => continue,
                                Some("coding_agent_turn") if row["text"] == "slow" || row["text"] == "stuck" => {
                                    held = Some(row.clone());
                                    continue;
                                }
                                // The cancel is answered at once; the turn itself once its agent has ended.
                                Some("cancel") if held.as_ref().is_some_and(|turn| turn["id"] == row["target"]) => {
                                    let turn = held.take().unwrap_or_default();
                                    host_write.write_all(format!("{}\n", json!({"id": row["id"], "ok": true, "result": {"cancelled": true}})).as_bytes()).await.ok();
                                    if turn["text"] == "stuck" {
                                        continue;
                                    }
                                    tokio::time::sleep(Duration::from_millis(150)).await;
                                    json!({"id": turn["id"], "ok": true, "result": {}})
                                }
                                Some("list_tools") => json!({"id": row["id"], "ok": true, "result": [{"name": format!("tool_{run}"), "plugin": "p"}]}),
                                // An agent that takes every message of the person's but "refuse".
                                Some("steer") => {
                                    let sent: Vec<&Value> = row["messages"].as_array().into_iter().flatten().filter(|m| m["text"] != "refuse").map(|m| &m["steer_id"]).collect();
                                    json!({"id": row["id"], "ok": true, "result": {"sent": sent}})
                                }
                                // A turn with quick helpers, all but "gone" working.
                                Some("stop_helper") => json!({"id": row["id"], "ok": true, "result": {"stopped": row["helper_id"] != "gone"}}),
                                Some("boom") => json!({"id": row["id"], "ok": false, "error": "it broke"}),
                                Some("status") => {
                                    let busy = working || !holders.is_empty();
                                    json!({"id": row["id"], "ok": true, "result": {"ready": true, "tools_idle_s": 1e9, "busy": busy, "working": working, "keep_alive": holders}})
                                }
                                Some("memory_report") => json!({"id": row["id"], "ok": true, "result": {"process": {"private_mb": 742}, "gc": {"top": [["dict", 1840211]]}, "containers": [], "asked": row}}),
                                Some("keep") => {
                                    holders.push(json!({"plugin": "bot", "reason": "gateway connected", "restartable": false, "idle_s": 1e9}));
                                    json!({"id": row["id"], "ok": true, "result": {}})
                                }
                                Some("watch") => {
                                    holders.push(json!({"plugin": "watcher", "reason": "thread watcher", "restartable": true, "idle_s": row["idle_s"]}));
                                    working = row["working"] == true;
                                    json!({"id": row["id"], "ok": true, "result": {}})
                                }
                                // "hi", a tool call when the model is "tools", then done
                                Some("gateway_stream") => {
                                    let mut events = vec![json!({"kind": "text_delta", "text": "hi"})];
                                    if row["model"] == "tools" {
                                        events.push(json!({"kind": "tool_calls", "tool_calls": [{"id": "t1", "name": "read", "arguments": {"p": 1}}]}));
                                    }
                                    events.push(json!({"kind": "done", "usage": {"input_tokens": 3, "output_tokens": 1}}));
                                    for event in &events {
                                        host_write.write_all(format!("{}\n", json!({"t": "stream", "stream": row["id"], "event": event})).as_bytes()).await.ok();
                                        if row["model"] == "hang" {
                                            break;
                                        }
                                    }
                                    if row["model"] == "hang" {
                                        continue; // until a cancel
                                    }
                                    json!({"id": row["id"], "ok": true, "result": {"streamed": events.len()}})
                                }
                                _ => json!({"id": row["id"], "ok": true, "result": {"run": run, "got": row}}),
                            };
                            host_write.write_all(format!("{answer}\n").as_bytes()).await.ok();
                        }
                    }
                }
            });
            Ok(Pipes { reader: Box::pin(app_read), writer: Box::pin(app_write), child: None })
        })
    }

    fn sidecar() -> (Arc<Sidecar>, Arc<Mutex<Option<oneshot::Sender<()>>>>, Arc<Mutex<Vec<Value>>>) {
        let (kill, seen, events) = (Arc::default(), Arc::default(), Arc::new(Mutex::new(Vec::new())));
        let heard = Arc::clone(&events);
        let host = Sidecar::new(fake_host(Arc::default(), Arc::clone(&kill), Arc::clone(&seen)), Arc::new(move |event| heard.lock().unwrap().push(event)));
        (host, kill, seen)
    }

    #[tokio::test]
    async fn a_call_is_answered_by_its_id_and_a_refusal_is_an_error() {
        let (host, _, _) = sidecar();
        let answer = host.call("echo", json!({"name": "t", "arguments": {"a": 1}}), Duration::from_secs(5)).await.unwrap();
        assert_eq!(answer["got"]["op"], "echo");
        assert_eq!(answer["got"]["arguments"], json!({"a": 1}));
        assert_eq!(host.call("boom", json!({}), Duration::from_secs(5)).await, Err("it broke".to_string()));
    }

    #[tokio::test]
    async fn killing_the_host_mid_call_errors_and_the_next_call_gets_a_new_one() {
        let (host, kill, _) = sidecar();
        host.start().unwrap();
        let waiting = {
            let host = Arc::clone(&host);
            tokio::spawn(async move { host.call("hang", json!({}), Duration::from_secs(10)).await })
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        let _ = kill.lock().unwrap().take().unwrap().send(());
        assert_eq!(waiting.await.unwrap(), Err(STOPPED.to_string()));
        let next = host.call("echo", json!({}), Duration::from_secs(5)).await.unwrap();
        assert_eq!(next["run"], 2);
        assert_eq!(host.starts.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn a_start_that_panicked_does_not_break_every_later_call() {
        let (tries, inner) = (Arc::new(AtomicU64::new(0)), fake_host(Arc::default(), Arc::default(), Arc::default()));
        let counted = Arc::clone(&tries);
        let spawn: Spawn = Arc::new(move || {
            assert!(counted.fetch_add(1, Ordering::SeqCst) > 0, "first start blows up");
            inner()
        });
        let host = Sidecar::new(spawn, Arc::new(|_| {}));
        let first = Arc::clone(&host);
        assert!(tokio::spawn(async move { first.start() }).await.is_err(), "the panic poisons the link lock");
        assert!(host.call("echo", json!({}), Duration::from_secs(5)).await.is_ok());
        assert!(host.running());
    }

    #[tokio::test]
    async fn a_call_that_is_never_answered_times_out() {
        let (host, _, _) = sidecar();
        let error = host.call("hang", json!({}), Duration::from_millis(100)).await.unwrap_err();
        assert!(error.contains("did not answer hang"), "{error}");
    }

    #[tokio::test]
    async fn tool_lists_come_from_the_cache_while_the_host_is_away() {
        let (host, kill, _) = sidecar();
        host.seed_tools(vec![json!({"name": "kept"})]);
        assert_eq!(host.cached_tools()[0]["name"], "kept");
        assert_eq!(host.list_tools().await[0]["name"], "tool_1");
        let _ = kill.lock().unwrap().take().unwrap().send(());
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!host.running());
        assert_eq!(host.cached_tools()[0]["name"], "tool_1");
    }

    #[tokio::test]
    async fn sidecar_idle_stops_a_host_nothing_called_for_ten_minutes() {
        let (host, _, _) = sidecar();
        host.seed_tools(vec![json!({"name": "kept"})]);
        host.start().unwrap();
        let now = Instant::now();
        assert!(!host.stop_if_idle(now).await, "just started");
        assert!(host.stop_if_idle(now + IDLE_STOP).await);
        assert!(!host.running());
        assert_eq!(host.list_tools().await[0]["name"], "kept", "a tool list doesn't start it again");
        assert_eq!(host.starts.load(Ordering::SeqCst), 1);
        let next = host.call("echo", json!({}), Duration::from_secs(5)).await.unwrap();
        assert_eq!(next["run"], 2, "the next call starts a new host");
    }

    #[tokio::test]
    async fn sidecar_stops_a_fat_quiet_host() {
        let (host, _, _) = sidecar();
        host.start().unwrap();
        let now = Instant::now();
        assert!(!host.stop_if_quiet(now + FAT_QUIET, FAT_MB).await, "400 MB is not fat yet");
        assert!(!host.stop_if_quiet(now, 742.0).await, "just used");
        assert!(host.stop_if_quiet(now + FAT_QUIET, 742.0).await);
        assert!(!host.running());
        let next = host.call("echo", json!({}), Duration::from_secs(5)).await.unwrap();
        assert_eq!(next["run"], 2, "the next turn gets a fresh host");
    }

    #[tokio::test]
    async fn sidecar_keeps_a_fat_host_while_a_request_runs() {
        let (host, _, _) = sidecar();
        let turn = {
            let host = Arc::clone(&host);
            tokio::spawn(async move { host.call("hang", json!({}), Duration::from_secs(3600)).await })
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!host.stop_if_quiet(Instant::now() + IDLE_STOP * 2, 902.0).await);
        assert!(host.running());
        turn.abort();
    }

    #[tokio::test]
    async fn sidecar_idle_keeps_a_host_running_an_agent() {
        let (host, _, _) = sidecar();
        let turn = {
            // a coding agent turn: its claude.exe runs under the host until the turn answers
            let host = Arc::clone(&host);
            tokio::spawn(async move { host.call("hang", json!({}), Duration::from_secs(3600)).await })
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!host.stop_if_idle(Instant::now() + IDLE_STOP * 2).await);
        assert!(host.running());
        turn.abort();
    }

    #[tokio::test]
    async fn sidecar_idle_keeps_a_host_whose_plugin_holds_it() {
        let (host, _, _) = sidecar();
        host.call("keep", json!({}), Duration::from_secs(5)).await.unwrap(); // a bot connected
        assert!(!host.stop_if_idle(Instant::now() + IDLE_STOP * 2).await);
        assert!(host.running());
    }

    #[tokio::test]
    async fn sidecar_restarts_a_fat_quiet_host_only_idle_plugin_watchers_hold() {
        let (host, _, _) = sidecar();
        host.call("watch", json!({"idle_s": HELD_QUIET.as_secs_f64()}), Duration::from_secs(5)).await.unwrap();
        let now = Instant::now();
        assert!(!host.stop_if_quiet(now + IDLE_STOP * 2, 300.0).await, "not fat: its watcher keeps it");
        assert!(host.stop_if_quiet(now + FAT_QUIET, 742.0).await);
        assert!(host.running(), "restarted, not parked");
        assert_eq!(host.starts.load(Ordering::SeqCst), 2);
        assert_eq!(host.call("echo", json!({}), Duration::from_secs(5)).await.unwrap()["run"], 2);
    }

    #[tokio::test]
    async fn sidecar_keeps_a_fat_host_whose_plugins_were_used_or_asked_to_stay() {
        for (op, fields) in [
            ("watch", json!({"idle_s": 60.0})),                                         // its plugin was just called
            ("watch", json!({"idle_s": HELD_QUIET.as_secs_f64(), "working": true})), // a workflow run goes on
            ("keep", json!({})),                                                       // api.keep_alive: a bot connected
        ] {
            let (host, _, _) = sidecar();
            host.call(op, fields.clone(), Duration::from_secs(5)).await.unwrap();
            assert!(!host.stop_if_quiet(Instant::now() + IDLE_STOP * 2, 742.0).await, "{op} {fields}");
            assert!(host.running());
            assert_eq!(host.starts.load(Ordering::SeqCst), 1);
        }
    }

    #[tokio::test]
    async fn a_tool_call_tells_the_host_who_made_it() {
        let pool = Pool::new(&[], |_| fake_host(Arc::default(), Arc::default(), Arc::default()), Arc::new(|_| {}));
        let who = json!({"conv_id": "c1", "model": "m1"});
        let sent = pool.call_tool("t", json!({"a": 1}), &who, Duration::from_secs(5)).await.unwrap()["got"].clone();
        assert_eq!((&sent["name"], &sent["arguments"], &sent["identity"]), (&json!("t"), &json!({"a": 1}), &who));
        let own = pool.call_tool("t", json!({}), &Value::Null, Duration::from_secs(5)).await.unwrap();
        assert_eq!(own["got"]["identity"], Value::Null, "the app's own call names no agent");
    }

    #[tokio::test]
    async fn an_isolated_plugin_gets_its_own_host() {
        let args = Arc::new(Mutex::new(Vec::<Vec<String>>::new()));
        let made = Arc::clone(&args);
        let make = move |host_args: Vec<String>| {
            made.lock().unwrap().push(host_args);
            fake_host(Arc::default(), Arc::default(), Arc::default())
        };
        let pool = Pool::new(&["blender".to_string()], make, Arc::new(|_| {}));
        assert_eq!(*args.lock().unwrap(), vec![vec!["--skip".to_string(), "blender".into()], vec!["--only".to_string(), "blender".into()]]);
        assert!(Arc::ptr_eq(pool.for_plugin("Blender"), &pool.own["blender"]));
        assert!(Arc::ptr_eq(pool.for_plugin("discord"), &pool.shared));
        let answer = pool.panel_rpc("blender", "status", json!({}), Duration::from_secs(5)).await.unwrap();
        assert_eq!(answer["got"]["plugin_id"], "blender");
        assert_eq!(pool.broadcast("account_changed", json!({"before": "", "after": "a"}), Duration::from_secs(5)).await.len(), 2);
    }

    #[test]
    #[allow(clippy::disallowed_methods)]
    fn isolated_plugins_are_read_from_their_manifests() {
        let dir = std::env::temp_dir().join(format!("ducky-sidecar-{}", std::process::id()));
        for (name, manifest) in [("a", r#"{"id": "A", "isolated": true}"#), ("b", r#"{"id": "b"}"#), ("c", "not json")] {
            std::fs::create_dir_all(dir.join(name)).unwrap();
            std::fs::write(dir.join(name).join("plugin.json"), manifest).unwrap();
        }
        assert_eq!(isolated_plugins(&dir), vec!["a".to_string()]);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
