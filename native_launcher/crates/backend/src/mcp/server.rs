//! The MCP server agents connect to: stdio ([`serve_stdio`]) and streamable HTTP
//! (`POST /mcp`, [`router`]). A tool in the Rust table (`crate::tools::run`) runs here,
//! behind the gates Python puts around it ([`super::gates`]); every other call passes
//! through to the Python tool server ([`super::passthrough`]), which applies its own.
//! Only the app's process has what the gates read (the chats, the question broker), so a
//! stdio agent's process relays to the app once the app has [`publish`]ed where it listens,
//! and passes everything through to Python while it has not. The relay speaks the app's own
//! channel ([`super::frames`]), not HTTP: an antivirus rewrites web traffic between programs
//! on this PC.
//!
//! What makes a start fast: `initialize` and `tools/list` are answered from the tool
//! server's last answers, and the list is asked again beside the agent's turn; a new
//! revision replaces the kept one (and a stdio agent hears `tools/list_changed`), as the
//! stdio adapter does with its kept catalog. In the app's process the list is built here
//! ([`super::plugin_gate::tools_list`]); a stdio process alone passes Python's through.
//!
//! An agent can also reach `/mcp/<run>` straight, with no relay process: [`open_run`] gives
//! the run its own bearer token, and the token carries the run's identity (the relay's
//! arguments carry it today).

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
use tokio::sync::mpsc;

use super::passthrough::{identity_from_env, Gone, Upstream};
use super::{frames, gates, limits};
use crate::api::Api;

/// The adapter's words for a call the tool server dropped (`_RESTARTED`, `_DOWN`).
pub const RESTARTED: &str = "Ducky's tool server restarted while this call was running, so it may not have finished. \
                             Check whether it took effect, then call it again if needed.";
pub const DOWN: &str = "UEFN Ducky is not running or is restarting, so this did not run. Its tools come back by \
                        themselves once Ducky is up: try again in a minute.";
/// A call whose answer came but can't be read. Not [`DOWN`]: restarting Ducky changes nothing.
pub const DAMAGED: &str = "The answer to this call arrived damaged. An antivirus that scans local traffic (AVG, Avast) can cause this. \
                           The call may have run: check before you call it again.";
const SESSION_HEADER: &str = "mcp-session-id";
/// A JSON object of identity fields (`IDENTITY_ENV`'s keys) for an HTTP agent.
const IDENTITY_HEADER: &str = "x-ducky-identity";
/// The secret a relay shows the app's `/mcp`: any local process could reach the port.
const TOKEN_HEADER: &str = "x-ducky-mcp-token";
/// On the connection a run's quick helpers have for themselves (the `anthropic` plugin's
/// `quick_helper.MARK`): it only reads, and nothing meant for the chat's agent goes into its answers.
const HELPER_HEADER: &str = "x-ducky-helper";
/// Where the app says it listens: `{"url", "token", "pid", "frames"}` in the data folder.
/// `url` is its `/mcp`, `frames` the port of its own channel (none in an older app's file).
pub const PUBLISHED: &str = "rust_mcp.json";
/// An HTTP session ends only on `DELETE /mcp`, which an agent that is killed or crashes never
/// sends: its link to the tool server stayed open for the app's whole run (Dec 8 2026: 175
/// after three hours, and the PC ran out of ports, `ERR_ADDRESS_IN_USE`). A link this idle
/// says `bye` when the next agent starts; its session joins again on its next call.
const LINK_IDLE: Duration = Duration::from_secs(600);

/// The token `/mcp` asks for, once [`publish`]ed.
static TOKEN: Mutex<String> = Mutex::new(String::new());
/// Run id -> (its bearer token, its identity, when opened) for `/mcp/<run>`.
static RUNS: LazyLock<Mutex<HashMap<String, (String, Value, Instant)>>> = LazyLock::new(Mutex::default);
/// Runs kept before the ones older than [`RUN_KEEP`] are let go.
const RUNS_MAX: usize = 256;
const RUN_KEEP: Duration = Duration::from_secs(24 * 3600);

/// A run's own `/mcp/<run>`: `(run, token)`. The agent sends `Authorization: Bearer <token>`;
/// its calls run as `identity` (`conv_id`, `run_id`, `agent_id`, ...).
pub fn open_run(identity: Value) -> (String, String) {
    let run = format!("r-{}", crate::api::uuid4().replace('-', ""));
    let token = crate::api::uuid4();
    let mut runs = lock(&RUNS);
    make_room(&mut runs, RUNS_MAX);
    runs.insert(run.clone(), (token.clone(), identity, Instant::now()));
    (run, token)
}

/// Room for one more run in a table kept under `max`.
fn make_room(runs: &mut HashMap<String, (String, Value, Instant)>, max: usize) {
    if runs.len() < max {
        return;
    }
    // ponytail: a run nobody closed is dropped after a day; close_run per run ends it sooner.
    runs.retain(|_, (_, _, opened)| opened.elapsed() < RUN_KEEP);
    // A busy day opens more than that: the oldest go, so the table stays bounded.
    while runs.len() >= max {
        let Some(oldest) = runs.iter().min_by_key(|(_, (_, _, opened))| *opened).map(|(id, _)| id.clone()) else { break };
        runs.remove(&oldest);
    }
}

/// `/mcp` is served and published in this process.
fn serving() -> bool {
    !lock(&TOKEN).is_empty()
}

/// Something on this PC damages this app's web answers ([`web_answers`] saw it at the start).
static WEB_DAMAGED: AtomicBool = AtomicBool::new(false);

/// The address a run can be given to reach `/mcp/<run>` over HTTP itself; None while `/mcp` is
/// not served, or when its answers arrive damaged: the run keeps the relay, whose own channel
/// gets through.
pub fn http_origin() -> Option<&'static str> {
    crate::plugins::ORIGIN.get().map(String::as_str).filter(|_| serving() && !WEB_DAMAGED.load(Ordering::Relaxed))
}

/// How long the check at the start waits for one answer, and how often it asks.
const CHECK_WAIT: Duration = Duration::from_secs(3);
const CHECK_TRIES: usize = 5;

/// Whether an answer of this app's own `/mcp` (at `url`) arrives as it was sent: false is
/// damaged on the way. None says nothing either way: no answer in time (a slow PC is no
/// damage), nobody there, or another answer than the one asked for.
async fn web_answers(url: &str, token: &str, wait: Duration) -> Option<bool> {
    let client = reqwest::Client::builder().no_proxy().timeout(wait).build().ok()?;
    let unknown = |e: &reqwest::Error| e.is_timeout() || e.is_connect();
    // A run block for nobody: the smallest answer with a length and a body.
    let response = match client.post(format!("{url}/run")).header(TOKEN_HEADER, token).body("{}").send().await {
        Ok(response) => response,
        Err(e) => return (!unknown(&e)).then_some(false),
    };
    if response.status() != StatusCode::OK {
        return None;
    }
    match response.bytes().await {
        Ok(body) => Some(body == run_block(Value::Null).to_string()),
        Err(e) => (!unknown(&e)).then_some(false),
    }
}

/// Once per start, beside it: a damaged answer keeps every run of this app off HTTP.
async fn check_web_answers(url: String, token: String) {
    for _ in 0..CHECK_TRIES {
        match web_answers(&url, &token, CHECK_WAIT).await {
            Some(true) => return,
            Some(false) => {
                WEB_DAMAGED.store(true, Ordering::Relaxed);
                eprintln!("local web answers arrive damaged (an antivirus that scans local traffic, like AVG or Avast?): agents use Ducky's own channel");
                return;
            }
            None => tokio::time::sleep(Duration::from_millis(500)).await,
        }
    }
}

/// The run ended: its URL answers 401 from now on.
/// ponytail: its sessions stay until their links idle out (`LINK_IDLE`), as a killed agent's do.
pub fn close_run(run: &str) {
    lock(&RUNS).remove(run);
}

/// The identity of `run` when `headers` show its token.
fn run_identity(run: &str, headers: &HeaderMap) -> Option<Value> {
    let bearer = headers.get(axum::http::header::AUTHORIZATION)?.to_str().ok()?.strip_prefix("Bearer ")?.trim();
    let runs = lock(&RUNS);
    let (token, identity, _) = runs.get(run)?;
    (!bearer.is_empty() && same(bearer, token)).then(|| identity.clone())
}

/// Equal tokens, compared in constant time (as `api::router`'s secret).
fn same(given: &str, token: &str) -> bool {
    given.len() == token.len() && given.bytes().zip(token.bytes()).fold(0u8, |acc, (a, b)| acc | (a ^ b)) == 0
}

/// Only this PC: the peer (when the server knows it) and the Host the caller named, so a web
/// page that rebinds a name to 127.0.0.1 is refused too.
fn loopback(peer: Option<std::net::IpAddr>, host: Option<&str>) -> bool {
    let host = host.unwrap_or_default();
    let name = host.rsplit_once(':').filter(|(_, port)| port.chars().all(|c| c.is_ascii_digit())).map_or(host, |(name, _)| name);
    peer.is_none_or(|ip| ip.is_loopback()) && matches!(name, "127.0.0.1" | "localhost" | "[::1]")
}

/// `backend/server.py`'s `instructions`: the app's `initialize` when no Python tool server runs.
const INSTRUCTIONS: &str = "UEFN Ducky — tools for UEFN (Unreal Editor for Fortnite), project files and the Ducky app.\n\
     Store-plugin tools (blender_*, discord_*, …) and nested servers ({prefix}__*) are not listed:\n\
     find them with ducky_get_tools and run them with ducky_call_tool(name, arguments).\n\
     Desktop-plugin tools do not need the UEFN listener.\n\
     Keep responses compact (pretty=false) and page big lists (offset/limit/fields).\n\
     Not sure which tool fits? skill_search, or ducky_get_tools.";

/// Backend startup's one call: agents' MCP is served from this process from now on. Each
/// `Ducky-Backend mcp` an agent starts relays to this `/mcp`, whose `tools/list` is the Rust
/// registry (the built-in tools, the `uefn` plugin's, the plugin hosts') and whose calls run
/// in the Rust table or on the plugin host's sidecar; only a tool neither has passes
/// through to Python's tool server, while one runs.
pub async fn start(origin: &str, api: &Arc<Api>) -> std::io::Result<()> {
    publish(origin, api).await?;
    let token = lock(&TOKEN).clone();
    tokio::spawn(check_web_answers(format!("{}/mcp", origin.trim_end_matches('/')), token));
    Ok(())
}

/// The app serves `/mcp` at `origin` (`http://127.0.0.1:<port>`) and its own channel on a port
/// of its own: stdio agents relay to it. From then on both answer only a caller with the token
/// written beside them.
pub async fn publish(origin: &str, api: &Arc<Api>) -> std::io::Result<()> {
    let token = crate::api::uuid4();
    *TOKEN.lock().unwrap_or_else(|e| e.into_inner()) = token.clone();
    let mut state = json!({"url": format!("{}/mcp", origin.trim_end_matches('/')), "token": token, "pid": std::process::id()});
    match frames::listen(known, link_sessions(Arc::clone(api)), frames::MAX).await {
        Ok((port, _held)) => state["frames"] = json!(port), // it listens as long as the app runs
        Err(why) => eprintln!("agents' own channel is not open, they use HTTP: {why}"),
    }
    let dir = crate::app_data_dir();
    tokio::fs::create_dir_all(&dir).await?;
    let temp = dir.join(format!("{PUBLISHED}.{}.tmp", std::process::id()));
    tokio::fs::write(&temp, state.to_string()).await?;
    tokio::fs::rename(&temp, dir.join(PUBLISHED)).await
}

/// A backend that never publishes (the parity tests) still keeps `/mcp` closed: its own token,
/// made once in memory and never written; its parent reads it from the hello line.
pub fn unpublished_token() -> String {
    let mut token = TOKEN.lock().unwrap_or_else(|e| e.into_inner());
    if token.is_empty() {
        *token = crate::api::uuid4();
    }
    token.clone()
}

/// `given` is the published token. Before [`publish`] there is none, and nobody is let in.
fn known(given: &str) -> bool {
    let token = lock(&TOKEN).clone();
    !token.is_empty() && same(given, &token)
}

/// The caller sent the published token.
fn allowed(headers: &HeaderMap) -> bool {
    headers.get(TOKEN_HEADER).and_then(|v| v.to_str().ok()).is_some_and(known)
}

/// A session on the app for each link of its own channel. It ends with the link, and so with
/// the relay's process: unlike an HTTP session it needs no idle limit ([`LINK_IDLE`]).
fn link_sessions(api: Arc<Api>) -> frames::Open {
    Arc::new(move |identity, notify| {
        let api = Arc::clone(&api);
        Box::pin(async move {
            let session = Session::open(identity, Some(notify), Some(api)).await.ok()?;
            let handle: frames::Handle = Arc::new(move |msg| {
                let session = Arc::clone(&session);
                Box::pin(async move { session.handle(msg).await })
            });
            Some(handle)
        })
    })
}

/// What a caller that isn't [`allowed`] hears: 503 while `/mcp` is not published yet (try
/// again), 403 for a wrong token.
fn refused() -> StatusCode {
    if lock(&TOKEN).is_empty() { StatusCode::SERVICE_UNAVAILABLE } else { StatusCode::FORBIDDEN }
}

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

/// One agent: its link to Python, and (stdio) where its notifications go. With the app's
/// `api` the Rust tools run here, and the link is optional (no Python tool server: the rest
/// is refused with [`DOWN`]); without it (a stdio process alone) every call passes through.
/// A link that is missing or went away is joined again on the next call that needs it, so
/// an agent outlives the tool server's restarts.
pub struct Session {
    upstream: Mutex<Option<Arc<Upstream>>>,
    data_dir: std::path::PathBuf,
    notify: Option<mpsc::UnboundedSender<Value>>,
    identity: Value,
    api: Option<Arc<Api>>,
    /// When a request last started or finished.
    used: Mutex<Instant>,
}

impl Session {
    pub async fn open(identity: Value, notify: Option<mpsc::UnboundedSender<Value>>, api: Option<Arc<Api>>) -> std::io::Result<Arc<Session>> {
        Self::open_in(crate::app_data_dir(), identity, notify, api).await
    }

    async fn open_in(data_dir: std::path::PathBuf, identity: Value, notify: Option<mpsc::UnboundedSender<Value>>, api: Option<Arc<Api>>) -> std::io::Result<Arc<Session>> {
        let upstream = if api.is_some() && gates::is_helper(&identity) {
            None // its reads run here; one that doesn't joins on its call (`link`)
        } else {
            match Upstream::connect(&data_dir, identity.clone()).await {
                Ok(upstream) => Some(upstream),
                Err(_) if api.is_some() => None,
                Err(e) => return Err(e),
            }
        };
        let session = Arc::new(Session { upstream: Mutex::new(None), data_dir, notify, identity, api, used: Mutex::new(Instant::now()) });
        if let Some(upstream) = upstream {
            session.adopt(upstream);
        }
        Ok(session)
    }

    /// The link as it is now, joining nothing.
    fn current(&self) -> Option<Arc<Upstream>> {
        self.upstream.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// The live link, joining the tool server again when there is none or it went away.
    /// ponytail: two calls racing a rejoin may both connect; the last kept wins, the other
    /// link closes once its one call is answered.
    async fn link(self: &Arc<Self>) -> Option<Arc<Upstream>> {
        if let Some(upstream) = self.current().filter(|u| !u.is_closed()) {
            return Some(upstream);
        }
        let upstream = Upstream::connect(&self.data_dir, self.identity.clone()).await.ok()?;
        self.adopt(Arc::clone(&upstream));
        Some(upstream)
    }

    /// Keep `upstream` as this session's link and pass its notifications on.
    fn adopt(self: &Arc<Self>, upstream: Arc<Upstream>) {
        let mut notes = upstream.notes.subscribe();
        *self.upstream.lock().unwrap_or_else(|e| e.into_inner()) = Some(upstream);
        let weak = Arc::downgrade(self);
        tokio::spawn(async move {
            while let Ok(note) = notes.recv().await {
                let Some(session) = weak.upgrade() else { return };
                let method = note["method"].as_str().unwrap_or_default();
                if method == "notifications/tools/list_changed" {
                    kept(&session.token(), |k| k.tools = None);
                }
                if let Some(out) = &session.notify {
                    let _ = out.send(json!({"jsonrpc": "2.0", "method": method, "params": note.get("params").cloned().unwrap_or(json!({}))}));
                }
            }
        });
    }

    fn touch(&self) {
        *lock(&self.used) = Instant::now();
    }

    /// This session's link, taken from it when nothing used it for [`LINK_IDLE`] and no call
    /// waits on it.
    fn idle_link(&self, now: Instant) -> Option<Arc<Upstream>> {
        if now.duration_since(*lock(&self.used)) < LINK_IDLE {
            return None;
        }
        let mut slot = lock(&self.upstream);
        if slot.as_ref().is_some_and(|u| u.busy()) {
            return None;
        }
        slot.take()
    }

    /// The tool server's token; empty with none.
    fn token(&self) -> String {
        self.current().map(|u| u.token.clone()).unwrap_or_default()
    }

    /// Tell the tool server this agent is done.
    pub async fn bye(&self) {
        let link = lock(&self.upstream).take();
        if let Some(upstream) = link {
            upstream.bye().await;
        }
    }

    /// The answer to one JSON-RPC message; None for a notification.
    pub async fn handle(self: &Arc<Self>, msg: Value) -> Option<Value> {
        let method = msg["method"].as_str().unwrap_or_default().to_string();
        let Some(id) = msg.get("id").filter(|id| !id.is_null()).cloned() else {
            if let ("notifications/cancelled", Some(upstream)) = (method.as_str(), self.current()) {
                upstream.cancel(&msg["params"]["requestId"]).await;
            }
            return None;
        };
        let params = msg.get("params").cloned().unwrap_or(json!({}));
        let token = self.token();
        let alone = self.current().is_none();
        let answer = match method.as_str() {
            "initialize" if alone => Ok(json!({
                "protocolVersion": params["protocolVersion"].as_str().filter(|p| !p.is_empty()).unwrap_or("2025-11-25"),
                "capabilities": {"tools": {"listChanged": true}},
                "serverInfo": {"name": "uefn-ducky", "version": env!("CARGO_PKG_VERSION")},
                "instructions": if gates::is_helper(&self.identity) { "" } else { INSTRUCTIONS },
            })),
            "ping" | "resources/list" | "prompts/list" if alone => Ok(match method.as_str() {
                "resources/list" => json!({"resources": []}),
                "prompts/list" => json!({"prompts": []}),
                _ => json!({}),
            }),
            "initialize" => match kept(&token, |k| k.init.clone()) {
                Some(mut init) => {
                    if let Some(protocol) = params["protocolVersion"].as_str().filter(|p| !p.is_empty()) {
                        init["protocolVersion"] = json!(protocol); // the tool server echoes each client's own
                    }
                    Ok(init)
                }
                None => self.forward(&id, &method, &params, |init| kept(&token, |k| k.init = Some(init.clone()))).await,
            },
            "tools/list" if self.api.is_some() => {
                let mut list = super::plugin_gate::tools_list(self.api.as_deref().expect("the app")).await;
                if let Some(tools) = list["tools"].as_array_mut().filter(|_| gates::is_helper(&self.identity)) {
                    tools.retain(|tool| tool["name"].as_str().is_some_and(|name| gates::helper_refusal(name).is_none()));
                }
                Ok(list)
            }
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

    async fn forward(self: &Arc<Self>, id: &Value, method: &str, params: &Value, keep: impl FnOnce(&Value)) -> Result<Value, Value> {
        let down = || json!({"code": -32000, "message": DOWN});
        let upstream = self.link().await.ok_or_else(down)?;
        let frame = upstream.request(id, method, params).await.map_err(|_| down())?;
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
            let Some(upstream) = session.current() else { return };
            let id = json!(format!("ducky-rs-catalog-{}", NEXT_ID.fetch_add(1, Ordering::Relaxed)));
            let Ok(frame) = upstream.request(&id, "tools/list", &json!({})).await else { return };
            let Some(live) = frame.get("result").filter(|r| r["tools"].is_array()) else { return };
            if revision(live) != served {
                kept(&upstream.token, |k| k.tools = Some(live.clone()));
                if let Some(out) = &session.notify {
                    let _ = out.send(json!({"jsonrpc": "2.0", "method": "notifications/tools/list_changed"}));
                }
            }
        });
    }

    async fn call(self: &Arc<Self>, id: &Value, params: &Value) -> Value {
        let name = params["name"].as_str().unwrap_or_default();
        let arguments = params.get("arguments").cloned().unwrap_or(json!({}));
        if let Some(why) = gates::is_helper(&self.identity).then_some(name).and_then(gates::helper_refusal) {
            return refusal(&why);
        }
        if let Some(api) = &self.api {
            if let Some(result) = self.call_here(api, name, &arguments).await {
                return result;
            }
            if let Some(result) = self.call_plugin(api, name, &arguments).await {
                return result;
            }
            // A nested server's tool that tools/list shows (`{server}__{tool}`), or a kept UEFN
            // listener command no tool covers: the tool server never knew the first and knows
            // the second only while it runs, so an agent that trusted the list got "Unknown
            // tool". Both run as ducky_call_tool runs them, behind its gates.
            let run = |wrapped: Value| async move { self.call_here(api, "ducky_call_tool", &wrapped).await };
            if let Some(result) = through_call_tool(name, &arguments, runs_through_call_tool, run).await {
                return result;
            }
        }
        let Some(upstream) = self.link().await else { return refusal(DOWN) };
        let inner = limits::inner_name(name, &arguments).to_string();
        let work = upstream.request(id, "tools/call", params);
        let frame = match limits::call_limit_of(name, &inner, &arguments) {
            Some(limit) => match tokio::time::timeout(Duration::from_secs_f64(limit + limits::BACKSTOP_S), work).await {
                Ok(frame) => frame,
                Err(_) => {
                    // Python never answered at its own deadline: stop waiting, as it would.
                    upstream.forget(id);
                    return refusal(&super::stall::timed_out_message(&inner, limit).await);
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

    /// A Rust table tool, gated as Python gates it; None = not one, so it passes through.
    async fn call_here(&self, api: &Api, name: &str, arguments: &Value) -> Option<Value> {
        // Claude Code's permission question in Ask or Plan mode: the mode answers it, ahead of
        // the gates, which refuse the prompt itself as no read.
        if let Some(answer) = gates::mode_answer(api, name, arguments, &self.identity).await {
            return Some(answer);
        }
        // The future only starts once awaited, past the gates. It asks the person before it takes
        // their screen or mouse.
        let work = crate::tools::panel::takeover::run(name, arguments, &self.identity)?;
        // `ducky_call_tool` judges the mode against the tool it runs (`dispatch`).
        let why = if name == "ducky_call_tool" { gates::before_with(api, name, &self.identity, |_| String::new()).await } else { gates::before(api, name, &self.identity).await };
        if let Some(why) = why {
            return Some(refusal(&why));
        }
        let started = Instant::now();
        let inner = limits::inner_name(name, arguments).to_string();
        let limit = limits::call_limit_of(name, &inner, arguments);
        let watched = crate::bridge::stuck_watch::watched(api, name, arguments, &self.identity, limit, work);
        let (mut result, timed_out, counted) = match gates::counting_inner(watched).await {
            (Some(result), counted) => (result, false, counted),
            (None, counted) => (refusal(&super::stall::timed_out_message(&inner, limit.unwrap_or_default()).await), true, counted),
        };
        // ducky_call_tool already counted the tool it ran: one call, one `tool.call` row.
        if !counted {
            gates::after(api, name, arguments, &self.identity, &result, started, timed_out).await;
        }
        gates::remind(&self.identity, started, &mut result);
        Some(gates::with_steer(api, &self.identity, result).await)
    }

    /// A tool a plugin host lists, on that host's sidecar, behind the same gates; None = no
    /// host lists it (or none runs), so it passes through.
    async fn call_plugin(&self, api: &Api, name: &str, arguments: &Value) -> Option<Value> {
        let pool = crate::plugins::pool()?;
        if !pool.for_tool(name).cached_tools().iter().any(|row| row["name"] == name) {
            return None;
        }
        if let Some(why) = gates::before(api, name, &self.identity).await {
            return Some(refusal(&why));
        }
        let started = Instant::now();
        let mut result = super::dispatch::plugin_call(name.to_string(), arguments.clone(), self.identity.clone()).await;
        gates::after(api, name, arguments, &self.identity, &result, started, false).await;
        gates::remind(&self.identity, started, &mut result);
        Some(gates::with_steer(api, &self.identity, result).await)
    }
}

/// A session nobody holds any more (a Ducky-model turn's tools, a stdio agent's direct
/// one) says `bye`: its link's reader keeps the socket open until the tool server closes it.
impl Drop for Session {
    fn drop(&mut self) {
        let link = lock(&self.upstream).take();
        if let (Some(link), Ok(rt)) = (link, tokio::runtime::Handle::try_current()) {
            rt.spawn(async move { link.bye().await });
        }
    }
}

fn refusal(text: &str) -> Value {
    json!({"content": [{"type": "text", "text": text}], "isError": true})
}

/// A call `known` says ducky_call_tool's path runs, handed to `run` as ducky_call_tool's
/// arguments; None leaves it to the tool server.
async fn through_call_tool<K, R>(name: &str, arguments: &Value, known: impl FnOnce(String) -> K, run: impl FnOnce(Value) -> R) -> Option<Value>
where
    K: std::future::Future<Output = bool>,
    R: std::future::Future<Output = Option<Value>>,
{
    if !known(name.to_string()).await {
        return None;
    }
    run(json!({"name": name, "arguments": arguments})).await
}

/// A nested server's tool, or a kept listener command. Only a name the kept command list
/// holds gathers the whole catalog, so a call the tool server serves waits on no server's
/// tool list.
async fn runs_through_call_tool(name: String) -> bool {
    if name.contains("__") {
        return super::dispatch::is_nested_tool(&name).await;
    }
    let kept = crate::bridge::dynamic_tools::kept_manifest().await.unwrap_or_default();
    kept.iter().any(|command| command["name"] == name.as_str()) && super::dispatch::is_listener_tool(&name).await
}

/// Where a running app listens ([`PUBLISHED`]).
#[derive(Clone)]
struct App {
    url: String,
    token: String,
    /// Its own channel's port; an older app has none.
    frames: Option<u16>,
}

/// The app published in `dir`, when its process is alive.
async fn published(dir: &std::path::Path) -> Option<App> {
    let raw = tokio::fs::read_to_string(dir.join(PUBLISHED)).await.ok()?;
    let state: Value = serde_json::from_str(&raw).ok()?;
    let pid = state["pid"].as_i64()?;
    let alive = tokio::task::spawn_blocking(move || crate::proc::table().contains_key(&pid)).await.unwrap_or(false);
    let (url, token) = (state["url"].as_str()?.to_string(), state["token"].as_str()?.to_string());
    let frames = state["frames"].as_u64().and_then(|port| u16::try_from(port).ok()).filter(|port| *port > 0);
    alive.then_some(App { url, token, frames })
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// The [`DOWN`] error for a request; None for a notification.
fn down(msg: &Value) -> Option<Value> {
    let id = msg.get("id").filter(|id| !id.is_null())?;
    Some(json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32000, "message": DOWN}}))
}

/// The app went away (closed port, new token, ended session): look it up again.
struct Lost;

/// One stdio agent's way to Ducky, chosen again for each message: the app while it is
/// published (its own channel, or an older app's `/mcp`), else the Python tool server. An app
/// that restarted is found again and joined with the agent's own `initialize`, so the agent
/// never needs restarting. The app's notifications reach the agent over its own channel only.
/// An older app whose web answers arrive damaged is passed over from then on.
struct Stdio {
    data_dir: std::path::PathBuf,
    client: reqwest::Client,
    /// The identity header: ASCII, so a path or ducky name outside it goes as JSON's `\uXXXX`.
    identity: String,
    notify: mpsc::UnboundedSender<Value>,
    app: Mutex<Option<App>>,
    /// The token of an app whose HTTP answers can't be read.
    unreadable: Mutex<String>,
    /// The link on the app's own channel.
    link: tokio::sync::Mutex<Option<Arc<Upstream>>>,
    sid: Mutex<String>,
    init: Mutex<Option<Value>>,
    direct: tokio::sync::Mutex<Option<Arc<Session>>>,
}

impl Stdio {
    fn new(data_dir: std::path::PathBuf, notify: mpsc::UnboundedSender<Value>) -> std::io::Result<Stdio> {
        let identity = identity_from_env()
            .to_string()
            .encode_utf16()
            .map(|unit| if unit < 0x80 { char::from(unit as u8).to_string() } else { format!("\\u{unit:04x}") })
            .collect();
        let client = reqwest::Client::builder().no_proxy().build().map_err(std::io::Error::other)?;
        Ok(Stdio { data_dir, client, identity, notify, app: Mutex::default(), unreadable: Mutex::default(), link: Default::default(), sid: Mutex::default(), init: Mutex::default(), direct: Default::default() })
    }

    async fn answer(&self, msg: Value) -> Option<Value> {
        if msg["method"] == "initialize" {
            *lock(&self.init) = Some(msg.clone());
        }
        for _ in 0..2 {
            let Some(app) = self.app().await else { break };
            let sent = match app.frames {
                Some(port) => self.framed(port, &app.token, &msg).await,
                None => self.post(&app.url, &app.token, &msg).await,
            };
            match sent {
                Ok(answer) => return answer,
                Err(Lost) => {
                    *lock(&self.app) = None;
                    lock(&self.sid).clear();
                }
            }
        }
        self.direct(msg).await
    }

    async fn app(&self) -> Option<App> {
        let kept = lock(&self.app).clone();
        if kept.is_some() {
            return kept;
        }
        let found = published(&self.data_dir).await.filter(|app| app.frames.is_some() || *lock(&self.unreadable) != app.token)?;
        *lock(&self.app) = Some(found.clone());
        Some(found)
    }

    /// `msg` over the app's own channel.
    async fn framed(&self, port: u16, token: &str, msg: &Value) -> Result<Option<Value>, Lost> {
        let method = msg["method"].as_str().unwrap_or_default();
        let Some(id) = msg.get("id").filter(|id| !id.is_null()) else {
            // The one notification a session acts on.
            if method == "notifications/cancelled" {
                let link = self.link.lock().await.clone();
                if let Some(link) = link {
                    link.cancel(&msg["params"]["requestId"]).await;
                }
            }
            return Ok(None);
        };
        let link = self.join(port, token, method).await.ok_or(Lost)?;
        match link.request(id, method, &msg["params"]).await {
            Ok(mut answer) => {
                if let Some(answer) = answer.as_object_mut() {
                    answer.remove("op");
                }
                Ok(Some(answer))
            }
            Err(Gone::Cut) => Self::cut_off(msg, RESTARTED),
            Err(Gone::Unsent) => Err(Lost),
        }
    }

    /// The live link to the app on `port`; a new one is joined with the agent's `initialize`
    /// first, unless that is the message (`method`) it is for.
    async fn join(&self, port: u16, token: &str, method: &str) -> Option<Arc<Upstream>> {
        let mut kept = self.link.lock().await;
        if let Some(link) = kept.as_ref().filter(|link| !link.is_closed() && link.token == token) {
            return Some(Arc::clone(link));
        }
        let hello = json!({"op": "hello", "token": token, "identity": identity_from_env()});
        let link = Upstream::join("127.0.0.1", port, hello, frames::MAX).await.ok()?;
        let (mut notes, notify) = (link.notes.subscribe(), self.notify.clone());
        tokio::spawn(async move {
            use tokio::sync::broadcast::error::RecvError;
            loop {
                match notes.recv().await {
                    Ok(mut note) => {
                        if let Some(note) = note.as_object_mut() {
                            note.remove("op");
                        }
                        let _ = notify.send(note);
                    }
                    Err(RecvError::Lagged(_)) => {}
                    Err(RecvError::Closed) => return,
                }
            }
        });
        let init = lock(&self.init).clone().filter(|_| method != "initialize");
        if let Some(init) = init {
            link.request(&json!("ducky-relay-join"), "initialize", &init["params"]).await.ok()?;
        }
        *kept = Some(Arc::clone(&link));
        Some(link)
    }

    /// `msg` on an older app's `/mcp`, joining it first with the agent's `initialize` when this is a new app.
    async fn post(&self, url: &str, token: &str, msg: &Value) -> Result<Option<Value>, Lost> {
        let init = lock(&self.init).clone().filter(|_| lock(&self.sid).is_empty() && msg["method"] != "initialize");
        if let Some(init) = init {
            self.send(url, token, &init).await?;
            self.send(url, token, &json!({"jsonrpc": "2.0", "method": "notifications/initialized"})).await?;
        }
        self.send(url, token, msg).await
    }

    async fn send(&self, url: &str, token: &str, msg: &Value) -> Result<Option<Value>, Lost> {
        let current = lock(&self.sid).clone();
        let mut request = self
            .client
            .post(url)
            .header(TOKEN_HEADER, token)
            .header(IDENTITY_HEADER, &self.identity)
            .header(axum::http::header::CONTENT_TYPE, "application/json")
            .body(msg.to_string());
        if !current.is_empty() {
            request = request.header(SESSION_HEADER, &current);
        }
        let response = match request.send().await {
            Ok(response) => response,
            Err(e) if e.is_connect() => return Err(Lost),
            Err(_) => return Self::cut_off(msg, RESTARTED),
        };
        // Refused before it ran: a wrong token, an ended session, an app that is still starting.
        if matches!(response.status(), StatusCode::FORBIDDEN | StatusCode::NOT_FOUND | StatusCode::SERVICE_UNAVAILABLE) {
            return Err(Lost);
        }
        if let Some(new) = response.headers().get(SESSION_HEADER).and_then(|v| v.to_str().ok()) {
            *lock(&self.sid) = new.to_string();
        }
        if response.status() == StatusCode::ACCEPTED {
            return Ok(None);
        }
        if let Some(answer) = response.bytes().await.ok().and_then(|body| serde_json::from_slice::<Value>(&body).ok()) {
            return Ok(Some(answer));
        }
        *lock(&self.unreadable) = token.to_string();
        *lock(&self.app) = None;
        lock(&self.sid).clear();
        Self::cut_off(msg, DAMAGED)
    }

    /// `msg` was sent and has no answer this side can read. Only a tool call matters then: it
    /// may have run, so it is never sent again and its agent hears `why`. The rest is asked again.
    fn cut_off(msg: &Value, why: &str) -> Result<Option<Value>, Lost> {
        match msg.get("id").filter(|id| !id.is_null()) {
            None => Ok(None),
            Some(id) if msg["method"] == "tools/call" => Ok(Some(json!({"jsonrpc": "2.0", "id": id, "result": refusal(why)}))),
            Some(_) => Err(Lost),
        }
    }

    /// No app: straight to the Python tool server, joined once it runs.
    async fn direct(&self, msg: Value) -> Option<Value> {
        let session = {
            let mut direct = self.direct.lock().await;
            if direct.is_none() {
                *direct = Session::open_in(self.data_dir.clone(), identity_from_env(), Some(self.notify.clone()), None).await.ok();
            }
            direct.clone()
        };
        match session {
            Some(session) => session.handle(msg).await,
            None => down(&msg),
        }
    }

    async fn close(&self) {
        let (app, sid) = (lock(&self.app).clone(), lock(&self.sid).clone());
        if let Some(link) = self.link.lock().await.take() {
            link.bye().await;
        }
        if let (Some(App { url, token, .. }), false) = (app, sid.is_empty()) {
            let _ = self.client.delete(&url).header(TOKEN_HEADER, &token).header(SESSION_HEADER, &sid).send().await;
        }
        if let Some(session) = self.direct.lock().await.take() {
            session.bye().await;
        }
    }
}

/// Serve one agent on this process's stdin/stdout until stdin closes ([`Stdio`]).
pub async fn serve_stdio() -> std::io::Result<()> {
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Value>();
    let stdio = Arc::new(Stdio::new(crate::app_data_dir(), out_tx.clone())?);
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
        let (stdio, out) = (Arc::clone(&stdio), out_tx.clone());
        tokio::spawn(async move {
            if let Some(answer) = stdio.answer(msg).await {
                let _ = out.send(answer);
            }
        });
    }
    stdio.close().await;
    writer.abort();
    Ok(())
}

type Sessions = Mutex<HashMap<String, Arc<Session>>>;

#[derive(Clone)]
struct Served {
    sessions: Arc<Sessions>,
    api: Arc<Api>,
}

/// `POST /mcp` (and `DELETE /mcp` to end a session). Calls run as long as their tool:
/// merge this outside the no-freeze guard, as the build and sign-in routes are.
pub fn router(api: Arc<Api>) -> Router {
    let served = Served { sessions: Arc::default(), api };
    Router::new()
        .route("/mcp", post(post_mcp).delete(delete_mcp))
        // A static segment wins over `{run}`; run ids start with `r-`, so none is `run`.
        .route("/mcp/run", post(post_run_block))
        .route("/mcp/{run}", post(post_run).delete(delete_run))
        .with_state(served)
}

/// `POST /mcp/run` `{"uefn": <a run's stamped stdio block>}` -> `{"block": <its /mcp/<run>
/// block, or null>}`: Python's runner writes the run's config, the rule of who gets HTTP
/// stays here (`agent::cli::mcp::http_block`). Answering proves `/mcp` is served.
async fn post_run_block(headers: HeaderMap, body: Bytes) -> Response {
    if !allowed(&headers) {
        return refused().into_response();
    }
    let asked: Value = serde_json::from_slice(&body).unwrap_or_default();
    let block = asked["uefn"].as_object().and_then(|uefn| crate::agent::cli::mcp::http_block(uefn, http_origin()));
    Json(run_block(json!(block))).into_response()
}

fn run_block(block: Value) -> Value {
    json!({"block": block})
}

/// A run's caller: from this PC, with the run's token; else the status that refuses it.
fn run_caller(run: &str, parts: &axum::http::request::Parts) -> Result<Value, StatusCode> {
    let peer = parts.extensions.get::<axum::extract::ConnectInfo<std::net::SocketAddr>>().map(|c| c.0.ip());
    let host = parts.headers.get(axum::http::header::HOST).and_then(|v| v.to_str().ok());
    if !loopback(peer, host) {
        return Err(StatusCode::FORBIDDEN);
    }
    run_identity(run, &parts.headers).ok_or(StatusCode::UNAUTHORIZED)
}

async fn post_run(State(served): State<Served>, axum::extract::Path(run): axum::extract::Path<String>, parts: axum::http::request::Parts, body: Bytes) -> Response {
    match run_caller(&run, &parts) {
        Ok(mut identity) => {
            if parts.headers.contains_key(HELPER_HEADER) {
                identity["helper"] = json!(true);
            }
            answer_mcp(served, &format!("{run}/"), Some(identity), &parts.headers, body, Some(CALL_KEEP_ALIVE)).await
        }
        Err(status) => status.into_response(),
    }
}

async fn delete_run(State(Served { sessions, .. }): State<Served>, axum::extract::Path(run): axum::extract::Path<String>, parts: axum::http::request::Parts) -> StatusCode {
    if let Err(status) = run_caller(&run, &parts) {
        return status;
    }
    end_session(&sessions, &format!("{run}/{}", session_id(&parts.headers))).await
}

fn session_id(headers: &HeaderMap) -> String {
    headers.get(SESSION_HEADER).and_then(|v| v.to_str().ok()).unwrap_or_default().to_string()
}

async fn post_mcp(State(served): State<Served>, headers: HeaderMap, body: Bytes) -> Response {
    if !allowed(&headers) {
        return refused().into_response();
    }
    // The relay reads one JSON body (`Stdio::send`) and waits without a limit.
    answer_mcp(served, "", None, &headers, body, None).await
}

/// How often a running call on `/mcp/<run>` sends a comment line: a CLI's `fetch` drops a
/// request that has sent nothing for 300 s. Claude Code's own limit on a silent call (also
/// 300 s) ignores comments: the run's config raises it (`agent::cli::mcp::CALL_TIMEOUT_MS`).
const CALL_KEEP_ALIVE: Duration = Duration::from_secs(15);

/// A call's answer as `text/event-stream`: the headers at once, `:` every `every` while
/// `work` runs, then one `message` event with the answer. The stream owns `work`: a caller
/// that hangs up drops it, as a dying relay does.
fn call_stream(work: impl std::future::Future<Output = Value> + Send + 'static, every: Duration) -> Response {
    use axum::response::sse::{Event, KeepAlive, Sse};
    let event = async move { Ok::<_, std::convert::Infallible>(Event::default().event("message").data(work.await.to_string())) };
    Sse::new(futures_util::stream::once(event)).keep_alive(KeepAlive::new().interval(every)).into_response()
}

/// One message to an agent's session (`prefix` + its session id); a new session runs as
/// `identity`, else as the identity header says.
/// `keep_alive`: a `tools/call` request answers as [`call_stream`] with that interval.
async fn answer_mcp(Served { sessions, api }: Served, prefix: &str, identity: Option<Value>, headers: &HeaderMap, body: Bytes, keep_alive: Option<Duration>) -> Response {
    let Ok(msg) = serde_json::from_slice::<Value>(&body) else {
        return (StatusCode::BAD_REQUEST, Json(json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32700, "message": "Parse error"}}))).into_response();
    };
    let sid = session_id(headers);
    let found = {
        sessions.lock().unwrap_or_else(|e| e.into_inner()).get(&format!("{prefix}{sid}")).cloned()
    };
    let (session, new_sid) = match found {
        Some(session) => (session, None),
        None if msg["method"] == "initialize" => {
            let identity = identity.unwrap_or_else(|| {
                headers
                    .get(IDENTITY_HEADER)
                    .and_then(|v| v.to_str().ok())
                    .and_then(|v| serde_json::from_str::<Value>(v).ok())
                    .filter(Value::is_object)
                    .unwrap_or_else(identity_from_env)
            });
            match Session::open(identity, None, Some(api)).await {
                Ok(session) => {
                    let sid = crate::api::uuid4();
                    let now = Instant::now();
                    let idle: Vec<Arc<Upstream>> = {
                        let mut all = sessions.lock().unwrap_or_else(|e| e.into_inner());
                        all.insert(format!("{prefix}{sid}"), Arc::clone(&session));
                        all.values().filter_map(|s| s.idle_link(now)).collect()
                    };
                    for link in idle {
                        tokio::spawn(async move { link.bye().await });
                    }
                    (session, Some(sid))
                }
                Err(_) => return Json(json!({"jsonrpc": "2.0", "id": msg["id"], "error": {"code": -32000, "message": DOWN}})).into_response(),
            }
        }
        None => return (StatusCode::NOT_FOUND, Json(json!({"jsonrpc": "2.0", "id": msg["id"], "error": {"code": -32001, "message": "Session not found"}}))).into_response(),
    };
    let request = msg.get("id").is_some_and(|id| !id.is_null());
    // A call never opens a session (`initialize` does), so the stream needs no session header.
    if let Some(every) = keep_alive.filter(|_| request && msg["method"] == "tools/call" && new_sid.is_none()) {
        return call_stream(
            async move {
                session.touch();
                let answer = session.handle(msg).await;
                session.touch();
                answer.unwrap_or(Value::Null)
            },
            every,
        );
    }
    session.touch();
    let answer = session.handle(msg).await;
    session.touch();
    let Some(answer) = answer else {
        return StatusCode::ACCEPTED.into_response();
    };
    let mut response = Json(answer).into_response();
    if let Some(value) = new_sid.and_then(|sid| HeaderValue::from_str(&sid).ok()) {
        response.headers_mut().insert(SESSION_HEADER, value);
    }
    response
}

async fn delete_mcp(State(Served { sessions, .. }): State<Served>, headers: HeaderMap) -> StatusCode {
    if !allowed(&headers) {
        return refused();
    }
    end_session(&sessions, &session_id(&headers)).await
}

async fn end_session(sessions: &Sessions, key: &str) -> StatusCode {
    let gone = sessions.lock().unwrap_or_else(|e| e.into_inner()).remove(key);
    match gone {
        Some(session) => {
            session.bye().await;
            StatusCode::OK
        }
        None => StatusCode::NOT_FOUND,
    }
}

#[cfg(test)]
mod tests {
    use super::super::passthrough::{read_frame, state_name, write_frame};
    use super::*;

    /// A tool server that answers each agent's hello and every call with `{"ok": true}`.
    async fn tool_server(dir: &std::path::Path) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        std::fs::write(dir.join(state_name()), json!({"port": port, "token": "t"}).to_string()).unwrap();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let _hello = read_frame(&mut stream).await.unwrap();
                    write_frame(&mut stream, &json!({"op": "hello_ok"})).await.unwrap();
                    while let Ok(frame) = read_frame(&mut stream).await {
                        if frame["op"] == "bye" {
                            return; // as shared_mcp: the link ends
                        }
                        write_frame(&mut stream, &json!({"op": "mcp", "id": frame["id"], "result": {"ok": true}})).await.unwrap();
                    }
                });
            }
        });
    }

    #[tokio::test]
    async fn an_agent_that_started_before_the_tool_server_joins_it_once_it_runs() {
        let dir = std::env::temp_dir().join(format!("ducky-mcp-{}", crate::api::uuid4()));
        std::fs::create_dir_all(&dir).unwrap();
        let api = Api::new(Arc::new(crate::store::http::Repos::new(dir.clone())), HashMap::new());
        let session = Session::open_in(dir.clone(), json!({}), None, Some(api)).await.unwrap();
        let ask = json!({"jsonrpc": "2.0", "id": 1, "method": "python/only"});
        let down = session.handle(ask.clone()).await.unwrap();
        assert_eq!(down["error"]["message"], DOWN);
        tool_server(&dir).await;
        let answer = session.handle(ask).await.unwrap();
        assert_eq!(answer["result"]["ok"], true, "{answer}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn an_idle_link_is_let_go_and_its_session_joins_again() {
        let dir = std::env::temp_dir().join(format!("ducky-idle-{}", crate::api::uuid4()));
        std::fs::create_dir_all(&dir).unwrap();
        tool_server(&dir).await;
        let api = Api::new(Arc::new(crate::store::http::Repos::new(dir.clone())), HashMap::new());
        let session = Session::open_in(dir.clone(), json!({}), None, Some(api)).await.unwrap();
        assert!(session.idle_link(Instant::now()).is_none(), "just used");
        let later = Instant::now() + LINK_IDLE;
        assert!(session.idle_link(later).is_some(), "idle: let go");
        assert!(session.current().is_none());
        let answer = session.handle(json!({"jsonrpc": "2.0", "id": 1, "method": "python/only"})).await.unwrap();
        assert_eq!(answer["result"]["ok"], true, "{answer}");
        assert!(session.current().is_some(), "joined again");
        let link = session.current().unwrap();
        drop(session);
        tokio::time::timeout(Duration::from_secs(5), async {
            while !link.is_closed() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("a dropped session's link closes");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_run_reaches_its_tools_over_http_with_its_own_token() {
        let dir = std::env::temp_dir().join(format!("ducky-run-{}", crate::api::uuid4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("note.txt"), "hi").unwrap();
        let api = Api::new(Arc::new(crate::store::http::Repos::new(dir.clone())), HashMap::new());
        let identity = json!({"agent_id": "a-1"});
        let (run, token) = open_run(identity.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (url, mcp) = (format!("http://{}/mcp/{run}", listener.local_addr().unwrap()), format!("http://{}/mcp", listener.local_addr().unwrap()));
        tokio::spawn({
            let api = Arc::clone(&api);
            async move { axum::serve(listener, router(api)).await }
        });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let post = |bearer: &str, sid: &str, msg: Value| {
            let mut request = client.post(&url).bearer_auth(bearer).header(axum::http::header::CONTENT_TYPE, "application/json").body(msg.to_string());
            if !sid.is_empty() {
                request = request.header(SESSION_HEADER, sid);
            }
            request.send()
        };
        let init = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-11-25"}});
        assert_eq!(post("wrong", "", init.clone()).await.unwrap().status(), StatusCode::UNAUTHORIZED);
        let joined = post(&token, "", init).await.unwrap();
        assert_eq!(joined.status(), StatusCode::OK);
        let sid = joined.headers()[SESSION_HEADER].to_str().unwrap().to_string();

        // The same answers the stdio agent gets from its session in this process: the list
        // as JSON, the call as one `message` event of an event stream.
        let stdio = Session::open_in(dir.clone(), identity, None, Some(Arc::clone(&api))).await.unwrap();
        let list = json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"});
        let listed = post(&token, &sid, list.clone()).await.unwrap();
        assert_eq!(content_type(listed.headers()), "application/json");
        assert_eq!(serde_json::from_slice::<Value>(&listed.bytes().await.unwrap()).unwrap(), stdio.handle(list).await.unwrap());
        let call = json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "workspace_find", "arguments": {"pattern": "*.txt", "path": dir.to_string_lossy()}}});
        let called = post(&token, &sid, call.clone()).await.unwrap();
        assert!(content_type(called.headers()).starts_with("text/event-stream"));
        assert_eq!(message(&called.text().await.unwrap()), stdio.handle(call.clone()).await.unwrap());

        // The relay's `/mcp` still answers a call with one JSON body.
        let relay = |sid: &str, msg: Value| {
            let mut request = client.post(&mcp).header(TOKEN_HEADER, app_token()).header(axum::http::header::CONTENT_TYPE, "application/json").body(msg.to_string());
            if !sid.is_empty() {
                request = request.header(SESSION_HEADER, sid);
            }
            request.send()
        };
        let joined = relay("", json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-11-25"}})).await.unwrap();
        let relay_sid = joined.headers()[SESSION_HEADER].to_str().unwrap().to_string();
        assert_eq!(content_type(relay(&relay_sid, call).await.unwrap().headers()), "application/json");

        close_run(&run);
        assert_eq!(post(&token, &sid, json!({"jsonrpc": "2.0", "id": 4, "method": "ping"})).await.unwrap().status(), StatusCode::UNAUTHORIZED);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_quick_helpers_connection_only_reads_and_its_agents_still_writes() {
        let dir = std::env::temp_dir().join(format!("ducky-helper-run-{}", crate::api::uuid4()));
        let island = dir.join("Isle");
        std::fs::create_dir_all(&island).unwrap();
        std::fs::write(island.join("note.txt"), "hi").unwrap();
        let api = Api::new(Arc::new(crate::store::http::Repos::new(dir.clone())), HashMap::new());
        // Its chat's project: the file tools refuse a folder of no project.
        let (run, token) = open_run(json!({"agent_id": "a-1", "project_root": island.to_string_lossy()}));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/mcp/{run}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, router(api)).await });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let post = |helper: bool, sid: String, msg: Value| {
            let mut request = client.post(&url).bearer_auth(&token).header(axum::http::header::CONTENT_TYPE, "application/json").body(msg.to_string());
            if helper {
                request = request.header(HELPER_HEADER, "1");
            }
            if !sid.is_empty() {
                request = request.header(SESSION_HEADER, sid);
            }
            request.send()
        };
        let mut names = Vec::new();
        for helper in [true, false] {
            let joined = post(helper, String::new(), json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}})).await.unwrap();
            let sid = joined.headers()[SESSION_HEADER].to_str().unwrap().to_string();
            let hello: Value = serde_json::from_slice(&joined.bytes().await.unwrap()).unwrap();
            assert_eq!(hello["result"]["instructions"] == "", helper, "the agent's advice names tools a helper has not");
            let listed: Value = serde_json::from_slice(&post(helper, sid.clone(), json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"})).await.unwrap().bytes().await.unwrap()).unwrap();
            names.push(listed["result"]["tools"].as_array().unwrap().iter().map(|tool| tool["name"].as_str().unwrap().to_string()).collect::<Vec<_>>());
            let call = |name: &str, arguments: Value| post(helper, sid.clone(), json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": name, "arguments": arguments}}));
            let found = message(&call("workspace_find", json!({"pattern": "*.txt", "path": island.to_string_lossy()})).await.unwrap().text().await.unwrap());
            assert!(found["result"]["isError"] != json!(true) && found.to_string().contains("note.txt"), "{found}");
            // No path: the agent's own call reaches the tool, which writes nothing.
            for (name, arguments) in [("workspace_write_file", json!({"path": "", "content": "x"})), ("ducky_call_tool", json!({"name": "workspace_write_file"}))] {
                let said = message(&call(name, arguments).await.unwrap().text().await.unwrap())["result"].to_string();
                assert_eq!(said.contains("A quick helper only looks things up"), helper, "{name}: {said}");
            }
        }
        let (helper, agent) = (&names[0], &names[1]);
        assert!(helper.iter().any(|name| name == "workspace_git") && !helper.iter().any(|name| name == "workspace_write_file"), "{helper:?}");
        assert!(helper.len() < agent.len() && agent.iter().any(|name| name == "workspace_write_file"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The app's `/mcp` token, set once for every test that needs one (`allowed` lets nobody
    /// in while it is empty).
    fn app_token() -> String {
        let mut token = lock(&TOKEN);
        if token.is_empty() {
            *token = "test-app-token".into();
        }
        token.clone()
    }

    #[tokio::test]
    async fn the_runner_gets_a_runs_http_block_and_it_reaches_the_tools() {
        let dir = std::env::temp_dir().join(format!("ducky-runblock-{}", crate::api::uuid4()));
        std::fs::create_dir_all(&dir).unwrap();
        let api = Api::new(Arc::new(crate::store::http::Repos::new(dir.clone())), HashMap::new());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let _ = crate::plugins::ORIGIN.set(base.clone()); // another test may have set it first
        tokio::spawn(async move { axum::serve(listener, router(api)).await });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let ask = |token: String, uefn: Value| client.post(format!("{base}/mcp/run")).header(TOKEN_HEADER, token).body(json!({"uefn": uefn}).to_string()).send();
        let block_for = |env: Value| {
            let ask = &ask;
            async move { serde_json::from_slice::<Value>(&ask(app_token(), json!({"command": "ducky.exe", "env": env})).await.unwrap().bytes().await.unwrap()).unwrap()["block"].clone() }
        };
        let claude = json!({"DUCKY_CODING_AGENT": "claude_code", "DUCKY_RUN_ID": "r1", "DUCKY_CONV_ID": "c1"});
        app_token();
        assert_eq!(ask("wrong".into(), json!({"env": claude.clone()})).await.unwrap().status(), StatusCode::FORBIDDEN);
        assert_eq!(block_for(json!({"DUCKY_CODING_AGENT": "codex", "DUCKY_RUN_ID": "r1"})).await, Value::Null);
        assert_eq!(block_for(json!({"DUCKY_CODING_AGENT": "claude_code"})).await, Value::Null, "no run id");

        let block = block_for(claude).await;
        assert_eq!(block["type"], "http");
        // This server's address, whatever origin the process kept.
        let url = block["url"].as_str().unwrap();
        let url = format!("{base}{}", &url[url.find("/mcp/r-").expect("a run url")..]);
        let bearer = block["headers"]["Authorization"].as_str().unwrap().to_string();
        let post = |sid: &str, msg: Value| {
            let mut request = client.post(&url).header(axum::http::header::AUTHORIZATION, &bearer).body(msg.to_string());
            if !sid.is_empty() {
                request = request.header(SESSION_HEADER, sid);
            }
            request.send()
        };
        let joined = post("", json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}})).await.unwrap();
        let sid = joined.headers()[SESSION_HEADER].to_str().unwrap().to_string();
        let listed: Value = serde_json::from_slice(&post(&sid, json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"})).await.unwrap().bytes().await.unwrap()).unwrap();
        assert!(listed["result"]["tools"].as_array().is_some_and(|tools| !tools.is_empty()), "{listed}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn content_type(headers: &HeaderMap) -> &str {
        headers.get(axum::http::header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or_default()
    }

    /// The one `message` event's data.
    fn message(stream: &str) -> Value {
        let data = stream.lines().find_map(|line| line.strip_prefix("data:")).expect("a message event");
        serde_json::from_str(data.trim()).unwrap()
    }

    #[tokio::test]
    async fn a_slow_call_sends_comment_lines_before_its_answer() {
        let work = async {
            tokio::time::sleep(Duration::from_millis(180)).await;
            json!({"jsonrpc": "2.0", "id": 7, "result": {"ok": true}})
        };
        let response = call_stream(work, Duration::from_millis(50));
        assert!(content_type(response.headers()).starts_with("text/event-stream"));
        let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let text = String::from_utf8(body.to_vec()).unwrap();
        let (before, after) = text.split_once("event: message").expect("a message event");
        assert!(before.lines().any(|line| line.starts_with(':')), "a comment line first: {text:?}");
        assert_eq!(message(after), json!({"jsonrpc": "2.0", "id": 7, "result": {"ok": true}}));
    }

    #[test]
    fn tokens_compare_whole_and_the_run_table_stays_bounded() {
        assert!(same("abc", "abc") && !same("abd", "abc") && !same("ab", "abc") && !same("", "abc"));
        // A table of its own: filling the shared one pushed out the runs of tests running beside it.
        let mut runs = HashMap::new();
        for n in 0..40 {
            make_room(&mut runs, 16);
            runs.insert(format!("bound-{n}"), (String::new(), json!({}), Instant::now()));
        }
        assert!(runs.len() <= 16, "{} runs kept", runs.len());
        assert!(runs.contains_key("bound-39"), "the newest stays");
    }

    #[test]
    fn only_this_pc_reaches_a_run() {
        let local = Some(std::net::IpAddr::from([127, 0, 0, 1]));
        assert!(loopback(local, Some("127.0.0.1:4399")) && loopback(None, Some("localhost:4399")) && loopback(local, Some("[::1]:80")));
        assert!(!loopback(Some(std::net::IpAddr::from([10, 0, 0, 5])), Some("127.0.0.1:4399")), "another machine");
        assert!(!loopback(local, Some("evil.example:4399")), "a rebound name");
        assert!(!loopback(local, None));
    }

    #[tokio::test]
    async fn a_stdio_agent_that_started_before_the_app_moves_to_it_once_it_runs() {
        let dir = std::env::temp_dir().join(format!("ducky-stdio-{}", crate::api::uuid4()));
        std::fs::create_dir_all(&dir).unwrap();
        let (notify, _notes) = mpsc::unbounded_channel();
        let stdio = Stdio::new(dir.clone(), notify).unwrap();
        let init = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-11-25"}});
        assert_eq!(stdio.answer(init).await.unwrap()["error"]["message"], DOWN, "no app, no tool server");

        // The app comes up: the agent's next call joins it with the agent's own initialize.
        let api = Api::new(Arc::new(crate::store::http::Repos::new(dir.clone())), HashMap::new());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, router(api)).await });
        let state = json!({"url": url, "token": app_token(), "pid": std::process::id()});
        std::fs::write(dir.join(PUBLISHED), state.to_string()).unwrap();
        let answer = stdio.answer(json!({"jsonrpc": "2.0", "id": 2, "method": "ping"})).await.unwrap();
        assert_eq!(answer["result"], json!({}), "{answer}");
        assert!(!lock(&stdio.sid).is_empty());
        stdio.close().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A data folder of its own, and an app that serves it: its `/mcp` and its own channel,
    /// each behind an antivirus that damages web answers.
    async fn app_behind_an_antivirus(label: &str) -> (std::path::PathBuf, Arc<Api>, Value) {
        let dir = std::env::temp_dir().join(format!("ducky-antivirus-{label}-{}", crate::api::uuid4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("note.txt"), "hi").unwrap();
        let api = Api::new(Arc::new(crate::store::http::Repos::new(dir.clone())), HashMap::new());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let web = super::super::antivirus_stand_in::before(listener.local_addr().unwrap()).await;
        let app = router(Arc::clone(&api));
        tokio::spawn(async move { axum::serve(listener, app).await });
        let (port, _held) = frames::listen(known, link_sessions(Arc::clone(&api)), frames::MAX).await.unwrap();
        let own = super::super::antivirus_stand_in::before(([127, 0, 0, 1], port).into()).await;
        let state = json!({"url": format!("http://{web}/mcp"), "token": app_token(), "pid": std::process::id(), "frames": own.port()});
        (dir, api, state)
    }

    fn publish_in(dir: &std::path::Path, state: &Value) {
        std::fs::write(dir.join(PUBLISHED), state.to_string()).unwrap();
    }

    fn relay(dir: &std::path::Path) -> (Stdio, mpsc::UnboundedReceiver<Value>) {
        let (notify, notes) = mpsc::unbounded_channel();
        (Stdio::new(dir.to_path_buf(), notify).unwrap(), notes)
    }

    const INIT: &str = r#"{"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18"}}"#;

    #[tokio::test]
    async fn an_antivirus_that_damages_web_answers_leaves_an_agent_all_of_the_apps_tools() {
        let (dir, api, state) = app_behind_an_antivirus("tools").await;
        publish_in(&dir, &state);
        let (stdio, _notes) = relay(&dir);
        let hello = stdio.answer(serde_json::from_str(INIT).unwrap()).await.unwrap();
        assert_eq!((&hello["id"], &hello["result"]["protocolVersion"]), (&json!(1), &json!("2025-06-18")), "{hello}");
        assert!(hello.get("op").is_none(), "the channel's own word stays off the agent's line");
        let listed = stdio.answer(json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"})).await.unwrap();
        let own = super::super::plugin_gate::tools_list(&api).await;
        let names = |list: &Value| list["tools"].as_array().unwrap().iter().map(|tool| tool["name"].as_str().unwrap().to_string()).collect::<std::collections::BTreeSet<_>>();
        assert_eq!(names(&listed["result"]), names(&own));
        assert!(names(&own).len() > 100);
        let find = json!({"name": "workspace_find", "arguments": {"pattern": "*.txt", "path": dir.to_string_lossy()}});
        let session = Session::open_in(dir.clone(), json!({}), None, Some(api)).await.unwrap();
        let call = json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": find});
        assert_eq!(stdio.answer(call.clone()).await, session.handle(call).await, "as the app itself answers");
        assert!(lock(&stdio.sid).is_empty(), "nothing went over HTTP");
        stdio.close().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An older app names no `frames`: over HTTP its damaged answers send the agent on to the
    /// tool server, whose channel gets through.
    #[tokio::test]
    async fn an_older_app_whose_answers_arrive_damaged_is_passed_over() {
        let (dir, _api, mut state) = app_behind_an_antivirus("older").await;
        state.as_object_mut().unwrap().remove("frames");
        publish_in(&dir, &state);
        let (stdio, _notes) = relay(&dir);
        assert_eq!(stdio.answer(serde_json::from_str(INIT).unwrap()).await.unwrap()["error"]["message"], DOWN, "no tool server either");
        tool_server(&dir).await;
        let hello = stdio.answer(serde_json::from_str(INIT).unwrap()).await.unwrap();
        assert_eq!(hello["result"]["ok"], true, "{hello}");
        assert!(stdio.app().await.is_none(), "not asked again on every message");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_call_whose_answer_arrives_damaged_runs_once_and_says_so() {
        let dir = std::env::temp_dir().join(format!("ducky-damaged-call-{}", crate::api::uuid4()));
        std::fs::create_dir_all(&dir).unwrap();
        let calls = Arc::new(AtomicU64::new(0));
        let app = Router::new().route("/mcp", post({
            let calls = Arc::clone(&calls);
            move |body: Bytes| async move {
                let msg: Value = serde_json::from_slice(&body).unwrap();
                if msg["method"] == "tools/call" {
                    calls.fetch_add(1, Ordering::Relaxed);
                }
                ([(SESSION_HEADER, "s1")], Json(json!({"jsonrpc": "2.0", "id": msg["id"], "result": {}})))
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let at = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await });
        publish_in(&dir, &json!({"url": format!("http://{at}/mcp"), "token": "t", "pid": std::process::id()}));
        let (stdio, _notes) = relay(&dir);
        assert_eq!(stdio.answer(serde_json::from_str(INIT).unwrap()).await.unwrap()["result"], json!({}));

        // From now on the antivirus reads along.
        let web = super::super::antivirus_stand_in::before(at).await;
        lock(&stdio.app).as_mut().unwrap().url = format!("http://{web}/mcp");
        let said = stdio.answer(json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "x"}})).await.unwrap();
        assert_eq!((&said["id"], &said["result"]), (&json!(2), &refusal(DAMAGED)));
        assert!(DAMAGED.contains("AVG") && DAMAGED.contains("may have run") && !DAMAGED.contains("not running"));
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// What a Claude Code run gets after the check at the start: HTTP, unless its answers
    /// arrive damaged. A PC too slow to answer in time is no damage.
    #[tokio::test]
    async fn only_damaged_web_answers_keep_claude_code_off_http() {
        let (dir, api, state) = app_behind_an_antivirus("check").await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let clean = format!("http://{}/mcp", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, router(api)).await });
        let silent = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (token, wait) = (app_token(), Duration::from_secs(5));
        assert_eq!(web_answers(state["url"].as_str().unwrap(), &token, wait).await, Some(false), "damaged");
        assert_eq!(web_answers(&clean, &token, wait).await, Some(true));
        assert_eq!(web_answers(&clean, "wrong", wait).await, None, "another app's answer says nothing");
        let slow = format!("http://{}/mcp", silent.local_addr().unwrap());
        assert_eq!(web_answers(&slow, &token, Duration::from_millis(200)).await, None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An app on its own channel that counts its tool calls: one named `slow` never answers.
    async fn counting_app(dir: &std::path::Path) -> (tokio::task::JoinHandle<()>, Arc<Mutex<Vec<String>>>) {
        let seen: Arc<Mutex<Vec<String>>> = Arc::default();
        let open: frames::Open = {
            let seen = Arc::clone(&seen);
            Arc::new(move |_, notify| {
                let seen = Arc::clone(&seen);
                Box::pin(async move {
                    let handle: frames::Handle = Arc::new(move |msg: Value| {
                        let (seen, notify) = (Arc::clone(&seen), notify.clone());
                        Box::pin(async move {
                            let what = msg["params"]["name"].as_str().or(msg["method"].as_str()).unwrap_or_default().to_string();
                            lock(&seen).push(what.clone());
                            if what == "slow" {
                                std::future::pending::<()>().await;
                            }
                            let _ = notify.send(json!({"jsonrpc": "2.0", "method": "notifications/tools/list_changed"}));
                            Some(json!({"jsonrpc": "2.0", "id": msg["id"], "result": {}}))
                        })
                    });
                    Some(handle)
                })
            })
        };
        let (port, held) = frames::listen(known, open, frames::MAX).await.unwrap();
        publish_in(dir, &json!({"url": "http://127.0.0.1:9/mcp", "token": app_token(), "pid": std::process::id(), "frames": port}));
        (held, seen)
    }

    async fn until(what: &str, mut is: impl FnMut() -> bool) {
        for _ in 0..500 {
            if is() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("never: {what}");
    }

    #[tokio::test]
    async fn an_app_that_restarts_is_joined_again_and_no_call_runs_twice() {
        let dir = std::env::temp_dir().join(format!("ducky-relay-restart-{}", crate::api::uuid4()));
        std::fs::create_dir_all(&dir).unwrap();
        let (first, seen) = counting_app(&dir).await;
        let (stdio, mut notes) = relay(&dir);
        let call = |id: u64, name: &str| json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {"name": name}});
        stdio.answer(serde_json::from_str(INIT).unwrap()).await.unwrap();
        assert_eq!(stdio.answer(call(2, "one")).await.unwrap()["result"], json!({}));
        assert_eq!(notes.recv().await.unwrap(), json!({"jsonrpc": "2.0", "method": "notifications/tools/list_changed"}), "the app's notes reach the agent");

        // The app ends while a call runs: the agent hears that it may have run.
        let (cut, ()) = tokio::join!(stdio.answer(call(3, "slow")), async {
            until("the slow call", || lock(&seen).iter().any(|name| name == "slow")).await;
            first.abort();
        });
        let cut = cut.unwrap();
        assert_eq!((&cut["id"], &cut["result"]), (&json!(3), &refusal(RESTARTED)));
        assert_eq!(*lock(&seen), ["initialize", "one", "slow"]);

        // The next app is found by itself, and joined with the agent's own initialize.
        let (_second, seen) = counting_app(&dir).await;
        assert_eq!(stdio.answer(call(4, "two")).await.unwrap()["result"], json!({}));
        assert_eq!(*lock(&seen), ["initialize", "two"], "the cut call is not sent again");
        stdio.close().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_direct_call_of_a_kept_listener_command_runs_through_ducky_call_tool_without_the_tool_server() {
        let sent = Mutex::new(Vec::new());
        let answer = json!({"content": [{"type": "text", "text": "{\"ok\": true}"}], "isError": false});
        let run = |wrapped: Value| {
            lock(&sent).push(wrapped);
            let answer = answer.clone();
            async move { Some(answer) }
        };
        let kept = |name: String| async move { name == "get_level_bounds" };
        let result = through_call_tool("get_level_bounds", &json!({"padding": 2}), kept, run).await;
        assert_eq!(result, Some(answer.clone()), "answered here: nothing went on to the tool server");
        assert_eq!(*lock(&sent), [json!({"name": "get_level_bounds", "arguments": {"padding": 2}})], "ducky_call_tool's arguments");

        // A name neither nested nor kept is still the tool server's.
        let ran = std::sync::atomic::AtomicBool::new(false);
        let run = |_: Value| {
            ran.store(true, Ordering::Relaxed);
            async { None }
        };
        assert_eq!(through_call_tool("python_only", &json!({}), |_| async { false }, run).await, None);
        assert!(!ran.load(Ordering::Relaxed));
    }
}
