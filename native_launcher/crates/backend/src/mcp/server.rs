//! The MCP server agents connect to: stdio ([`serve_stdio`]) and streamable HTTP
//! (`POST /mcp`, [`router`]). No tool runs here yet: every call passes through to the
//! Python tool server ([`super::passthrough`]), which still applies each chat's mode,
//! plan and lane gates, its deadlines and its usage counts.
//!
//! What makes a start fast: `initialize` and `tools/list` are answered from the tool
//! server's last answers, and the list is asked again beside the agent's turn; a new
//! revision replaces the kept one (and a stdio agent hears `tools/list_changed`), as the
//! stdio adapter does with its kept catalog. The list is Python's own lean list
//! (`plugin_gate.lean_tool_list` + `lean_schema`), byte for byte.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
use tokio::sync::mpsc;

use super::limits;
use super::passthrough::{identity_from_env, Upstream};

/// The adapter's words for a call the tool server dropped (`_RESTARTED`, `_DOWN`).
pub const RESTARTED: &str = "Ducky's tool server restarted while this call was running, so it may not have finished. \
                             Check whether it took effect, then call it again if needed.";
pub const DOWN: &str = "UEFN Ducky is not running or is restarting, so this did not run. Its tools come back by \
                        themselves once Ducky is up: try again in a minute.";
const SESSION_HEADER: &str = "mcp-session-id";
/// A JSON object of identity fields (`IDENTITY_ENV`'s keys) for an HTTP agent.
const IDENTITY_HEADER: &str = "x-ducky-identity";

/// The tool server's last `initialize` and `tools/list` answers, for the token that gave them.
#[derive(Default)]
struct Kept {
    token: String,
    init: Option<Value>,
    tools: Option<Value>,
}

static KEPT: LazyLock<Mutex<Kept>> = LazyLock::new(Mutex::default);
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

fn kept<T>(token: &str, f: impl FnOnce(&mut Kept) -> T) -> T {
    let mut kept = KEPT.lock().unwrap_or_else(|e| e.into_inner());
    if kept.token != token {
        *kept = Kept { token: token.to_string(), ..Kept::default() };
    }
    f(&mut kept)
}

fn revision(list: &Value) -> &str {
    list["_meta"]["revision"].as_str().unwrap_or_default()
}

/// One agent: its link to Python, and (stdio) where its notifications go.
pub struct Session {
    pub upstream: Arc<Upstream>,
    notify: Option<mpsc::UnboundedSender<Value>>,
}

impl Session {
    pub async fn open(identity: Value, notify: Option<mpsc::UnboundedSender<Value>>) -> std::io::Result<Arc<Session>> {
        let upstream = Upstream::connect(&crate::app_data_dir(), identity).await?;
        let session = Arc::new(Session { upstream, notify });
        let mut notes = session.upstream.notes.subscribe();
        let weak = Arc::downgrade(&session);
        tokio::spawn(async move {
            while let Ok(note) = notes.recv().await {
                let Some(session) = weak.upgrade() else { return };
                let method = note["method"].as_str().unwrap_or_default();
                if method == "notifications/tools/list_changed" {
                    kept(&session.upstream.token, |k| k.tools = None);
                }
                if let Some(out) = &session.notify {
                    let _ = out.send(json!({"jsonrpc": "2.0", "method": method, "params": note.get("params").cloned().unwrap_or(json!({}))}));
                }
            }
        });
        Ok(session)
    }

    /// The answer to one JSON-RPC message; None for a notification.
    pub async fn handle(self: &Arc<Self>, msg: Value) -> Option<Value> {
        let method = msg["method"].as_str().unwrap_or_default().to_string();
        let Some(id) = msg.get("id").filter(|id| !id.is_null()).cloned() else {
            if method == "notifications/cancelled" {
                self.upstream.cancel(&msg["params"]["requestId"]).await;
            }
            return None;
        };
        let params = msg.get("params").cloned().unwrap_or(json!({}));
        let token = self.upstream.token.clone();
        let answer = match method.as_str() {
            "initialize" => match kept(&token, |k| k.init.clone()) {
                Some(mut init) => {
                    if let Some(protocol) = params["protocolVersion"].as_str().filter(|p| !p.is_empty()) {
                        init["protocolVersion"] = json!(protocol); // the tool server echoes each client's own
                    }
                    Ok(init)
                }
                None => self.forward(&id, &method, &params, |init| kept(&token, |k| k.init = Some(init.clone()))).await,
            },
            "tools/list" => match kept(&token, |k| k.tools.clone()) {
                Some(list) => {
                    self.recheck_list(revision(&list).to_string());
                    Ok(list)
                }
                None => self.forward(&id, &method, &params, |list| kept(&token, |k| k.tools = Some(list.clone()))).await,
            },
            "tools/call" => Ok(self.call(&id, &params).await),
            _ => self.forward(&id, &method, &params, |_| ()).await,
        };
        Some(match answer {
            Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
            Err(error) => json!({"jsonrpc": "2.0", "id": id, "error": error}),
        })
    }

    async fn forward(&self, id: &Value, method: &str, params: &Value, keep: impl FnOnce(&Value)) -> Result<Value, Value> {
        let frame = self.upstream.request(id, method, params).await.map_err(|_| json!({"code": -32000, "message": DOWN}))?;
        if let Some(error) = frame.get("error").filter(|e| !e.is_null()) {
            return Err(error.clone());
        }
        let result = frame.get("result").cloned().filter(|r| !r.is_null()).unwrap_or(json!({}));
        keep(&result);
        Ok(result)
    }

    /// A kept list was served: ask for the live one beside the turn.
    fn recheck_list(self: &Arc<Self>, served: String) {
        let session = Arc::clone(self);
        tokio::spawn(async move {
            let id = json!(format!("ducky-rs-catalog-{}", NEXT_ID.fetch_add(1, Ordering::Relaxed)));
            let Ok(frame) = session.upstream.request(&id, "tools/list", &json!({})).await else { return };
            let Some(live) = frame.get("result").filter(|r| r["tools"].is_array()) else { return };
            if revision(live) != served {
                kept(&session.upstream.token, |k| k.tools = Some(live.clone()));
                if let Some(out) = &session.notify {
                    let _ = out.send(json!({"jsonrpc": "2.0", "method": "notifications/tools/list_changed"}));
                }
            }
        });
    }

    async fn call(&self, id: &Value, params: &Value) -> Value {
        let name = params["name"].as_str().unwrap_or_default();
        let arguments = params.get("arguments").cloned().unwrap_or(json!({}));
        let inner = limits::inner_name(name, &arguments).to_string();
        let work = self.upstream.request(id, "tools/call", params);
        let frame = match limits::call_limit(name, &inner, false) {
            Some(limit) => match tokio::time::timeout(Duration::from_secs_f64(limit + limits::BACKSTOP_S), work).await {
                Ok(frame) => frame,
                Err(_) => {
                    // Python never answered at its own deadline: stop waiting, as it would.
                    self.upstream.forget(id);
                    return refusal(&limits::timed_out_message(&inner, limit));
                }
            },
            None => work.await,
        };
        match frame {
            Err(_) => refusal(RESTARTED),
            Ok(frame) => match frame.get("error").filter(|e| !e.is_null()) {
                Some(error) => refusal(error["message"].as_str().unwrap_or("the tool server refused this call")),
                None => frame.get("result").cloned().unwrap_or(json!({})),
            },
        }
    }
}

fn refusal(text: &str) -> Value {
    json!({"content": [{"type": "text", "text": text}], "isError": true})
}

/// Serve one agent on this process's stdin/stdout until stdin closes.
pub async fn serve_stdio() -> std::io::Result<()> {
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Value>();
    let session = Session::open(identity_from_env(), Some(out_tx.clone())).await?;
    let writer = tokio::spawn(async move {
        let mut stdout = tokio::io::stdout();
        while let Some(msg) = out_rx.recv().await {
            let mut line = msg.to_string().into_bytes();
            line.push(b'\n');
            if stdout.write_all(&line).await.is_err() || stdout.flush().await.is_err() {
                return;
            }
        }
    });
    let mut lines = tokio::io::BufReader::new(tokio::io::stdin()).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let Ok(msg) = serde_json::from_str::<Value>(line.trim()) else { continue };
        if !msg.is_object() {
            continue;
        }
        let (session, out) = (Arc::clone(&session), out_tx.clone());
        tokio::spawn(async move {
            if let Some(answer) = session.handle(msg).await {
                let _ = out.send(answer);
            }
        });
    }
    session.upstream.bye().await;
    drop(out_tx);
    drop(session);
    writer.abort();
    Ok(())
}

type Sessions = Mutex<HashMap<String, Arc<Session>>>;

/// `POST /mcp` (and `DELETE /mcp` to end a session). Calls run as long as their tool:
/// merge this outside the no-freeze guard, as the build and sign-in routes are.
pub fn router() -> Router {
    let sessions: Arc<Sessions> = Arc::default();
    Router::new().route("/mcp", post(post_mcp).delete(delete_mcp)).with_state(sessions)
}

fn session_id(headers: &HeaderMap) -> String {
    headers.get(SESSION_HEADER).and_then(|v| v.to_str().ok()).unwrap_or_default().to_string()
}

async fn post_mcp(State(sessions): State<Arc<Sessions>>, headers: HeaderMap, body: Bytes) -> Response {
    let Ok(msg) = serde_json::from_slice::<Value>(&body) else {
        return (StatusCode::BAD_REQUEST, Json(json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32700, "message": "Parse error"}}))).into_response();
    };
    let sid = session_id(&headers);
    let found = {
        let mut sessions = sessions.lock().unwrap_or_else(|e| e.into_inner());
        // A session whose tool server went away is ended: the client hears 404 and
        // initializes again, which joins the server that replaced it.
        sessions.retain(|_, session| !session.upstream.is_closed());
        sessions.get(&sid).cloned()
    };
    let (session, new_sid) = match found {
        Some(session) => (session, None),
        None if msg["method"] == "initialize" => {
            let identity = headers
                .get(IDENTITY_HEADER)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| serde_json::from_str::<Value>(v).ok())
                .filter(Value::is_object)
                .unwrap_or_else(identity_from_env);
            match Session::open(identity, None).await {
                Ok(session) => {
                    let sid = crate::api::uuid4();
                    sessions.lock().unwrap_or_else(|e| e.into_inner()).insert(sid.clone(), Arc::clone(&session));
                    (session, Some(sid))
                }
                Err(_) => return Json(json!({"jsonrpc": "2.0", "id": msg["id"], "error": {"code": -32000, "message": DOWN}})).into_response(),
            }
        }
        None => return (StatusCode::NOT_FOUND, Json(json!({"jsonrpc": "2.0", "id": msg["id"], "error": {"code": -32001, "message": "Session not found"}}))).into_response(),
    };
    let Some(answer) = session.handle(msg).await else {
        return StatusCode::ACCEPTED.into_response();
    };
    let mut response = Json(answer).into_response();
    if let Some(value) = new_sid.and_then(|sid| HeaderValue::from_str(&sid).ok()) {
        response.headers_mut().insert(SESSION_HEADER, value);
    }
    response
}

async fn delete_mcp(State(sessions): State<Arc<Sessions>>, headers: HeaderMap) -> StatusCode {
    let gone = sessions.lock().unwrap_or_else(|e| e.into_inner()).remove(&session_id(&headers));
    match gone {
        Some(session) => {
            session.upstream.bye().await;
            StatusCode::OK
        }
        None => StatusCode::NOT_FOUND,
    }
}
