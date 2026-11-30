//! Nested MCP servers that run as a program on this PC (`client_pool.py`'s stdio half):
//! one child per server, newline-delimited JSON-RPC on its stdin / stdout, started on its
//! first live listing or call and stopped after [`IDLE_EVICT_S`] without a call.
//!
//! A server's tool list is saved with a hash of its settings (`mcp_tool_inventory/<id>.json`,
//! the file Python writes): while it is not running, a listing serves that list and leaves
//! it off until its first call. Changed settings list it live again.
//!
//! The child gets what `mcp.client.stdio` gives it: the safe default environment plus the
//! block's `env`, its stderr inherited, no console window on Windows, and on Linux / macOS
//! the block made runnable (`login_path::posix_stdio_block`).
//! ponytail: a stopped child is killed (Python closes its stdin and waits first), and the
//! listing's retry backoff and "unavailable" marks stay with whoever lists every server.

use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use regex::Regex;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{ChildStdin, ChildStdout};
use tokio::sync::oneshot;

use super::nested::{content_text, TOGGLE_HINT, TOOL_TIMEOUT_S};
use crate::store::pyjson::{dumps_ascii, pystr, sorted, truthy};

pub const CONNECT_TIMEOUT_S: f64 = 45.0;
pub const IDLE_EVICT_S: f64 = 15.0 * 60.0;
const EVICT_EVERY_S: f64 = 60.0;
const INVENTORY_DIR: &str = "mcp_tool_inventory";
const PROTOCOL: &str = "2025-06-18";
/// `mcp.client.stdio.DEFAULT_INHERITED_ENV_VARS`.
#[cfg(windows)]
const DEFAULT_ENV: &[&str] = &["APPDATA", "HOMEDRIVE", "HOMEPATH", "LOCALAPPDATA", "PATH", "PATHEXT", "PROCESSOR_ARCHITECTURE", "SYSTEMDRIVE", "SYSTEMROOT", "TEMP", "USERNAME", "USERPROFILE"];
#[cfg(not(windows))]
const DEFAULT_ENV: &[&str] = &["HOME", "LOGNAME", "PATH", "SHELL", "TERM", "USER"];

enum Failure {
    Late,
    Rpc(String),
    Broken(String),
}

impl Failure {
    fn detail(self) -> String {
        match self {
            Failure::Late => "timed out".into(),
            Failure::Rpc(m) | Failure::Broken(m) => m,
        }
    }
}

type Waiters = Mutex<HashMap<String, oneshot::Sender<Value>>>;

struct Child {
    /// The block it was started with: other settings start a new one.
    settings: String,
    stdin: Arc<tokio::sync::Mutex<ChildStdin>>,
    waiting: Arc<Waiters>,
    alive: Arc<AtomicBool>,
    busy: AtomicUsize,
    used: Mutex<Instant>,
    /// Killed when the last holder lets go.
    _process: Mutex<tokio::process::Child>,
}

async fn send(stdin: &tokio::sync::Mutex<ChildStdin>, message: &Value) -> std::io::Result<()> {
    let line = format!("{message}\n");
    let mut pipe = stdin.lock().await;
    pipe.write_all(line.as_bytes()).await?;
    pipe.flush().await
}

/// The child's answers to their waiting requests; its own requests answered (`ping`).
async fn read(stdout: ChildStdout, stdin: Arc<tokio::sync::Mutex<ChildStdin>>, waiting: Arc<Waiters>, alive: Arc<AtomicBool>) {
    let mut lines = BufReader::new(stdout).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let Ok(message) = serde_json::from_str::<Value>(&line) else { continue };
        if message.get("method").is_some() {
            if let Some(id) = message.get("id").filter(|id| !id.is_null()) {
                let reply = if message["method"] == "ping" {
                    json!({"jsonrpc": "2.0", "id": id, "result": {}})
                } else {
                    json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": "Method not found"}})
                };
                let _ = send(&stdin, &reply).await;
            }
            continue;
        }
        let Some(key) = message.get("id").map(Value::to_string) else { continue };
        if let Some(tx) = waiting.lock().unwrap_or_else(|e| e.into_inner()).remove(&key) {
            let _ = tx.send(message);
        }
    }
    alive.store(false, Ordering::SeqCst);
    waiting.lock().unwrap_or_else(|e| e.into_inner()).clear();
}

impl Child {
    async fn rpc(&self, method: &str, params: Value, timeout_s: f64) -> Result<Value, Failure> {
        let id = json!(format!("ducky-{}", crate::api::uuid4()));
        let key = id.to_string();
        let (tx, rx) = oneshot::channel();
        self.waiting.lock().unwrap_or_else(|e| e.into_inner()).insert(key.clone(), tx);
        let forget = || self.waiting.lock().unwrap_or_else(|e| e.into_inner()).remove(&key);
        if !self.alive.load(Ordering::SeqCst) {
            forget();
            return Err(Failure::Broken("the server has exited".into()));
        }
        if let Err(e) = send(&self.stdin, &json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})).await {
            forget();
            return Err(Failure::Broken(e.to_string()));
        }
        let answer = match tokio::time::timeout(Duration::from_secs_f64(timeout_s), rx).await {
            Err(_) => {
                forget();
                return Err(Failure::Late);
            }
            Ok(Err(_)) => return Err(Failure::Broken("the server closed its output".into())),
            Ok(Ok(answer)) => answer,
        };
        if let Some(error) = answer.get("error").filter(|e| !e.is_null()) {
            return Err(Failure::Rpc(error["message"].as_str().map(str::to_string).unwrap_or_else(|| error.to_string())));
        }
        Ok(answer.get("result").cloned().unwrap_or(json!({})))
    }

    fn touch(&self) {
        *self.used.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
    }
}

/// `get_windows_executable_command`: the command on PATH, else with `.cmd` / `.bat` /
/// `.exe` / `.ps1`, else as given.
fn program(command: &str) -> String {
    let Some(path) = std::env::var_os("PATH").filter(|_| cfg!(windows)) else { return command.into() };
    let find = |name: &str| crate::terminals::shells::which_in(name, &path).map(|p| p.to_string_lossy().into_owned());
    find(command).or_else(|| [".cmd", ".bat", ".exe", ".ps1"].iter().find_map(|ext| find(&format!("{command}{ext}")))).unwrap_or_else(|| command.into())
}

/// Start the block's program and finish the MCP handshake ([`CONNECT_TIMEOUT_S`]).
async fn start(block: &Value) -> Result<Child, String> {
    let settings = block.to_string();
    let block = if super::login_path::IS_POSIX { super::login_path::posix_stdio_block(block) } else { block.clone() };
    let command = if truthy(&block["command"]) { pystr(&block["command"]) } else { return Err("'command'".into()) };
    let args: Vec<String> = block["args"].as_array().into_iter().flatten().map(pystr).collect();
    let mut cmd = tokio::process::Command::new(program(&command));
    cmd.args(&args).env_clear();
    for key in DEFAULT_ENV {
        if let Some(value) = std::env::var(key).ok().filter(|v| !v.starts_with("()")) {
            cmd.env(key, value);
        }
    }
    for (key, value) in block["env"].as_object().into_iter().flatten() {
        cmd.env(key, pystr(value));
    }
    cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::inherit()).kill_on_drop(true);
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    let mut process = cmd.spawn().map_err(|e| e.to_string())?;
    let stdin = Arc::new(tokio::sync::Mutex::new(process.stdin.take().ok_or("no stdin")?));
    let stdout = process.stdout.take().ok_or("no stdout")?;
    let (waiting, alive) = (Arc::new(Waiters::default()), Arc::new(AtomicBool::new(true)));
    tokio::spawn(read(stdout, Arc::clone(&stdin), Arc::clone(&waiting), Arc::clone(&alive)));
    let child = Child { settings, stdin, waiting, alive, busy: AtomicUsize::new(0), used: Mutex::new(Instant::now()), _process: Mutex::new(process) };
    let init = json!({"protocolVersion": PROTOCOL, "capabilities": {}, "clientInfo": {"name": "uefn-ducky", "version": env!("CARGO_PKG_VERSION")}});
    child.rpc("initialize", init, CONNECT_TIMEOUT_S).await.map_err(Failure::detail)?;
    let _ = send(&child.stdin, &json!({"jsonrpc": "2.0", "method": "notifications/initialized"})).await;
    Ok(child)
}

/// One listed tool as the pool keeps it: `{prefix}__{tool}`, its description (else its
/// name), schema, output schema and annotations (`Tool.model_dump(exclude_none=True)`).
fn namespaced(manifest: &Value, tool: &Value) -> Value {
    let name = pystr(&tool["name"]);
    let description = tool.get("description").filter(|d| truthy(d)).map(pystr).unwrap_or_else(|| name.clone());
    let mut row = json!({"name": super::registry::namespace_tool_name(manifest, &name), "description": description, "inputSchema": tool.get("inputSchema").cloned().unwrap_or(json!({}))});
    for key in ["outputSchema", "annotations"] {
        match tool.get(key) {
            Some(Value::Object(fields)) if key == "annotations" => row[key] = Value::Object(fields.iter().filter(|(_, v)| !v.is_null()).map(|(k, v)| (k.clone(), v.clone())).collect()),
            Some(value) if !value.is_null() => row[key] = value.clone(),
            _ => {}
        }
    }
    row
}

/// `_inventory_file`: (path, settings hash) of a stdio server's saved list; None for HTTP / SSE.
pub fn inventory_file(server: &str, manifest: &Value) -> Option<(PathBuf, String)> {
    static UNSAFE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[^A-Za-z0-9._-]").expect("pattern"));
    if super::servers::manifest_transport(manifest) != "stdio" {
        return None;
    }
    let digest: String = Sha256::digest(dumps_ascii(&sorted(manifest)).as_bytes()).iter().map(|b| format!("{b:02x}")).collect();
    let safe = UNSAFE.replace_all(server, "_");
    Some((crate::app_data_dir().join(INVENTORY_DIR).join(format!("{safe}.json")), digest))
}

/// `_load_saved_inventory`: the saved list while the settings are the same. Reads a file.
#[allow(clippy::disallowed_methods)]
fn load_inventory(server: &str, manifest: &Value) -> Option<Vec<Value>> {
    let (path, digest) = inventory_file(server, manifest)?;
    let data: Value = serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()?;
    (data["settings"] == digest.as_str()).then(|| data["tools"].as_array().cloned()).flatten()
}

/// `_save_inventory`. Writes a file.
#[allow(clippy::disallowed_methods)]
fn save_inventory(server: &str, manifest: &Value, tools: &[Value]) {
    let Some((path, digest)) = inventory_file(server, manifest) else { return };
    let Some(folder) = path.parent() else { return };
    let tmp = path.with_file_name(format!("{}.{}.tmp", path.file_name().unwrap_or_default().to_string_lossy(), std::process::id()));
    let text = dumps_ascii(&json!({"settings": digest, "tools": tools}));
    if std::fs::create_dir_all(folder).and_then(|_| std::fs::write(&tmp, text)).and_then(|_| std::fs::rename(&tmp, &path)).is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
}

pub struct StdioPool {
    children: Mutex<HashMap<String, Arc<Child>>>,
    starting: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    inventories: Mutex<HashMap<String, Vec<Value>>>,
}

static POOL: LazyLock<StdioPool> = LazyLock::new(|| StdioPool { children: Mutex::default(), starting: Mutex::default(), inventories: Mutex::default() });
static SWEEPING: AtomicBool = AtomicBool::new(false);

pub fn pool() -> &'static StdioPool {
    &POOL
}

impl StdioPool {
    fn live(&self, server: &str, block: &Value) -> Option<Arc<Child>> {
        let children = self.children.lock().unwrap_or_else(|e| e.into_inner());
        // `settings` is the block's JSON text: `String == Value` would only match a JSON string.
        let settings = block.to_string();
        children.get(server).filter(|c| c.alive.load(Ordering::SeqCst) && c.settings == settings).cloned()
    }

    /// `server`'s running child, else a new one (one start at a time per server).
    async fn child(&self, server: &str, block: &Value) -> Result<Arc<Child>, String> {
        let gate = Arc::clone(self.starting.lock().unwrap_or_else(|e| e.into_inner()).entry(server.to_string()).or_default());
        let _held = gate.lock().await;
        if let Some(found) = self.live(server, block) {
            return Ok(found);
        }
        self.forget(server);
        let child = Arc::new(start(block).await?);
        self.children.lock().unwrap_or_else(|e| e.into_inner()).insert(server.to_string(), Arc::clone(&child));
        if !SWEEPING.swap(true, Ordering::SeqCst) {
            tokio::spawn(async {
                loop {
                    tokio::time::sleep(Duration::from_secs_f64(EVICT_EVERY_S)).await;
                    pool().evict_idle(IDLE_EVICT_S);
                }
            });
        }
        Ok(child)
    }

    /// Stop `server`'s child: its next live listing or call starts it again.
    pub fn forget(&self, server: &str) {
        self.children.lock().unwrap_or_else(|e| e.into_inner()).remove(server);
    }

    /// `evict_idle`: stop each child with no call for `max_idle_s` and none running.
    pub fn evict_idle(&self, max_idle_s: f64) -> usize {
        let mut children = self.children.lock().unwrap_or_else(|e| e.into_inner());
        let before = children.len();
        children.retain(|_, c| c.alive.load(Ordering::SeqCst) && (c.busy.load(Ordering::SeqCst) > 0 || c.used.lock().unwrap_or_else(|e| e.into_inner()).elapsed().as_secs_f64() <= max_idle_s));
        before - children.len()
    }

    /// `list_tools_for_plugin`: start it if needed and list it now, retried once on a
    /// broken stream (not on a timeout); the list is saved when it changed.
    pub async fn list_live(&self, server: &str, manifest: &Value, block: &Value) -> Result<Vec<Value>, String> {
        let child = self.child(server, block).await?;
        let answer = match child.rpc("tools/list", json!({}), CONNECT_TIMEOUT_S).await {
            Ok(answer) => answer,
            Err(Failure::Late) => return Err("timed out".into()),
            Err(_) => {
                self.forget(server);
                self.child(server, block).await?.rpc("tools/list", json!({}), CONNECT_TIMEOUT_S).await.map_err(Failure::detail)?
            }
        };
        let tools: Vec<Value> = answer["tools"].as_array().into_iter().flatten().filter(|t| t["name"].is_string()).map(|t| namespaced(manifest, t)).collect();
        let known = self.inventories.lock().unwrap_or_else(|e| e.into_inner()).get(server) == Some(&tools);
        if !known {
            let (server, manifest, kept) = (server.to_string(), manifest.clone(), tools.clone());
            let _ = tokio::task::spawn_blocking(move || save_inventory(&server, &manifest, &kept)).await;
        }
        self.inventories.lock().unwrap_or_else(|e| e.into_inner()).insert(server.to_string(), tools.clone());
        Ok(tools)
    }

    /// `server`'s tools as `{prefix}__{tool}` rows: live while it runs, else the list it
    /// gave last (this run's or the saved one), else started and listed.
    pub async fn list_tools(&self, server: &str, manifest: &Value, block: &Value) -> Result<Vec<Value>, String> {
        if self.live(server, block).is_none() {
            let mut kept = self.inventories.lock().unwrap_or_else(|e| e.into_inner()).get(server).cloned();
            if kept.is_none() {
                let (sid, saved) = (server.to_string(), manifest.clone());
                kept = tokio::task::spawn_blocking(move || load_inventory(&sid, &saved)).await.ok().flatten();
            }
            if let Some(tools) = kept {
                self.inventories.lock().unwrap_or_else(|e| e.into_inner()).insert(server.to_string(), tools.clone());
                return Ok(tools);
            }
        }
        self.list_live(server, manifest, block).await
    }

    /// `call_tool` for a stdio server: the tool's text, or the words the agent hears.
    pub async fn call_tool(&self, server: &str, block: &Value, tool: &str, arguments: &Value) -> Result<String, String> {
        let child = self.child(server, block).await.map_err(|detail| {
            format!(
                "Nested MCP '{server}' session unavailable for tool '{tool}': {detail}. The server may answer TCP but have a dead MCP \
                 session — use the Ducky fallback tool for this step; {TOGGLE_HINT}"
            )
        })?;
        child.touch();
        child.busy.fetch_add(1, Ordering::SeqCst);
        let arguments = if arguments.is_object() { arguments.clone() } else { json!({}) };
        let answer = child.rpc("tools/call", json!({"name": tool, "arguments": arguments}), TOOL_TIMEOUT_S).await;
        child.busy.fetch_sub(1, Ordering::SeqCst);
        child.touch();
        match answer {
            Err(Failure::Late) => Err(format!(
                "Nested MCP '{server}' tool '{tool}' timed out after {TOOL_TIMEOUT_S:.0}s — server reachable but unresponsive. If the app \
                 this server drives shows a dialog, ducky_app_popups(app=...) shows it and ducky_app_popup_press answers it. Else use the \
                 Ducky fallback tool for this step; {TOGGLE_HINT}"
            )),
            Err(_) => {
                // It may have run: the child is stopped, the call never replayed.
                self.forget(server);
                Err(format!("Nested MCP '{server}' tool '{tool}' connection failed; execution may have occurred. Check the result before retrying."))
            }
            Ok(result) => {
                let text = content_text(&result["content"]);
                if result["isError"] == true {
                    let trimmed: String = text.trim().chars().take(4000).collect();
                    return Err(format!("{server} {tool} failed: {trimmed}"));
                }
                Ok(text)
            }
        }
    }

    /// `test_plugin` for a stdio server: a live listing, then its `health_probe_tool`.
    pub async fn test_server(&self, server: &str, manifest: &Value, block: &Value) -> Value {
        let tools = match self.list_live(server, manifest, block).await {
            Ok(tools) => tools,
            Err(error) => return json!({"ok": false, "error": error, "hint": hint_for_connect_error(&error, "stdio"), "stages": []}),
        };
        let mut stages = vec![json!({"stage": "list_tools", "ok": true, "tool_count": tools.len()})];
        if let Some(probe) = manifest["health_probe_tool"].as_str().map(str::trim).filter(|p| !p.is_empty()) {
            let name = super::registry::namespace_tool_name(manifest, probe);
            match self.call_tool(server, block, probe, &json!({})).await {
                Ok(_) => stages.push(json!({"stage": "health_probe", "ok": true, "tool": name})),
                Err(error) => {
                    stages.push(json!({"stage": "health_probe", "ok": false, "error": error}));
                    return json!({
                        "ok": false, "error": error, "hint": "MCP server started but health probe failed — check external app (e.g. Blender addon).",
                        "stages": stages, "tool_count": tools.len(),
                    });
                }
            }
        }
        let names: Vec<&Value> = tools.iter().take(40).map(|t| &t["name"]).collect();
        json!({"ok": true, "tool_count": tools.len(), "stages": stages, "tools": names})
    }
}

/// `_hint_for_connect_error`: what to try for a server that would not connect.
pub fn hint_for_connect_error(message: &str, transport: &str) -> String {
    let low = message.to_lowercase();
    let has = |words: &[&str]| words.iter().any(|w| low.contains(w));
    let hint = if transport == "http" || transport == "sse" {
        if has(&["401", "403", "unauthorized", "forbidden"]) {
            "Auth rejected — check the plugin's Authorization header / API token (use ${SECRET:NAME} and store the token in the keyring)."
        } else if has(&["404", "not found"]) {
            "Endpoint returned 404 — verify the server.url path (e.g. it should end in /mcp)."
        } else if has(&["timed out", "timeout"]) {
            "Connection timed out — the MCP endpoint is unreachable or slow; verify the URL and that the server is running."
        } else if has(&["getaddrinfo", "name or service", "nodename", "resolve"]) {
            "DNS lookup failed — the host in server.url can't be resolved; check for typos."
        } else if has(&["refused", "connect call failed", "connection error"]) {
            "Connection refused — nothing is listening at server.url; check host/port and that the server is up."
        } else if has(&["certificate", "ssl", "tls"]) {
            "TLS/certificate error — the endpoint's certificate is invalid or self-signed."
        } else if has(&["sse", "text/event-stream", "content-type"]) {
            "Transport mismatch — the server may expect a different type (try 'sse' vs 'streamable-http')."
        } else {
            "HTTP MCP connection failed — verify server.url, transport type, and auth headers."
        }
    } else if has(&["enoent", "not found"]) {
        if cfg!(windows) {
            "Install uv and use full path to uvx, or cmd /c uvx in plugin server config."
        } else {
            "Install uv (https://docs.astral.sh/uv/) so uvx is on PATH."
        }
    } else if has(&["connection", "9876"]) {
        "Start the external app addon (e.g. Blender MCP sidebar → Connect)."
    } else {
        ""
    };
    hint.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows_and_hints() {
        let manifest = json!({"id": "srv", "tool_prefix": "srv", "server": {"type": "stdio", "command": "x"}});
        let row = namespaced(&manifest, &json!({"name": "go", "inputSchema": {"type": "object"}, "annotations": {"readOnlyHint": true, "title": null}}));
        assert_eq!(row, json!({"name": "srv__go", "description": "go", "inputSchema": {"type": "object"}, "annotations": {"readOnlyHint": true}}));
        assert!(inventory_file("a/b", &manifest).is_some_and(|(p, _)| p.ends_with("mcp_tool_inventory/a_b.json")));
        assert_eq!(hint_for_connect_error("HTTP 404", "http"), "Endpoint returned 404 — verify the server.url path (e.g. it should end in /mcp).");
        assert_eq!(hint_for_connect_error("boom", "stdio"), "");
    }
}
