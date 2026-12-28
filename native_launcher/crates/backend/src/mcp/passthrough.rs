//! One agent's link to the Python tool server (`backend/bridge/shared_mcp.py`): the same
//! length-prefixed JSON frames on 127.0.0.1 its stdio adapter speaks
//! (`frontend/shared_mcp_adapter.py`). Each agent gets its own link, so its identity (chat,
//! lane, project) reaches Python with the hello, and one agent's hung call holds no other.

use std::collections::HashMap;
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::{json, Map, Value};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::tcp::OwnedWriteHalf;
use tokio::net::TcpStream;
use tokio::sync::{broadcast, oneshot};

const MAX_FRAME: usize = 16 * 1024 * 1024;
/// The adapter's own hello window (`_HELLO_TIMEOUT_S`).
const HELLO_TIMEOUT_S: u64 = 10;
/// `shared_mcp.SLOT_ENV`: an agent host's agents join that host's tool server.
pub const SLOT_ENV: &str = "UEFN_DUCKY_SHARED_MCP_SLOT";

/// The identity the adapter sends from its environment (`_IDENTITY_ENV`).
pub const IDENTITY_ENV: &[(&str, &str)] = &[
    ("DUCKY_RUN_ID", "run_id"),
    ("DUCKY_CONV_ID", "conv_id"),
    ("DUCKY_PROFILE_ID", "profile_id"),
    ("DUCKY_DUCKY_NAME", "ducky_name"),
    ("DUCKY_MODEL", "model"),
    ("DUCKY_CODING_AGENT", "coding_agent"),
    ("DUCKY_GROUP_ID", "group_id"),
    ("DUCKY_LEADER_CONV_ID", "leader_conv_id"),
    ("UEFN_DUCKY_PROJECT_ROOT", "project_root"),
    ("UEFN_VSCODE_WORKSPACE_FOLDERS", "workspace_folders"),
    ("DUCKY_AGENT_HOST_PIPE", "host_pipe"),
    ("DUCKY_AGENT_HOST_KEY", "host_key"),
];

pub fn identity_from_env() -> Value {
    let mut out = serde_json::Map::new();
    for (env, key) in IDENTITY_ENV {
        if let Some(v) = std::env::var(env).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty()) {
            out.insert((*key).into(), Value::String(v));
        }
    }
    Value::Object(out)
}

/// `shared_mcp.state_path`'s file name for this process.
pub fn state_name() -> String {
    match std::env::var(SLOT_ENV).map(|s| s.trim().to_string()) {
        Ok(slot) if !slot.is_empty() && slot.bytes().all(|b| b.is_ascii_digit()) => format!("shared_mcp-h{slot}.json"),
        _ => "shared_mcp.json".into(),
    }
}

pub async fn read_frame(r: &mut (impl AsyncRead + Unpin)) -> io::Result<Value> {
    read_frame_within(r, MAX_FRAME).await
}

/// [`read_frame`] on a channel whose frames may hold `max` bytes (the app's own: [`super::frames`]).
pub async fn read_frame_within(r: &mut (impl AsyncRead + Unpin), max: usize) -> io::Result<Value> {
    let mut head = [0u8; 4];
    r.read_exact(&mut head).await?;
    let n = u32::from_be_bytes(head) as usize;
    if n > max {
        return Err(io::Error::other("frame too large"));
    }
    let mut raw = vec![0u8; n];
    r.read_exact(&mut raw).await?;
    let value: Value = serde_json::from_slice(&raw).map_err(io::Error::other)?;
    if !value.is_object() {
        return Err(io::Error::other("frame must be an object"));
    }
    Ok(value)
}

/// `payload` with its length in front; its size when that is more than `max`, which the other
/// side would answer by closing the link for every call on it.
pub fn frame_bytes(payload: &Value, max: usize) -> Result<Vec<u8>, usize> {
    let raw = payload.to_string().into_bytes();
    let Some(head) = u32::try_from(raw.len()).ok().filter(|_| raw.len() <= max) else { return Err(raw.len()) };
    let mut out = Vec::with_capacity(raw.len() + 4);
    out.extend_from_slice(&head.to_be_bytes());
    out.extend_from_slice(&raw);
    Ok(out)
}

pub async fn write_frame(w: &mut (impl AsyncWrite + Unpin), payload: &Value) -> io::Result<()> {
    let raw = frame_bytes(payload, u32::MAX as usize).map_err(|_| io::Error::other("frame too large"))?;
    w.write_all(&raw).await
}

/// `bytes` as an agent reads it.
pub fn megabytes(bytes: usize) -> String {
    format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
}

/// The link went away before the call answered (the other side restarted or closed).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gone {
    /// The request never got there whole: sending it again runs it once.
    Unsent,
    /// It was sent and no answer came: it may have run.
    Cut,
}

pub struct Upstream {
    /// The biggest frame the other side takes.
    max: usize,
    /// The tool server's token: a new one is a restarted server, whose kept answers are stale.
    pub token: String,
    writer: tokio::sync::Mutex<OwnedWriteHalf>,
    pending: Mutex<HashMap<String, oneshot::Sender<Value>>>,
    /// Notifications Python sends on this link: progress, tools/list_changed.
    pub notes: broadcast::Sender<Value>,
    closed: AtomicBool,
}

fn id_key(id: &Value) -> String {
    id.to_string()
}

impl Upstream {
    /// Join the tool server named in `<data_dir>/<state_name()>` as `identity`.
    pub async fn connect(data_dir: &Path, identity: Value) -> io::Result<Arc<Upstream>> {
        let raw = tokio::fs::read_to_string(data_dir.join(state_name())).await?;
        let state: Value = serde_json::from_str(&raw).map_err(io::Error::other)?;
        let host = state["host"].as_str().unwrap_or("127.0.0.1").to_string();
        let port = state["port"].as_u64().filter(|p| *p > 0 && *p <= 65535).ok_or_else(|| io::Error::other("no tool server port"))?;
        let hello = json!({"op": "hello", "token": state["token"], "key": state.get("key").cloned().unwrap_or(json!({})), "identity": identity});
        Self::join(&host, port as u16, hello, MAX_FRAME).await
    }

    /// Join whoever takes `hello` (with its `token`) on `host:port`, over frames of up to `max`.
    pub async fn join(host: &str, port: u16, hello: Value, max: usize) -> io::Result<Arc<Upstream>> {
        let stream = TcpStream::connect((host, port)).await?;
        stream.set_nodelay(true)?;
        let (mut read, mut write) = stream.into_split();
        write_frame(&mut write, &hello).await?;
        let reply = tokio::time::timeout(std::time::Duration::from_secs(HELLO_TIMEOUT_S), read_frame(&mut read))
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "the tool server did not answer the hello"))??;
        if reply["op"] != "hello_ok" {
            return Err(io::Error::other(format!("the tool server refused this agent ({})", reply["reason"].as_str().unwrap_or("no reason"))));
        }
        let (notes, _) = broadcast::channel(64);
        let token = hello["token"].as_str().unwrap_or_default().to_string();
        let up = Arc::new(Upstream { max, token, writer: tokio::sync::Mutex::new(write), pending: Mutex::new(HashMap::new()), notes, closed: AtomicBool::new(false) });
        let pump = Arc::clone(&up);
        tokio::spawn(async move {
            while let Ok(frame) = read_frame_within(&mut read, max).await {
                if frame["op"] != "mcp" {
                    continue;
                }
                if frame.get("method").is_some_and(Value::is_string) && frame.get("id").is_none() {
                    let _ = pump.notes.send(frame);
                    continue;
                }
                let waiter = pump.pending.lock().unwrap_or_else(|e| e.into_inner()).remove(&id_key(&frame["id"]));
                if let Some(waiter) = waiter {
                    let _ = waiter.send(frame);
                }
            }
            // Gone: every waiter's sender drops, and each call hears it.
            pump.closed.store(true, Ordering::Relaxed);
            pump.pending.lock().unwrap_or_else(|e| e.into_inner()).clear();
        });
        Ok(up)
    }

    /// One JSON-RPC request; the answer frame (`result` or `error`) once the other side sends
    /// it. A request bigger than its frames answers with an error here, and never goes out.
    pub async fn request(&self, id: &Value, method: &str, params: &Value) -> Result<Value, Gone> {
        let frame = json!({"op": "mcp", "id": id, "method": method, "params": if params.is_object() { params.clone() } else { json!({}) }});
        let raw = match frame_bytes(&frame, self.max) {
            Ok(raw) => raw,
            Err(size) => {
                let why = format!("This request is {}, more than the {} Ducky takes at once, so it did not run. Send less.", megabytes(size), megabytes(self.max));
                return Ok(json!({"op": "mcp", "jsonrpc": "2.0", "id": id, "error": {"code": -32000, "message": why}}));
            }
        };
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap_or_else(|e| e.into_inner()).insert(id_key(id), tx);
        // Closed already: the pump cleared its waiters before this one came, and would never
        // clear it (the first write to a closed socket still succeeds).
        if self.is_closed() || self.writer.lock().await.write_all(&raw).await.is_err() {
            self.forget(id);
            return Err(Gone::Unsent);
        }
        rx.await.map_err(|_| Gone::Cut)
    }

    /// The agent gave up on a call (`notifications/cancelled`): Python cancels it.
    pub async fn cancel(&self, id: &Value) {
        let _ = write_frame(&mut *self.writer.lock().await, &json!({"op": "cancel", "id": id})).await;
    }

    /// Stop waiting for a call this side gave up on.
    pub fn forget(&self, id: &Value) {
        self.pending.lock().unwrap_or_else(|e| e.into_inner()).remove(&id_key(id));
    }

    /// A call on this link still waits for its answer.
    pub fn busy(&self) -> bool {
        !self.pending.lock().unwrap_or_else(|e| e.into_inner()).is_empty()
    }

    /// The tool server closed this link.
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Relaxed)
    }

    pub async fn bye(&self) {
        let _ = write_frame(&mut *self.writer.lock().await, &json!({"op": "bye"})).await;
    }
}

// ── starting the shared tool server from the app (`shared_mcp.start_daemon_from_app`) ──────

/// A tool server the app just started needs this long to import and write its state.
const SPAWN_HOLD: std::time::Duration = std::time::Duration::from_secs(45);
/// When this app last started one (held so a burst of adapters starts one, not several).
static SPAWNED: Mutex<Option<std::time::Instant>> = Mutex::new(None);

/// `_daemon_answers`: the tool server `data_dir`'s state file names takes a hello. A file
/// left by a server that died with the last app (an old port) does not.
pub async fn answers(data_dir: &Path) -> bool {
    match tokio::time::timeout(std::time::Duration::from_secs(3), Upstream::connect(data_dir, json!({}))).await {
        Ok(Ok(up)) => {
            up.bye().await;
            true
        }
        _ => false,
    }
}

/// `start_daemon_from_app`: start the shared tool server as this app's child, never an agent's,
/// unless the one the state file names answers. Its own start writes a new state file over a
/// stale one. Called at start-up and by `POST /__panel_shared_mcp` (an adapter that found none),
/// so tools come back after a restart without a new chat (S9.23).
pub async fn start_daemon(settings: &Map<String, Value>, data_dir: &Path) -> Value {
    if crate::agent::cli::shared::in_agent_host() {
        return json!({"ok": false, "error": "an agent host serves its agents' tools itself"});
    }
    if !crate::mcp::ide::shared_mcp(settings) {
        return json!({"ok": false, "error": "shared MCP is off"});
    }
    if answers(data_dir).await {
        return json!({"ok": true, "started": false});
    }
    {
        let mut at = SPAWNED.lock().unwrap_or_else(|e| e.into_inner());
        if at.is_some_and(|t| t.elapsed() < SPAWN_HOLD) {
            return json!({"ok": true, "started": false, "starting": true});
        }
        *at = Some(std::time::Instant::now());
    }
    let started = bridge_exe().ok_or_else(|| "no UEFN-Ducky-Bridge beside Ducky".to_string()).and_then(|exe| spawn_daemon(&exe, settings));
    match started {
        Ok(()) => json!({"ok": true, "started": true}),
        Err(error) => {
            *SPAWNED.lock().unwrap_or_else(|e| e.into_inner()) = None;
            json!({"ok": false, "error": error})
        }
    }
}

/// The Bridge beside this EXE (`UEFN-Ducky-Bridge`), or in its `host` folder.
fn bridge_exe() -> Option<std::path::PathBuf> {
    let name = format!("UEFN-Ducky-Bridge{}", std::env::consts::EXE_SUFFIX);
    let here = std::env::current_exe().ok()?;
    let dir = here.parent()?;
    [dir.join(&name), dir.join("host").join(&name)].into_iter().find(|p| p.is_file())
}

/// `bridge --port <listener> --shared-daemon`, detached and windowless, with the server
/// block's env and no agent identity (`DUCKY_*`) or PyInstaller boot vars.
fn daemon_command(exe: &Path, settings: &Map<String, Value>) -> std::process::Command {
    let block = crate::mcp::ide::server_block(settings, &exe.to_string_lossy());
    let mut cmd = std::process::Command::new(exe);
    cmd.args(block["args"].as_array().into_iter().flatten().filter_map(Value::as_str).filter(|a| *a != "--adapter"));
    cmd.arg("--shared-daemon");
    for (key, _) in std::env::vars_os() {
        let k = key.to_string_lossy();
        if k.starts_with("DUCKY_") || k.starts_with("_PYI_") || k == "_MEIPASS2" {
            cmd.env_remove(&key);
        }
    }
    for (key, value) in block["env"].as_object().into_iter().flatten() {
        cmd.env(key, value.as_str().unwrap_or_default());
    }
    cmd.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
    cmd
}

fn spawn_daemon(exe: &Path, settings: &Map<String, Value>) -> Result<(), String> {
    let mut cmd = daemon_command(exe, settings);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW; out of this job first.
        for extra in [0x0100_0000u32, 0] {
            if cmd.creation_flags(0x8 | 0x200 | 0x0800_0000 | extra).spawn().is_ok() {
                return Ok(());
            }
        }
        Err(format!("could not start {}", exe.display()))
    }
    #[cfg(not(windows))]
    cmd.spawn().map(drop).map_err(|e| format!("could not start {}: {e}", exe.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(label: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("ducky-shared-mcp-{label}-{}", crate::api::uuid4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[tokio::test]
    async fn a_state_file_with_a_dead_port_does_not_answer() {
        let dir = dir("dead");
        assert!(!answers(&dir).await, "no state file");
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        // The listener is gone: the port the last app's server held answers nobody.
        std::fs::write(dir.join(state_name()), json!({"port": port, "token": "old"}).to_string()).unwrap();
        assert!(!answers(&dir).await, "a stale port reads as no server");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn off_or_no_bridge_starts_nothing_and_says_why() {
        let dir = dir("off");
        if std::env::var_os("UEFN_DUCKY_SHARED_MCP").is_none() && !crate::agent::cli::shared::in_agent_host() {
            assert_eq!(start_daemon(&Map::new(), &dir).await, json!({"ok": false, "error": "shared MCP is off"}));
            // On, with no Bridge beside the test binary: a reason, and the hold is let go.
            let on = Map::from_iter([("shared_mcp".to_string(), json!(true))]);
            if bridge_exe().is_none() {
                let out = start_daemon(&on, &dir).await;
                assert_eq!((&out["ok"], &out["error"]), (&json!(false), &json!("no UEFN-Ducky-Bridge beside Ducky")), "{out}");
                assert!(SPAWNED.lock().unwrap().is_none(), "a failed start holds nothing");
            }
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_daemon_runs_the_bridge_as_the_shared_server_without_an_agent_identity() {
        let on = Map::from_iter([("shared_mcp".to_string(), json!(true))]);
        let cmd = daemon_command(Path::new("C:/Ducky/UEFN-Ducky-Bridge.exe"), &on);
        let args: Vec<String> = cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        assert_eq!(args.first().map(String::as_str), Some("bridge"));
        assert_eq!(args.last().map(String::as_str), Some("--shared-daemon"));
        assert!(!args.iter().any(|a| a == "--adapter"), "{args:?}");
        assert!(cmd.get_envs().any(|(k, _)| k == "UEFN_DUCKY_PORT"));
    }
}
