//! Store plugins: the Python sidecar their backends run in ([`sidecar`]), and the app
//! services they use.
//!
//! [`methods`] are the panel calls answered here; [`routes`] the backend's own paths for
//! plugins. [`start`] starts the sidecars (after the window is drawn).

mod ai_drafts;
mod general_tools;
pub mod host_cache;
pub mod host_llm;
pub mod ledger;
mod mcp_tools;
pub mod model_gate;
pub mod panel_methods;
pub mod panel_presence;
pub mod platform;
pub mod releases;
pub mod scopes;
pub mod sidecar;
pub mod spaces;
pub mod store;
pub mod team;
pub mod tools;
pub mod updates;

pub use tools::tools;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use axum::extract::{Path, State};
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{json, Map, Value};

use crate::api::{Api, Method, Reach};
use crate::store::pyjson::float_repr;

/// A panel call waits this long for its plugin (Python never limited it).
pub(crate) const PANEL_LIMIT: Duration = Duration::from_secs(120);
/// An account change a plugin's listener holds is dropped after this, never the sign-in.
pub const LISTENER_LIMIT: Duration = Duration::from_secs(10);

static POOL: OnceLock<sidecar::Pool> = OnceLock::new();
/// This backend's own origin: the plugin hosts get it as `DUCKY_BACKEND_ORIGIN`
/// (`plugin_host/rust.py` calls its panel methods there).
pub static ORIGIN: OnceLock<String> = OnceLock::new();

/// The sidecars, once [`start`] ran.
pub fn pool() -> Option<&'static sidecar::Pool> {
    POOL.get()
}

/// Start the plugin hosts with `cmd`; `now`: their processes at once, else each on its first
/// call. A plugin's UI push reaches the windows as any other event. Called once; a second
/// call does nothing.
pub async fn start(api: &Arc<Api>, cmd: sidecar::HostCommand, now: bool) {
    let plugins_dir = api.repos.data_dir().join("uefn_plugins");
    let isolated = tokio::task::spawn_blocking(move || sidecar::isolated_plugins(&plugins_dir)).await.unwrap_or_default();
    let push = Arc::downgrade(api);
    let on_event: sidecar::OnEvent = Arc::new(move |event| {
        if crate::notify::forwarded(&event) {
            return; // the host has no window to show it with
        }
        if event["type"] == "context_tokens" {
            // The session size after a step, for the next tool result; the panel never sees it.
            let conv_id = event["conv_id"].as_str().unwrap_or_default();
            crate::panel_chats::context_checkpoint::note_live(conv_id, event["tokens"].as_i64().unwrap_or(0));
            return;
        }
        if let Some(api) = push.upgrade() {
            // A coding agent's turn ends here (it runs in the host): its `chat.turn`.
            let run_id = event["run_id"].as_str().filter(|id| !id.is_empty() && event["type"] == "agent_stopped").map(str::to_string);
            if let (Some(run_id), Ok(rt)) = (run_id, tokio::runtime::Handle::try_current()) {
                let (api, text) = (Arc::clone(&api), |key: &str| event[key].as_str().unwrap_or_default().to_string());
                let (reason, detail, class) = (text("reason"), text("detail"), text("error_class"));
                crate::api::usage_events::turn_waits(&run_id, &event["waits"]); // what it waited on (`stall_notice.py`)
                let conv_id = text("conv_id");
                // Here, not in the task: the end of the chat's run asks for it right after.
                crate::agent::teams::login_hold::turn_ended(&api, &conv_id, &reason, &detail);
                rt.spawn(async move {
                    crate::api::usage_events::run_end(&api, &run_id, &reason, &detail, &class).await;
                    crate::app_services::agent_crash_log::coding_turn_failed(&api, &conv_id, &reason, &detail).await;
                });
            }
            if let Some((run_id, failed)) = host_tool_count(&event) {
                crate::api::usage_events::turn_tool(&run_id, failed);
            }
            if event["type"] == "user_steered" {
                // The agent read a message of the person's: it never runs again as the next turn.
                let text = |key: &str| event[key].as_str().unwrap_or_default();
                crate::panel_chats::steer::STEER.lock().unwrap_or_else(|e| e.into_inner()).arrived(text("conv_id"), text("steer_id"));
            }
            match event["type"].as_str() {
                Some("text_delta" | "text") => {
                    let text = |key: &str| event[key].as_str().unwrap_or_default();
                    crate::panel_chats::steer::said(text("conv_id"), text("text"));
                }
                Some("helper") => crate::panel_chats::helpers::note(&event),
                Some("agent_stopped") => crate::panel_chats::helpers::end_run(event["conv_id"].as_str().unwrap_or_default()),
                _ => {}
            }
            panel_methods::host_event(&event);  // before the window hears it and re-reads
            if host_plugins_changed(&event) {
                crate::api::account::send_tool_list(Arc::clone(&api));
            }
            api.push.publish([event]);
        }
    });
    let pool = sidecar::Pool::new(&isolated, |args| sidecar::host(cmd.clone(), args), on_event);
    if POOL.set(pool).is_ok() && now {
        if let Some(pool) = POOL.get() {
            pool.start();
        }
    }
}

/// A coding agent turn's tool count (`agent_host.turns.on_app_frame`): `(run_id, failed)`
/// for a host `tool` event, or a failed `tool_done` (a command that exited non-zero ran
/// fine). The host counts them in its own process, which has no `chat.turn`: 481 of 481
/// turns said 0 tool calls on Dec 11 2026.
fn host_tool_count(event: &Value) -> Option<(String, bool)> {
    let run_id = event["run_id"].as_str().filter(|id| !id.is_empty())?.to_string();
    match event["type"].as_str()? {
        "tool" => Some((run_id, false)),
        "tool_done" if event["success"] == json!(false) => {
            let result = event["tool"]["result"].as_str().unwrap_or_default();
            (crate::mcp::gates::fail_of(result) != "exit_nonzero").then_some((run_id, true))
        }
        _ => None,
    }
}

/// A host's plugins were installed, removed, turned on or off, or loaded: the account's
/// site may need this PC's new tool list.
fn host_plugins_changed(event: &Value) -> bool {
    event["type"] == "uefn_plugins_changed"
}

/// Stop the plugin hosts as the backend stops: their processes end with it.
pub fn stop() {
    if let Some(pool) = pool() {
        pool.stop();
    }
}

/// The host's own flush gives up after 5 s (`shutdown.py::_flush_space_sync`); this one
/// leaves it a second to answer.
pub const TEAM_FLUSH_LIMIT: Duration = Duration::from_secs(6);

/// The app is closing: team changes that still wait are sent, then the hosts stop.
pub async fn close() {
    if let Some(pool) = pool() {
        flush_team_sync(pool).await;
    }
    stop();
}

/// Team sync runs in the shared host, so only a running one has anything to send: a
/// stopped host is never started just to flush. True when it answered.
async fn flush_team_sync(pool: &sidecar::Pool) -> bool {
    if !pool.shared.running() {
        return false;
    }
    match pool.shared.request("team_sync_flush", json!({"timeout": 5.0}), TEAM_FLUSH_LIMIT).await {
        Ok(_) => true,
        Err(error) => {
            eprintln!("team sync flush: {error}");
            false
        }
    }
}

/// Whether the shared host's process runs now (`/__rs/health`).
pub fn host_running() -> bool {
    pool().is_some_and(|pool| pool.shared.running())
}

/// What starts the plugin host: `DUCKY_PLUGIN_PYTHON` running `DUCKY_APP_DIR` (a source run,
/// named by whoever starts this backend), else the built app's `UEFN-Ducky.exe` beside this
/// exe; none with `DUCKY_PLUGIN_HOST=off` or when neither is there.
#[allow(clippy::disallowed_methods)] // once, before the server answers anything
pub fn host_command(named: Option<&str>, python: Option<PathBuf>, app_dir: Option<PathBuf>, beside: Option<PathBuf>) -> Option<sidecar::HostCommand> {
    if named.map(str::trim) == Some("off") {
        return None;
    }
    if let (Some(python), Some(app_dir)) = (python, app_dir) {
        return Some(sidecar::HostCommand::python(python, app_dir));
    }
    // `host/UEFN-Ducky.exe` first (the launcher took the root's name, so every Ducky process
    // is one Task Manager app), then the older layout's sibling; never this EXE itself.
    let beside = beside?;
    let name = if cfg!(windows) { "UEFN-Ducky.exe" } else { "UEFN-Ducky" };
    let dir = beside.parent()?;
    [dir.join(crate::HOST_DIR).join(name), dir.join(name)]
        .into_iter()
        .find(|app| app.is_file() && *app != beside)
        .map(sidecar::HostCommand::app)
}

/// One account change for the plugin hosts: `(before, after)` account keys.
type Change = (String, String);

/// The changes, told to every host in the order they happened, each under
/// [`LISTENER_LIMIT`], off the caller: a listener that fails or hangs never holds a sign-in.
pub struct AccountQueue {
    tell: tokio::sync::mpsc::UnboundedSender<Change>,
}

impl AccountQueue {
    pub fn new<F, Fut>(limit: Duration, deliver: F) -> AccountQueue
    where
        F: Fn(Change) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = ()> + Send,
    {
        let (tell, mut changes) = tokio::sync::mpsc::unbounded_channel::<Change>();
        tokio::spawn(async move {
            while let Some(change) = changes.recv().await {
                let _ = tokio::time::timeout(limit, deliver(change)).await;
            }
        });
        AccountQueue { tell }
    }

    pub fn tell(&self, before: &str, after: &str) {
        let _ = self.tell.send((before.to_string(), after.to_string()));
    }
}

static ACCOUNT: OnceLock<AccountQueue> = OnceLock::new();

/// `_note_login_change`'s plugin part, from `api/account.rs`: on a sign-in, sign-out,
/// expiry or unpair (`before != after`), and on Account → Refresh (the same key twice:
/// "this account, ask again"). Each host's listeners hear it, its scope claims are
/// dropped and, on a switch, its spaces switch account (`sidecar.py::_account_changed`).
pub fn account_changed(before: &str, after: &str) {
    if pool().is_none() {
        return; // no host yet: it reads the account itself when it starts
    }
    let queue = ACCOUNT.get_or_init(|| {
        AccountQueue::new(LISTENER_LIMIT * 2, |(before, after): Change| async move {
            if let Some(pool) = pool() {
                pool.broadcast("account_changed", json!({"before": before, "after": after}), LISTENER_LIMIT).await;
            }
        })
    });
    queue.tell(before, after);
}

/// `json.dumps(reply, ensure_ascii=False, separators=(",", ":"), sort_keys=True)`
/// (`reply_etag.encode_reply`).
pub fn encode_reply(reply: &Value) -> String {
    use serde_json::ser::{Formatter, Serializer};
    struct Compact;
    impl Formatter for Compact {
        fn write_f64<W: ?Sized + std::io::Write>(&mut self, w: &mut W, value: f64) -> std::io::Result<()> {
            w.write_all(float_repr(value).as_bytes())
        }
    }
    let mut out = Vec::new();
    let _ = serde::Serialize::serialize(&crate::store::pyjson::sorted(reply), &mut Serializer::with_formatter(&mut out, Compact));
    String::from_utf8(out).unwrap_or_default()
}

/// `reply_etag`: BLAKE2b, 12 bytes, of the encoded reply, in hex.
pub fn reply_etag(encoded: &str) -> String {
    use blake2::digest::{Update, VariableOutput};
    let mut hasher = blake2::Blake2bVar::new(12).expect("12 is a BLAKE2b size");
    hasher.update(encoded.as_bytes());
    let mut digest = [0u8; 12];
    let _ = hasher.finalize_variable(&mut digest);
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// `plugin_call(plugin_id, method, params)`: a plugin panel's call into its backend, in
/// the sidecar. `_etag` in `params` asks for `{ok, unchanged, etag}` when nothing changed.
pub async fn plugin_call(_api: Arc<Api>, args: Map<String, Value>) -> Result<Value, String> {
    let text = |name: &str| match args.get(name) {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    };
    let (plugin_id, method) = (text("plugin_id"), text("method"));
    let mut params = match args.get("params") {
        Some(Value::Object(params)) => params.clone(),
        _ => Map::new(),
    };
    let since = params.remove("_etag");
    let Some(pool) = pool() else { return Ok(json!({"ok": false, "error": "the plugin host is not running"})) };
    let out = match pool.panel_rpc(&plugin_id, &method, Value::Object(params), PANEL_LIMIT).await {
        Ok(Value::Object(reply)) => Value::Object(reply),
        Ok(result) => json!({"ok": true, "result": result}),
        Err(error) => return Ok(json!({"ok": false, "error": error})),
    };
    Ok(answered(&plugin_id, &method, out, since))
}

/// The reply the panel gets; one over 64 KB leaves a `ui_js_big` line in the perf report,
/// since the window parses all of it at once.
fn answered(plugin_id: &str, method: &str, out: Value, since: Option<Value>) -> Value {
    let out = with_etag(out, since);
    crate::api::reports::perf::trace_big_plugin_reply(plugin_id, method, reply_bytes(&out));
    out
}

/// The reply's JSON size, counted as it is written: no copy of the text is kept.
fn reply_bytes(reply: &Value) -> usize {
    struct Count(usize);
    impl std::io::Write for Count {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0 += buf.len();
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut count = Count(0);
    let _ = serde_json::to_writer(&mut count, reply);
    count.0
}

fn with_etag(out: Value, since: Option<Value>) -> Value {
    let Some(since) = since else { return out };
    let encoded = encode_reply(&out);
    if encoded.is_empty() || out.get("ok") == Some(&Value::Bool(false)) {
        return out;
    }
    let etag = reply_etag(&encoded);
    let since = match since {
        Value::String(text) => text,
        Value::Null => "None".to_string(),
        other => other.to_string(),
    };
    if since == etag {
        return json!({"ok": true, "unchanged": true, "etag": etag});
    }
    let mut out = out;
    out["etag"] = etag.into();
    out
}

/// The panel calls this area answers.
pub fn methods() -> HashMap<&'static str, Method> {
    let mut out = panel_methods::methods();
    out.extend(host_cache::methods()); // the cache + prefs rows here; the sidecar only names their scope
    out.extend(host_llm::methods());
    out.insert("update_agent_plugin", Method { run: |api, args| Box::pin(panel_methods::update_agent_plugin(api, args)), reach: Reach::Anyone });
    out.insert("plugin_call", Method { run: |api, args| Box::pin(plugin_call(api, args)), reach: Reach::Anyone });
    out
}

/// Under the parity tests only: the sidecar's ops, as the app's agents call them.
pub fn routes(api: Arc<Api>) -> Router {
    let call = |State(_api): State<Arc<Api>>, Path(op): Path<String>, Json(body): Json<Value>| async move {
        let Some(pool) = pool() else { return Json(json!({"ok": false, "error": "the plugin host is not running"})) };
        let answer = match op.as_str() {
            "list_tools" => Ok(Value::Array(pool.list_tools().await)),
            "call_tool" => pool.call_tool(body["name"].as_str().unwrap_or_default(), body["arguments"].clone(), &body["identity"], PANEL_LIMIT).await,
            "panel_method" => {
                let name = body["method"].as_str().unwrap_or_default().to_string();
                let route = panel_methods::TABLE.iter().find(|(known, ..)| *known == name).map(|(_, route, _)| *route);
                let args = body["args"].as_object().cloned().unwrap_or_default();
                match route {
                    Some(route) => panel_methods::forward(Arc::clone(&_api), &name, route, args).await,
                    None => Err(format!("unknown panel method: {name}")),
                }
            }
            "account_changed" => Ok(Value::Array(pool.broadcast("account_changed", body, LISTENER_LIMIT).await.into_iter().map(|one| one.unwrap_or_else(Value::String)).collect())),
            _ => Err(format!("unknown op: {op}")),
        };
        Json(match answer {
            Ok(result) => json!({"ok": true, "result": result}),
            Err(error) => json!({"ok": false, "error": error}),
        })
    };
    let scopes = |Path(function): Path<String>, Json(body): Json<Value>| async move { Json(scopes::probe(&function, &body)) };
    let install = |State(api): State<Arc<Api>>, Json(body): Json<Value>| async move {
        use base64::Engine;
        let Ok(data) = base64::engine::general_purpose::STANDARD.decode(body["zip_b64"].as_str().unwrap_or_default()) else {
            return Json(json!({"ok": false, "error": "zip_b64 is not base64"}));
        };
        let root = api.repos.data_dir().join("uefn_plugins");
        let source = body["source"].as_str().unwrap_or("store").to_string();
        let replace = body["replace"] != Value::Bool(false);
        let record = body.get("signed_record").filter(|record| record.is_object()).cloned();
        let answer = tokio::task::spawn_blocking(move || {
            store::install_zip(&root, &data, store::Install { source: &source, replace, signed_record: record.as_ref(), extra_files: Vec::new(), stop: store::Stop::Never })
        });
        Json(answer.await.unwrap_or_else(|stopped| json!({"ok": false, "error": stopped.to_string()})))
    };
    let spaces = |State(api): State<Arc<Api>>, Path(function): Path<String>, Json(body): Json<Value>| async move {
        match api.repos.store().await {
            Ok(store) => Json(spaces::probe(store, api.repos.data_dir(), &function, &body).await),
            Err(error) => Json(json!({"ok": false, "error": error.to_string()})),
        }
    };
    let host_cache = |State(api): State<Arc<Api>>, Path(function): Path<String>, Json(body): Json<Value>| async move {
        match api.repos.store().await {
            Ok(store) => Json(host_cache::probe(store, api.repos.data_dir(), &function, &body).await),
            Err(error) => Json(json!({"ok": false, "error": error.to_string()})),
        }
    };
    let panel_presence = |State(api): State<Arc<Api>>, Path(function): Path<String>, Json(body): Json<Value>| async move {
        match api.repos.store().await {
            Ok(store) => Json(panel_presence::probe(store, api.repos.data_dir(), &function, &body).await),
            Err(error) => Json(json!({"ok": false, "error": error.to_string()})),
        }
    };
    let team = |State(api): State<Arc<Api>>, Path(function): Path<String>, Json(body): Json<Value>| async move {
        match api.repos.store().await {
            Ok(store) => Json(team::probe(store, &function, &body).await),
            Err(error) => Json(json!({"ok": false, "error": error.to_string()})),
        }
    };
    Router::new()
        .route("/__rs/plugins/scopes/{function}", post(scopes))
        .route("/__rs/plugins/team/{function}", post(team))
        .route("/__rs/plugins/panel_presence/{function}", post(panel_presence))
        .route("/__rs/plugins/model_gate/{function}", post(|State(api): State<Arc<Api>>, Path(function): Path<String>, Json(body): Json<Value>| async move { Json(model_gate::probe(api.repos.data_dir(), &function, &body)) }))
        .route("/__rs/plugins/spaces/{function}", post(spaces))
        .route("/__rs/plugins/host_cache/{function}", post(host_cache))
        .route("/__rs/plugins/platform/{function}", post(|Path(function): Path<String>, Json(body): Json<Value>| async move { Json(platform::probe(&function, &body)) }))
        .route("/__rs/plugins/host_llm/{function}", post(|Path(function): Path<String>, Json(body): Json<Value>| async move { Json(host_llm::probe(&function, &body).await) }))
        .route("/__rs/plugins/store/install", post(install))
        .route("/__rs/plugins/{op}", post(call))
        .with_state(api)
}

/// A host's `skills_dirs` answer, which is quick: it only reads the registrations.
const SKILLS_DIRS_LIMIT: Duration = Duration::from_secs(10);

/// The skills folders the enabled gateway plugins registered
/// (`register_coding_agent(skills_dir=…)`; Python's `registered_coding_agent_skills_roots`,
/// which `ship_newest` deployed to). The plugin code computes them, so every plugin host is
/// asked. Before the hosts start, or from a host that fails, the answer is empty.
pub(crate) async fn gateway_skills_dirs(_api: &Api) -> Vec<PathBuf> {
    match pool() {
        Some(pool) => skills_dirs_from(pool.broadcast("skills_dirs", json!({}), SKILLS_DIRS_LIMIT).await),
        None => Vec::new(),
    }
}

/// Every host's `{"dirs": [...]}` merged: sorted, each folder once, blanks dropped.
fn skills_dirs_from(answers: Vec<Result<Value, String>>) -> Vec<PathBuf> {
    let dirs: std::collections::BTreeSet<PathBuf> = answers
        .iter()
        .flatten()
        .filter_map(|answer| answer.get("dirs")?.as_array())
        .flatten()
        .filter_map(|dir| dir.as_str().map(str::trim).filter(|d| !d.is_empty()).map(PathBuf::from))
        .collect();
    dirs.into_iter().collect()
}

/// `true` when a Ducky-agent turn on gateway `provider` has a credential (a saved key, the
/// plugin's own, or a URL gateway's default): the pre-check of `agent_turns/routing.py`
/// (`bool(resolve_gateway_credential(provider))`, and `get_key` when that failed). The
/// resolver runs plugin code, so the plugin hosts are asked; the one that registered the
/// gateway answers for it. `Err` only when the key store itself can't be read.
pub(crate) async fn gateway_connected(api: &Api, provider: &str) -> Result<bool, String> {
    let name = provider.trim().to_lowercase();
    if name.is_empty() {
        return Ok(false);
    }
    if let Some(pool) = pool() {
        if let Some(found) = connected_from(&pool.broadcast("gateway_connected", json!({"provider": name}), SKILLS_DIRS_LIMIT).await) {
            return Ok(found);
        }
    }
    let store = api.repos.store().await.map_err(|e| e.to_string())?;
    let key = crate::agent::providers::secrets::get_key(store, &name).await.map_err(|e| e.to_string())?;
    Ok(key.is_some_and(|k| !k.trim().is_empty()))
}

/// The registering host's answer; else whether any host found a key; `None` when no host answered.
fn connected_from(answers: &[Result<Value, String>]) -> Option<bool> {
    let ok: Vec<&Value> = answers.iter().flatten().collect();
    let says = |a: &Value| a.get("connected").and_then(Value::as_bool).unwrap_or(false);
    if let Some(owner) = ok.iter().find(|a| a.get("registered").and_then(Value::as_bool) == Some(true)) {
        return Some(says(owner));
    }
    (!ok.is_empty()).then(|| ok.iter().any(|a| says(a)))
}

/// The host holding gateway `provider`: an isolated one that registered it, else the shared one.
async fn gateway_host(pool: &sidecar::Pool, provider: &str) -> Arc<sidecar::Sidecar> {
    for host in pool.own.values() {
        if host.call("gateway_connected", json!({"provider": provider}), SKILLS_DIRS_LIMIT).await.is_ok_and(|a| a["registered"] == true) {
            return Arc::clone(host);
        }
    }
    Arc::clone(&pool.shared)
}

/// One step of a chat on its gateway (the sidecar's `gateway_stream` op): `request` is
/// `{provider, model, thinking_effort, conv_id, system, messages, tools}`, the events are the
/// provider's `StreamEvent`s as JSON. A host that refuses or stops ends it with one error
/// event; `stop` resolving (or the receiver dropped) sends the host `cancel`.
pub(crate) fn gateway_stream(pool: &'static sidecar::Pool, request: Value, stop: impl std::future::Future<Output = ()> + Send + 'static) -> tokio::sync::mpsc::Receiver<Value> {
    let (out, events) = tokio::sync::mpsc::channel(64);
    tokio::spawn(async move {
        let provider = request["provider"].as_str().unwrap_or_default().trim().to_lowercase();
        let host = gateway_host(pool, &provider).await;
        let mut stream = match host.stream("gateway_stream", request) {
            Ok(stream) => stream,
            Err(error) => {
                let _ = out.send(json!({"kind": "error", "error": error})).await;
                return;
            }
        };
        tokio::pin!(stop);
        loop {
            tokio::select! {
                biased;
                _ = &mut stop => break,
                item = stream.items.recv() => match item {
                    Some(item) => {
                        if out.send(item).await.is_err() {
                            break;
                        }
                    }
                    // the answer came (or the host went): the stream is over
                    None => {
                        if let Ok(Err(error)) = stream.answer.await {
                            let _ = out.send(json!({"kind": "error", "error": error})).await;
                        }
                        return;
                    }
                },
            }
        }
        let _ = host.call("cancel", json!({"target": stream.id}), SKILLS_DIRS_LIMIT).await;
    });
    events
}

/// A stopped turn's host is given this long to say the turn ended: its agent gets
/// `proc_exec.STOP_GRACE_S` (15 s) to end, then the kill, then the turn's last row is stored.
const STOPPED_TURN_WAIT: Duration = Duration::from_secs(30);

/// A coding agent's turn of a chat (the sidecar's `coding_agent_turn` op, Python's
/// `run_coding_agent_message`): `request` is `{conv_id, run_id, text, model, mode}`. Its pushes
/// reach the windows as the host's events; `stop` resolving sends the host `cancel`.
pub(crate) async fn coding_agent_turn(pool: &'static sidecar::Pool, request: Value, stop: impl std::future::Future<Output = ()> + Send) -> Result<(), String> {
    host_turn(&pool.shared, request, stop, STOPPED_TURN_WAIT).await
}

/// [`coding_agent_turn`] on `host`. A stopped turn is over when the host says so, or after
/// `stopped_wait`: the host answers `cancel` at once, while its agent is still ending and
/// the turn's last row and session id are yet to be stored. Dec 10 2026: the chat read idle
/// from the cancel on, and an edit, a restart from a message or a delete in those seconds
/// lost to the stopped turn's last save.
async fn host_turn(host: &Arc<sidecar::Sidecar>, request: Value, stop: impl std::future::Future<Output = ()> + Send, stopped_wait: Duration) -> Result<(), String> {
    let stream = host.stream("coding_agent_turn", request)?;
    let (id, mut answer) = (stream.id, stream.answer);
    tokio::pin!(stop);
    tokio::select! {
        biased;
        _ = &mut stop => {
            let _ = host.call("cancel", json!({"target": id}), SKILLS_DIRS_LIMIT).await;
            let _ = tokio::time::timeout(stopped_wait, &mut answer).await;
            Ok(())
        }
        done = &mut answer => match done {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(error)) => Err(error),
            Err(_) => Err("The plugin host stopped during the turn. Restart Ducky and send again.".into()),
        },
    }
}

/// The turn's refusal text when [`gateway_connected`] is `false` (`label` = the gateway's name).
pub(crate) fn not_connected_text(label: &str, model: &str) -> String {
    format!("{label} isn't connected yet, so {model} can't answer. Connect {label} or pick another model below.")
}

/// What a chat's prompt reads from the plugin hosts (the sidecar's `prompt_extras` op):
/// the desktop plugins' agent rows, the enabled nested MCP manifests, Blender's prefs and
/// `provider`'s gateway registration (`slim_prompt`, `cache_mode`). Empty with no hosts.
pub(crate) async fn prompt_extras(provider: &str) -> Value {
    let Some(pool) = pool() else { return merge_extras(Vec::new()) };
    merge_extras(pool.broadcast("prompt_extras", json!({"provider": provider}), SKILLS_DIRS_LIMIT).await)
}

/// Every host's answer as one: rows and manifests once per id, the first registration and
/// the first non-empty prefs.
fn merge_extras(answers: Vec<Result<Value, String>>) -> Value {
    let mut out = json!({"desktop_rows": [], "mcp_manifests": [], "blender_prefs": {}, "registration": null});
    for answer in answers.into_iter().flatten() {
        for key in ["desktop_rows", "mcp_manifests"] {
            for row in answer[key].as_array().into_iter().flatten() {
                let list = out[key].as_array_mut().expect("a list");
                if !list.iter().any(|seen| seen["id"] == row["id"]) {
                    list.push(row.clone());
                }
            }
        }
        if out["registration"].is_null() && answer["registration"].is_object() {
            out["registration"] = answer["registration"].clone();
        }
        if out["blender_prefs"].as_object().is_none_or(Map::is_empty) && answer["blender_prefs"].as_object().is_some_and(|p| !p.is_empty()) {
            out["blender_prefs"] = answer["blender_prefs"].clone();
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_plugin_reply_over_64_kb_shows_in_the_perf_report_and_a_small_one_does_not() {
        let big = json!({"ok": true, "result": "x".repeat(70_000)});
        assert_eq!(answered("perf-reply-test", "big", big.clone(), None), big);
        answered("perf-reply-test", "small", json!({"ok": true, "result": "x"}), None);
        assert!(crate::api::reports::perf::longest("ui_js_big", "plugin_call:perf-reply-test.big").is_some());
        assert!(crate::api::reports::perf::longest("ui_js_big", "plugin_call:perf-reply-test.small").is_none());
        assert_eq!(reply_bytes(&json!({"a": 1})), 7);
    }

    #[test]
    #[allow(clippy::disallowed_methods)]
    fn the_host_runs_the_named_python_else_the_app_beside_this_exe() {
        let tmp = std::env::temp_dir().join(format!("ducky-host-cmd-{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        let (py, app, me) = (Some(PathBuf::from("py")), Some(PathBuf::from("ducky_app")), Some(tmp.join("Ducky-Backend.exe")));
        assert_eq!(host_command(None, py.clone(), app.clone(), me.clone()), Some(sidecar::HostCommand::python("py".into(), "ducky_app".into())));
        assert_eq!(host_command(Some(" off "), py.clone(), app.clone(), me.clone()), None);
        // No Python named and no app beside it: no host.
        assert_eq!(host_command(None, py, None, me.clone()), None);
        let exe = tmp.join(if cfg!(windows) { "UEFN-Ducky.exe" } else { "UEFN-Ducky" });
        std::fs::write(&exe, b"").unwrap();
        assert_eq!(host_command(Some("rust"), None, None, me.clone()), Some(sidecar::HostCommand::app(exe.clone())));
        // The launcher named UEFN-Ducky.exe never runs itself as the host.
        assert_eq!(host_command(None, None, None, Some(exe.clone())), None);
        // The new layout: the Python app in host/ wins over the sibling.
        let hosted = tmp.join(crate::HOST_DIR).join(exe.file_name().unwrap());
        std::fs::create_dir_all(hosted.parent().unwrap()).unwrap();
        std::fs::write(&hosted, b"").unwrap();
        assert_eq!(host_command(None, None, None, me), Some(sidecar::HostCommand::app(hosted.clone())));
        assert_eq!(host_command(None, None, None, Some(exe)), Some(sidecar::HostCommand::app(hosted)));
        std::fs::create_dir_all(tmp.join(crate::HOST_DIR).join("_internal")).unwrap();
        assert_eq!(crate::bundle_dir(&tmp), tmp.join(crate::HOST_DIR).join("_internal"));
        assert_eq!(crate::bundle_dir(&tmp.join("old")), tmp.join("old").join("_internal"));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn a_host_turns_tool_events_count_against_its_run() {
        let tool = json!({"type": "tool", "run_id": "r1", "conv_id": "c1", "tool": {"id": "t1", "name": "Read"}});
        assert_eq!(host_tool_count(&tool), Some(("r1".into(), false)));
        let failed = json!({"type": "tool_done", "run_id": "r1", "success": false, "tool": {"result": "boom"}});
        assert_eq!(host_tool_count(&failed), Some(("r1".into(), true)));
        // A command that exited non-zero ran fine: no failed call.
        let exited = json!({"type": "tool_done", "run_id": "r1", "success": false, "tool": {"result": "{\"ok\": false, \"fail\": \"exit_nonzero\"}"}});
        assert_eq!(host_tool_count(&exited), None);
        let done = json!({"type": "tool_done", "run_id": "r1", "success": true, "tool": {"result": "ok"}});
        assert_eq!(host_tool_count(&done), None);
        assert_eq!(host_tool_count(&json!({"type": "agent_stopped", "run_id": "r1"})), None);
        assert_eq!(host_tool_count(&json!({"type": "tool", "run_id": ""})), None);
        assert_eq!(host_tool_count(&json!({"type": "tool"})), None);
    }

    #[test]
    fn prompt_extras_merge_every_hosts_answer() {
        let shared = json!({"desktop_rows": [{"id": "blender"}], "mcp_manifests": [{"id": "vfx"}], "blender_prefs": {}, "registration": null});
        let own = json!({"desktop_rows": [{"id": "blender"}, {"id": "godot"}], "mcp_manifests": [], "blender_prefs": {"port": 9876}, "registration": {"slim_prompt": true}});
        let got = merge_extras(vec![Ok(shared), Err("down".into()), Ok(own)]);
        assert_eq!(got["desktop_rows"], json!([{"id": "blender"}, {"id": "godot"}]));
        assert_eq!(got["mcp_manifests"], json!([{"id": "vfx"}]));
        assert_eq!((got["blender_prefs"]["port"].clone(), got["registration"]["slim_prompt"].clone()), (json!(9876), json!(true)));
        assert_eq!(merge_extras(Vec::new())["registration"], Value::Null);
    }

    #[test]
    fn the_registering_host_decides_connected_else_any_key_else_unknown() {
        let host = |connected: bool, registered: bool| Ok(json!({"connected": connected, "registered": registered}));
        // a shared host sees the raw saved key, the gateway's own host blanks it (normalize_secret)
        assert_eq!(connected_from(&[host(true, false), host(false, true)]), Some(false));
        assert_eq!(connected_from(&[host(false, false), Err("stopped".into()), host(true, false)]), Some(true));
        assert_eq!(connected_from(&[host(false, false)]), Some(false));
        assert_eq!(connected_from(&[Err("stopped".into())]), None);
        assert_eq!(not_connected_text("OpenAI", "gpt-5"),
                   "OpenAI isn't connected yet, so gpt-5 can't answer. Connect OpenAI or pick another model below.");
    }

    #[tokio::test]
    async fn a_stopped_gateway_stream_tells_its_host_to_cancel() {
        let seen: Arc<std::sync::Mutex<Vec<Value>>> = Arc::default();
        let host_seen = Arc::clone(&seen);
        let pool: &'static sidecar::Pool = Box::leak(Box::new(sidecar::Pool::new(&[], move |_| sidecar::tests::fake_host(Arc::default(), Arc::default(), Arc::clone(&host_seen)), Arc::new(|_| {}))));
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let mut events = gateway_stream(pool, json!({"provider": "fake", "model": "hang"}), async move {
            let _ = stopped.await;
        });
        assert_eq!(events.recv().await.unwrap()["text"], "hi");
        stop.send(()).unwrap();
        assert!(events.recv().await.is_none(), "the stream ends on stop");
        tokio::time::sleep(Duration::from_millis(100)).await;
        let rows = seen.lock().unwrap().clone();
        assert_eq!(rows.last().map(|r| (r["op"].clone(), r["target"].clone())), Some((json!("cancel"), rows[0]["id"].clone())));
    }

    #[tokio::test]
    async fn a_stopped_coding_agent_turn_ends_when_its_host_says_so() {
        let seen: Arc<std::sync::Mutex<Vec<Value>>> = Arc::default();
        let host = sidecar::Sidecar::new(sidecar::tests::fake_host(Arc::default(), Arc::default(), Arc::clone(&seen)), Arc::new(|_| {}));
        // The host answers the cancel at once and the turn 150 ms later (its agent ending).
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let turn = {
            let host = Arc::clone(&host);
            tokio::spawn(async move {
                let stop = async move {
                    let _ = stopped.await;
                };
                host_turn(&host, json!({"conv_id": "c", "text": "slow"}), stop, Duration::from_secs(10)).await
            })
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!turn.is_finished(), "it runs until its stop");
        let asked = std::time::Instant::now();
        stop.send(()).unwrap();
        assert_eq!(turn.await.unwrap(), Ok(()));
        assert!(asked.elapsed() >= Duration::from_millis(140), "over before the host's turn was: {:?}", asked.elapsed());
        let rows = seen.lock().unwrap().clone();
        assert_eq!(rows.last().map(|r| (r["op"].clone(), r["target"].clone())), Some((json!("cancel"), rows[0]["id"].clone())));

        // A host that never says so keeps the chat busy for the wait, no longer.
        let asked = std::time::Instant::now();
        assert_eq!(host_turn(&host, json!({"conv_id": "c", "text": "stuck"}), async {}, Duration::from_millis(100)).await, Ok(()));
        assert!(asked.elapsed() >= Duration::from_millis(90) && asked.elapsed() < Duration::from_secs(5), "{:?}", asked.elapsed());

        // A turn nobody stops ends with its answer.
        let never = std::future::pending::<()>();
        assert_eq!(host_turn(&host, json!({"conv_id": "c", "text": "go"}), never, Duration::from_secs(10)).await, Ok(()));
    }

    #[test]
    fn skills_dirs_merge_every_host_once_and_a_failed_host_adds_none() {
        let tmp = std::env::temp_dir().join(format!("ducky-gw-skills-{}", std::process::id()));
        let (claude, codex) = (tmp.join(".claude/skills"), tmp.join(".codex/skills"));
        let (c, x) = (claude.to_string_lossy().into_owned(), codex.to_string_lossy().into_owned());
        let answers = vec![
            Ok(json!({"dirs": [x, c, "  "]})),
            Err("host stopped".to_string()),
            Ok(json!({"dirs": [c, 7]})),
            Ok(json!({})),
        ];
        let mut want = vec![claude, codex];
        want.sort();
        assert_eq!(skills_dirs_from(answers), want);
    }

    #[tokio::test]
    async fn account_changes_arrive_in_order_and_a_hung_listener_is_left_behind() {
        let heard = Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = Arc::clone(&heard);
        let queue = AccountQueue::new(Duration::from_millis(100), move |(before, after): Change| {
            let log = Arc::clone(&log);
            async move {
                if after == "hang" {
                    std::future::pending::<()>().await;
                }
                log.lock().unwrap().push(format!("{before}>{after}"));
            }
        });
        for (before, after) in [("", "a"), ("a", "a"), ("a", "hang"), ("hang", "")] {
            queue.tell(before, after); // returns at once: the sign-in never waits
        }
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert_eq!(*heard.lock().unwrap(), vec![">a", "a>a", "hang>"]);
    }

    #[tokio::test]
    async fn the_team_flush_goes_only_to_a_running_shared_host() {
        let (starts, seen): (Arc<std::sync::atomic::AtomicU64>, Arc<std::sync::Mutex<Vec<Value>>>) = (Arc::default(), Arc::default());
        let (host_starts, host_seen) = (Arc::clone(&starts), Arc::clone(&seen));
        let pool = sidecar::Pool::new(&[], move |_| sidecar::tests::fake_host(Arc::clone(&host_starts), Arc::default(), Arc::clone(&host_seen)), Arc::new(|_| {}));
        // A host that isn't running is not started to flush.
        assert!(!flush_team_sync(&pool).await);
        assert_eq!(starts.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(seen.lock().unwrap().is_empty());

        pool.start();
        assert!(flush_team_sync(&pool).await, "the flush is answered while the host still runs");
        let rows = seen.lock().unwrap().clone();
        assert_eq!(rows.iter().map(|r| r["op"].clone()).collect::<Vec<_>>(), vec![json!("team_sync_flush")]);
        assert_eq!(rows[0]["timeout"], json!(5.0));
    }

    #[test]
    fn close_flushes_before_it_stops_the_hosts() {
        let code = include_str!("mod.rs");
        let close = &code[code.find("pub async fn close()").expect("close")..];
        let close = &close[..close.find("\n}\n").expect("end of close")];
        let (flush, stop) = (close.find("flush_team_sync(pool).await").expect("flush"), close.find("stop();").expect("stop"));
        assert!(flush < stop, "the flush comes first: {close}");
    }

    #[test]
    fn a_plugin_change_from_a_host_sends_the_tool_list() {
        assert!(host_plugins_changed(&json!({"type": "uefn_plugins_changed", "plugin_id": "voxy"})));
        for other in [json!({"type": "tool", "run_id": "r"}), json!({"type": "agent_stopped"}), json!({})] {
            assert!(!host_plugins_changed(&other), "{other}");
        }
    }

    #[test]
    fn the_etag_is_pythons() {
        // reply_etag(encode_reply({"b": 1.5, "a": "é"})) in Python.
        let reply = json!({"b": 1.5, "a": "é"});
        assert_eq!(encode_reply(&reply), r#"{"a":"é","b":1.5}"#);
        assert_eq!(reply_etag(&encode_reply(&reply)).len(), 24);
        let first = with_etag(reply.clone(), Some(json!("")));
        let etag = first["etag"].as_str().unwrap().to_string();
        assert_eq!(with_etag(reply.clone(), Some(json!(etag.clone()))), json!({"ok": true, "unchanged": true, "etag": etag}));
        assert_eq!(with_etag(json!({"ok": false}), Some(json!(""))), json!({"ok": false}));
        assert_eq!(with_etag(reply.clone(), None), reply);
    }
}
