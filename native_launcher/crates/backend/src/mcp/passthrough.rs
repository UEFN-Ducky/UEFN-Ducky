//! One agent's link to the Python tool server (`backend/bridge/shared_mcp.py`): the same
//! length-prefixed JSON frames on 127.0.0.1 its stdio adapter speaks
//! (`frontend/shared_mcp_adapter.py`). Each agent gets its own link, so its identity (chat,
//! lane, project) reaches Python with the hello, and one agent's hung call holds no other.

use std::collections::HashMap;
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};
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
    let mut head = [0u8; 4];
    r.read_exact(&mut head).await?;
    let n = u32::from_be_bytes(head) as usize;
    if n > MAX_FRAME {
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

pub async fn write_frame(w: &mut (impl AsyncWrite + Unpin), payload: &Value) -> io::Result<()> {
    let raw = serde_json::to_vec(payload).map_err(io::Error::other)?;
    let mut out = Vec::with_capacity(raw.len() + 4);
    out.extend_from_slice(&(raw.len() as u32).to_be_bytes());
    out.extend_from_slice(&raw);
    w.write_all(&out).await
}

/// The link went away before the call answered (Python restarted or closed).
#[derive(Debug)]
pub struct Gone;

pub struct Upstream {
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
        let stream = TcpStream::connect((host.as_str(), port as u16)).await?;
        stream.set_nodelay(true)?;
        let (mut read, mut write) = stream.into_split();
        let hello = json!({"op": "hello", "token": state["token"], "key": state.get("key").cloned().unwrap_or(json!({})), "identity": identity});
        write_frame(&mut write, &hello).await?;
        let reply = tokio::time::timeout(std::time::Duration::from_secs(HELLO_TIMEOUT_S), read_frame(&mut read))
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "the tool server did not answer the hello"))??;
        if reply["op"] != "hello_ok" {
            return Err(io::Error::other(format!("the tool server refused this agent ({})", reply["reason"].as_str().unwrap_or("no reason"))));
        }
        let (notes, _) = broadcast::channel(64);
        let token = state["token"].as_str().unwrap_or_default().to_string();
        let up = Arc::new(Upstream { token, writer: tokio::sync::Mutex::new(write), pending: Mutex::new(HashMap::new()), notes, closed: AtomicBool::new(false) });
        let pump = Arc::clone(&up);
        tokio::spawn(async move {
            while let Ok(frame) = read_frame(&mut read).await {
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

    /// One JSON-RPC request; the answer frame (`result` or `error`) once Python sends it.
    pub async fn request(&self, id: &Value, method: &str, params: &Value) -> Result<Value, Gone> {
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap_or_else(|e| e.into_inner()).insert(id_key(id), tx);
        let frame = json!({"op": "mcp", "id": id, "method": method, "params": if params.is_object() { params.clone() } else { json!({}) }});
        if write_frame(&mut *self.writer.lock().await, &frame).await.is_err() {
            self.pending.lock().unwrap_or_else(|e| e.into_inner()).remove(&id_key(id));
            return Err(Gone);
        }
        rx.await.map_err(|_| Gone)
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
