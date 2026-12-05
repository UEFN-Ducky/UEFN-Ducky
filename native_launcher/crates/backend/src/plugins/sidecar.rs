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

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use serde_json::{json, Map, Value};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot};

/// The contract version both ends speak (`sidecar.PROTOCOL`).
pub const PROTOCOL: i64 = 1;
/// What a call in flight gets when the host goes away.
pub const STOPPED: &str = "the plugin host stopped; the next call starts a new one";
/// A tool list waits this long for a host that is still loading, then answers the last list.
const LIST_WAIT: Duration = Duration::from_millis(300);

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
    next_id: AtomicU64,
    /// How many hosts this sidecar started (a restart counts).
    pub starts: AtomicU64,
    tools: Mutex<Vec<Value>>,
}

impl Sidecar {
    pub fn new(spawn: Spawn, on_event: OnEvent) -> Arc<Sidecar> {
        Arc::new(Sidecar { spawn, on_event, link: Mutex::new(None), next_id: AtomicU64::new(1), starts: AtomicU64::new(0), tools: Mutex::new(Vec::new()) })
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
                let Ok(row) = serde_json::from_str::<Value>(&line) else { continue };
                match row.get("id").and_then(Value::as_u64) {
                    Some(id) => {
                        let answer = if row["ok"] == Value::Bool(true) { Ok(row["result"].clone()) } else { Err(row["error"].as_str().unwrap_or("the plugin host refused").to_string()) };
                        if let Some(waiter) = held(&reads).remove(&id) {
                            let _ = waiter.answer.send(answer);
                        }
                    }
                    None if row["t"] == "event" => on_event(row["event"].clone()),
                    None if row["t"] == "stream" => {
                        let id = row["stream"].as_u64().unwrap_or(0);
                        if let Some(items) = held(&reads).get(&id).and_then(|w| w.items.as_ref()) {
                            let _ = items.send(row["event"].clone());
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
        let (tell, items) = mpsc::unbounded_channel();
        let (id, _, answer) = self.send(op, fields, Some(tell))?;
        Ok(Stream { id, items, answer })
    }

    /// One request; `fields` are the op's own (`name`, `arguments`, ...).
    pub async fn call(&self, op: &str, fields: Value, limit: Duration) -> Result<Value, String> {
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
        if let Ok(Value::Array(rows)) = self.call("list_tools", json!({}), LIST_WAIT).await {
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
        for host in self.own.values() {
            let _ = host.start();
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

    pub async fn call_tool(&self, name: &str, arguments: Value, limit: Duration) -> Result<Value, String> {
        self.for_tool(name).call("call_tool", json!({"name": name, "arguments": arguments}), limit).await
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
    /// stops when `kill` is sent anything.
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
                                Some("list_tools") => json!({"id": row["id"], "ok": true, "result": [{"name": format!("tool_{run}"), "plugin": "p"}]}),
                                Some("boom") => json!({"id": row["id"], "ok": false, "error": "it broke"}),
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
