//! `POST /__panel_api/<method>`: one panel call, answered in the Python backend's envelope
//! (`panel_httpd.py`, `remote_link/requests.py`, `duckyos_account.call_panel_method`).
//!
//! - body `{"args": [...]}` or `{"args": {...}}` (or the arguments object itself);
//! - 403 for a caller that is not a page on this PC ([`caller_ok`]);
//! - 404 `{"ok": false, "error": "method not allowed"}` for a method that is not here,
//!   403 with the same body for one the caller may not reach;
//! - 200 `{"ok": true, "result": ...}`, or `{"ok": false, "error": ...}` when it refused;
//! - a request id (`X-Ducky-Request-Id`, or `request_id` in the body) runs the call once:
//!   a resend waits for that run or gets its stored answer, with `request_id` and `replayed`.
//!
//! A call is its own task: it finishes even when its request timed out or its caller left,
//! so a resend finds the answer.

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, LazyLock, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::Json;
use serde_json::{json, Map, Value};
use tokio::sync::watch;

use super::push::{Push, POLL_WAIT};
use super::shared::{Outcome, Shared};
use crate::store::http::Repos;

/// A method's run: its arguments by name, as the contract names them.
pub type Answer = Pin<Box<dyn Future<Output = Result<Value, String>> + Send>>;
pub type Run = fn(Arc<Api>, Map<String, Value>) -> Answer;

/// Who may call a method over HTTP (`duckyos_account.remote_denied`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Reach {
    /// Any signed-in caller: this PC's windows, a phone, the website.
    Anyone,
    /// A browser on this PC only (Python's `OFF_PC_DENY`).
    ThisPc,
    /// Ducky's own window only, never over HTTP (Python's `REMOTE_DENY`).
    Window,
}

pub struct Method {
    pub run: Run,
    pub reach: Reach,
}

/// How long a finished request's answer is kept for a resend.
const KEEP: Duration = Duration::from_secs(300);
const MAX_KEPT: usize = 4096;
/// Answers bigger than this count towards [`BIG_MAX_BYTES`]: they are reads (a chat, a plugin's
/// data), which may run again. A write's small answer always stays for its [`KEEP`].
const BIG: usize = 16 * 1024;
const BIG_MAX_BYTES: usize = 8 * 1024 * 1024;
/// How long a resend waits for the run it joined.
const RESEND_WAIT: Duration = Duration::from_secs(60);

/// Everything a method works with.
pub struct Api {
    pub repos: Arc<Repos>,
    pub shared: Arc<Shared>,
    pub push: Push,
    methods: HashMap<&'static str, Method>,
    ledger: Mutex<Ledger>,
    me: Weak<Api>,
}

#[derive(Default)]
struct Ledger {
    rows: HashMap<String, Row>,
    /// Request ids, oldest first.
    order: VecDeque<String>,
}

struct Row {
    answer: watch::Receiver<Option<Outcome>>,
    done_at: Option<Instant>,
    /// The answer's size once it is done ([`super::push::size`]).
    bytes: usize,
}

impl Ledger {
    /// Old answers go, wherever they stand: a call that still waits (a question to the person)
    /// kept every answer behind it. Then the oldest past [`MAX_KEPT`], and the oldest big ones
    /// past [`BIG_MAX_BYTES`].
    fn prune(&mut self) {
        let mut over = self.order.len().saturating_sub(MAX_KEPT);
        let mut big: usize = self.rows.values().map(|row| row.bytes).filter(|bytes| *bytes > BIG).sum();
        let rows = &mut self.rows;
        self.order.retain(|id| {
            let Some(row) = rows.get(id) else { return false };
            let stale = row.done_at.is_some_and(|at| at.elapsed() > KEEP);
            let heavy = row.bytes > BIG && big > BIG_MAX_BYTES;
            if !stale && !heavy && over == 0 {
                return true;
            }
            over = over.saturating_sub(1);
            if row.bytes > BIG {
                big -= row.bytes;
            }
            rows.remove(id);
            false
        });
    }
}

/// Parameter names per method, with whether each must be given: the contract the page
/// and the Python backend share.
static CONTRACT: LazyLock<HashMap<String, Vec<(String, bool)>>> = LazyLock::new(|| {
    let contract: HashMap<String, Vec<String>> =
        serde_json::from_str(include_str!("../../../../../ducky_app/frontend/ui_web/api_contract.json")).expect("api_contract.json");
    let param = |spec: &String| match spec.split_once('=') {
        Some((name, _default)) => (name.to_string(), false),
        None => (spec.clone(), true),
    };
    // `*args` / `**extra` take nothing by name.
    let params = |specs: Vec<String>| specs.iter().filter(|spec| !spec.starts_with('*')).map(param).collect();
    contract.into_iter().map(|(method, specs)| (method, params(specs))).collect()
});

/// True when the contract has `method`.
pub fn in_contract(method: &str) -> bool {
    CONTRACT.contains_key(method)
}

/// `args` (an object, a positional list, or nothing) by parameter name.
pub(crate) fn named(method: &str, args: Option<&Value>) -> Result<Map<String, Value>, String> {
    let params = CONTRACT.get(method).map(Vec::as_slice).unwrap_or_default();
    let mut out = Map::new();
    match args {
        Some(Value::Object(given)) => {
            for (name, required) in params {
                match given.get(name) {
                    Some(value) => drop(out.insert(name.clone(), value.clone())),
                    None if *required => return Err(format!("missing argument: {name}")),
                    None => {}
                }
            }
        }
        other => {
            let given = other.and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default();
            // ponytail: Python's own TypeError text names the class and counts self; the
            // page shows neither message, it only needs ok: false.
            if given.len() > params.len() {
                return Err(format!("{method}() takes {} positional arguments but {} were given", params.len(), given.len()));
            }
            if let Some((name, _)) = params.iter().skip(given.len()).find(|(_, required)| *required) {
                return Err(format!("{method}() missing 1 required positional argument: '{name}'"));
            }
            out.extend(params.iter().zip(given).map(|((name, _), value)| (name.clone(), value.clone())));
        }
    }
    Ok(out)
}

/// `panel_httpd.host_is_local`: the Host header names this PC.
fn host_is_local(headers: &HeaderMap) -> bool {
    let host = headers.get("host").and_then(|h| h.to_str().ok()).unwrap_or_default();
    let host = host.split('/').next().unwrap_or_default().trim().to_lowercase();
    let name = if host.starts_with('[') {
        format!("{}]", host.split(']').next().unwrap_or_default())
    } else if host.matches(':').count() == 1 {
        host.rsplit_once(':').map(|(name, _port)| name.to_string()).unwrap_or_default()
    } else {
        host
    };
    ["127.0.0.1", "localhost", "::1", "[::1]"].contains(&name.as_str())
}

/// The page's server (the launcher's UI port) adds this header to a request from another
/// Host whose remote cookie it checked, and strips it from every request it did not sign
/// in (`server::REMOTE_MARK`). This backend listens on 127.0.0.1 only, so no other PC
/// can send it.
pub const REMOTE_MARK: &str = "x-ducky-remote-signed-in";

/// This PC, or a phone or website the page's server signed in ([`REMOTE_MARK`]).
fn signed_in(headers: &HeaderMap) -> bool {
    host_is_local(headers) || headers.contains_key(REMOTE_MARK)
}

/// The header Ducky's own callers send the launcher's local secret in (`server::SECRET_HEADER`),
/// or a websocket's offered subprotocol `ducky-secret.<secret>` (`server::SECRET_PROTOCOL`).
pub const SECRET_HEADER: &str = "x-ducky-local-secret";
const SECRET_PROTOCOL: &str = "ducky-secret.";

static LOCAL_SECRET: OnceLock<String> = OnceLock::new();

/// From now on every panel call, poll and publish must carry `secret` (`<app data>/run/local_secret`,
/// which the launcher wrote): a sandbox that reaches loopback must not inherit this port's
/// trust, and [`REMOTE_MARK`] alone no longer vouches for a caller (S2.5). Set once.
pub fn require_local_secret(secret: String) {
    let _ = LOCAL_SECRET.set(secret);
}

/// The request carries `secret` (none required: true). Compared in constant time.
fn carries_secret(headers: &HeaderMap, secret: Option<&str>) -> bool {
    let Some(secret) = secret else { return true };
    let same = |given: &str| same_secret(given, secret);
    let value = |name: &str| headers.get(name).and_then(|h| h.to_str().ok()).map(str::trim);
    value(SECRET_HEADER).is_some_and(same)
        || value("sec-websocket-protocol").is_some_and(|v| v.split(',').filter_map(|p| p.trim().strip_prefix(SECRET_PROTOCOL)).any(same))
}

/// `given` is `secret`, compared in constant time.
fn same_secret(given: &str, secret: &str) -> bool {
    given.len() == secret.len() && given.bytes().zip(secret.bytes()).fold(0u8, |acc, (a, b)| acc | (a ^ b)) == 0
}

/// A hand-made websocket's answer (terminal tabs, verse-lsp): `upgrade` (its 101) with the
/// offered `protocol` (`crate::offered_secret_protocol`) echoed, or, while the guard is on
/// and `protocol` lacks the secret, Err with a 401 to write before closing the socket.
pub fn socket_answer(upgrade: String, protocol: Option<&str>) -> Result<String, String> {
    socket_answer_with(upgrade, protocol, LOCAL_SECRET.get().map(String::as_str))
}

fn socket_answer_with(upgrade: String, protocol: Option<&str>, secret: Option<&str>) -> Result<String, String> {
    if let Some(secret) = secret {
        if !protocol.and_then(|p| p.strip_prefix(SECRET_PROTOCOL)).is_some_and(|given| same_secret(given, secret)) {
            return Err(format!("HTTP/1.1 401 Unauthorized\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{REFUSED}", REFUSED.len()));
        }
    }
    Ok(crate::echo_protocol(upgrade, protocol))
}

/// A refused call's error (`server::REFUSED`): it names the header, so a forgotten caller
/// shows up in its first test run.
pub const REFUSED: &str = "unauthorized: this PC's callers send the x-ducky-local-secret header (websockets: the ducky-secret.<secret> protocol), read from <app data>/run/local_secret";

/// The launcher's secret for [`require_local_secret`] at start (`server::secret_if_required`),
/// on every OS: any browser page can POST to or open a websocket on 127.0.0.1, so being on
/// this PC vouches for nobody. None only before the launcher wrote it.
pub fn secret_if_required() -> Option<String> {
    crate::local_secret()
}

/// `server::REQUIRE_SECRET_PATH`: the UI port's switch for its own guard.
pub const REQUIRE_SECRET_PATH: &str = "/__require_secret";

/// `sandbox::local_servers::FirstAllow` (S2.5g): the first "Allow local servers" turns the
/// guard on here at once, then on the UI port. No confirmation from the UI port refuses the
/// Allow; this side stays on either way (never off in a run).
/// ponytail: a blocking 5 s socket on the caller's thread, once per run at most.
pub fn switch_on_now() -> Result<(), String> {
    let secret = crate::local_secret().ok_or("Ducky's local secret is missing (restart Ducky), so local servers stay off.")?;
    require_local_secret(secret.clone());
    let port = crate::workflows::nodes::files::page_port(&crate::app_data_dir());
    confirm_ui_port(port, &secret)
}

/// `POST /__require_secret` on Ducky's UI port with the secret header; Ok only on its 200.
fn confirm_ui_port(port: i64, secret: &str) -> Result<(), String> {
    use std::io::{Read, Write};
    let fail = |why: String| format!("Ducky's page server did not switch its guard on ({why}), so local servers stay off.");
    let port = u16::try_from(port).map_err(|_| fail(format!("no port {port}")))?;
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream = std::net::TcpStream::connect_timeout(&addr, Duration::from_secs(3)).map_err(|e| fail(e.to_string()))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let ask = format!("POST {REQUIRE_SECRET_PATH} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n{SECRET_HEADER}: {secret}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
    stream.write_all(ask.as_bytes()).map_err(|e| fail(e.to_string()))?;
    let mut answer = String::new();
    let _ = stream.read_to_string(&mut answer);
    match answer.split(' ').nth(1) {
        Some("200") => Ok(()),
        code => Err(fail(format!("answered {}", code.unwrap_or("nothing")))),
    }
}

fn has_secret(headers: &HeaderMap) -> bool {
    carries_secret(headers, LOCAL_SECRET.get().map(String::as_str))
}

/// True for a caller this backend may answer: this PC or a signed-in remote browser, and
/// a browser's Origin (when it sends one) is that same host, so no other site's page can
/// call in (`panel_httpd.request_is_authorized`, `webview.panel_post_origin_allowed`).
fn caller_ok(headers: &HeaderMap) -> bool {
    signed_in(headers) && same_origin(headers)
}

/// A browser's Origin, when it sends one, is the request's own Host: no other site's page.
fn same_origin(headers: &HeaderMap) -> bool {
    let header = |name: &str| headers.get(name).and_then(|h| h.to_str().ok()).map(|h| h.trim().to_lowercase());
    let same_host = |origin: String| origin.split_once("://").is_some_and(|(_, at)| Some(at) == header("host").as_deref());
    !headers.contains_key("origin") || header("origin").is_some_and(same_host)
}

/// What every entry outside [`call`] checks first (`/__panel_rpc`, `/__panel_open_files`,
/// `/__panel_events`, `/__panel_event`, `/__panel_shared_mcp`): the launcher's secret, and no
/// other site's Origin. A page elsewhere can POST `text/plain` here with no CORS preflight.
pub(crate) fn trusted(headers: &HeaderMap) -> bool {
    trusted_with(headers, LOCAL_SECRET.get().map(String::as_str))
}

fn trusted_with(headers: &HeaderMap, secret: Option<&str>) -> bool {
    carries_secret(headers, secret) && same_origin(headers)
}

/// The page's file routes (`files::serve`): this PC's Host, or the secret (the UI port adds
/// it to a signed-in phone's request). A DNS-rebinding page names its own Host and has none.
pub(crate) fn may_read_files(headers: &HeaderMap) -> bool {
    may_read_files_with(headers, LOCAL_SECRET.get().map(String::as_str))
}

fn may_read_files_with(headers: &HeaderMap, secret: Option<&str>) -> bool {
    host_is_local(headers) || (secret.is_some() && carries_secret(headers, secret))
}

impl Reach {
    fn name(self) -> &'static str {
        match self {
            Reach::Anyone => "anyone",
            Reach::ThisPc => "this_pc",
            Reach::Window => "window",
        }
    }
}

/// `GET /__rs/api/methods`: each method here and who may reach it. For the parity tests,
/// which hold it against the Python backend's deny lists.
pub async fn reaches(State(api): State<Arc<Api>>) -> Json<Value> {
    Json(api.methods.iter().map(|(name, method)| (name.to_string(), Value::from(method.reach.name()))).collect::<Map<_, _>>().into())
}

/// `requests.clean_request_id`: the caller's id for this request, or none.
fn request_id(headers: &HeaderMap, payload: &Value) -> Option<String> {
    let header = headers.get("x-ducky-request-id").and_then(|h| h.to_str().ok()).unwrap_or_default();
    let raw = match (header, &payload["request_id"]) {
        ("", Value::String(text)) => text.clone(),
        ("", Value::Number(n)) => n.to_string(),
        (header, _) => header.to_string(),
    };
    let id = raw.trim();
    let ok = (1..=96).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || b"._:-".contains(&b));
    ok.then(|| id.to_string())
}

fn refused(status: StatusCode, error: &str) -> (StatusCode, Json<Value>) {
    (status, Json(json!({"ok": false, "error": error})))
}

/// `work` as its own task; a panic in it is an answer too.
async fn finished(work: impl Future<Output = Outcome> + Send + 'static) -> Outcome {
    tokio::spawn(work).await.unwrap_or_else(|e| Err(crate::panicked(e)))
}

impl Api {
    pub fn new(repos: Arc<Repos>, methods: HashMap<&'static str, Method>) -> Arc<Api> {
        let api = Arc::new_cyclic(|me| Api { repos, shared: Arc::default(), push: Push::default(), methods, ledger: Mutex::default(), me: me.clone() });
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            rt.spawn(file_history_housekeeping(Arc::downgrade(&api)));
            rt.spawn(super::health::auto_heal_ticker(Arc::downgrade(&api)));
        }
        api
    }

    /// The methods only Ducky's own window may call, sorted (the launcher routes these here).
    pub fn window_methods(&self) -> Vec<&'static str> {
        let mut names: Vec<_> = self.methods.iter().filter(|(_, m)| m.reach == Reach::Window).map(|(name, _)| *name).collect();
        names.sort_unstable();
        names
    }

    /// One call the launcher wrote to this process's stdin: only the launcher holds that pipe,
    /// so this is Ducky's own window and every reach is open. Never reachable over HTTP.
    pub async fn call_from_launcher(self: &Arc<Self>, method: &str, args: &Value) -> Result<Value, String> {
        let found = self.methods.get(method).ok_or_else(|| "method not allowed".to_string())?;
        let args = named(method, Some(args))?;
        let (api, run, method) = (Arc::clone(self), found.run, method.to_string());
        let work = async move { api.shared.call(&method, &args, || run(Arc::clone(&api), args.clone())).await };
        finished(work).await.map(Arc::unwrap_or_clone)
    }

    /// This API, for a task that outlives the call starting it.
    pub fn handle(&self) -> Option<Arc<Api>> {
        self.me.upgrade()
    }

    /// Send `events` to the windows, dropping the kept answers each one makes stale.
    pub fn publish(&self, events: Vec<Value>) {
        for event in &events {
            self.shared.on_push(event["type"].as_str().unwrap_or_default());
        }
        self.push.publish(events);
    }

    fn ledger(&self) -> std::sync::MutexGuard<'_, Ledger> {
        self.ledger.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// What the answers kept for a resend take, for the memory report.
    pub fn held_answers(&self) -> usize {
        self.ledger().rows.values().map(|row| row.bytes).sum()
    }

    /// `work`'s answer, run once per request id; true when this caller did not run it.
    async fn once(self: &Arc<Self>, id: &str, work: impl Future<Output = Outcome> + Send + 'static, wait: Duration) -> (Outcome, bool) {
        let (mut answer, owner) = {
            let mut ledger = self.ledger();
            ledger.prune();
            match ledger.rows.get(id) {
                Some(row) => (row.answer.clone(), false),
                None => {
                    let (done, answer) = watch::channel(None);
                    ledger.rows.insert(id.to_string(), Row { answer: answer.clone(), done_at: None, bytes: 0 });
                    ledger.order.push_back(id.to_string());
                    let (api, id) = (Arc::clone(self), id.to_string());
                    tokio::spawn(async move {
                        let out = finished(work).await;
                        let bytes = out.as_ref().map_or(0, |value| super::push::size(value));
                        let mut ledger = api.ledger();
                        match (&out, ledger.rows.get_mut(&id)) {
                            (Ok(_), Some(row)) => (row.done_at, row.bytes) = (Some(Instant::now()), bytes),
                            // A failed call may be tried again for real.
                            _ => {
                                ledger.rows.remove(&id);
                                ledger.order.retain(|kept| *kept != id);
                            }
                        }
                        ledger.prune();
                        drop(ledger);
                        done.send_replace(Some(out));
                    });
                    (answer, true)
                }
            }
        };
        let answered = async { answer.wait_for(Option::is_some).await.ok().and_then(|out| out.clone()) };
        let out = match tokio::time::timeout(if owner { Duration::MAX } else { wait }, answered).await {
            Ok(out) => out.unwrap_or_else(|| Err("the call ended without an answer".to_string())),
            Err(_) => Err("request still running".to_string()),
        };
        (out, !owner)
    }
}

/// The first file-history pass waits this long after start, off the window's first calls.
const HISTORY_PRUNE_FIRST: Duration = Duration::from_secs(60);
const HISTORY_PRUNE_EVERY: Duration = Duration::from_secs(24 * 3600);
/// A pass that freed more than this asks the next start to rebuild ducky.db.
const VACUUM_AFTER_FREED_BYTES: i64 = 100 * 1024 * 1024;

/// File texts from before they were compressed, compressed now, a small batch at a time with a
/// pause between, so a chat's save never waits for it. Nothing left: one quick look a day.
async fn pack_old_texts(api: &Weak<Api>) {
    let mut after = String::new();
    loop {
        let Some(alive) = api.upgrade() else { return };
        let Ok(store) = alive.repos.store().await else { return };
        // A batch that errs is tried again tomorrow.
        match crate::store::ledger::pack_old_blobs(store, after).await {
            Ok((last, _)) if !last.is_empty() => after = last,
            _ => return,
        }
        drop(alive);
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

/// Every project's change journal pruned and its stored file text capped
/// (`Ledger::prune_all`), a minute after start and then daily; while this API lives.
async fn file_history_housekeeping(api: Weak<Api>) {
    tokio::time::sleep(HISTORY_PRUNE_FIRST).await;
    loop {
        let Some(alive) = api.upgrade() else { return };
        if let Ok(store) = alive.repos.store().await {
            let ledger = crate::files::journal::Ledger::new(store.clone(), tokio::runtime::Handle::current());
            let folder = alive.repos.data_dir().to_path_buf();
            // Housekeeping never fails anything: a pass that errs is tried tomorrow.
            let _ = tokio::task::spawn_blocking(move || {
                let freed = ledger.prune_all(30, 300).ok().and_then(|out| out["freed_bytes"].as_i64()).unwrap_or(0);
                if freed > VACUUM_AFTER_FREED_BYTES {
                    let _ = crate::store::backups::request_vacuum(&folder);
                }
            })
            .await;
        }
        drop(alive);
        pack_old_texts(&api).await;
        tokio::time::sleep(HISTORY_PRUNE_EVERY).await;
    }
}

pub async fn call(
    State(api): State<Arc<Api>>,
    Path(method): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> (StatusCode, Json<Value>) {
    if !has_secret(&headers) {
        return refused(StatusCode::UNAUTHORIZED, REFUSED);
    }
    if !caller_ok(&headers) {
        return refused(StatusCode::FORBIDDEN, "forbidden");
    }
    let method = method.trim().trim_matches('/').to_string();
    // The name first: a body that is no JSON then tells a method served here (400) from one
    // that is not (404) without running it (`test_no_orphan_methods.py`, on the shipped app).
    let Some(found) = api.methods.get(method.as_str()) else {
        return refused(StatusCode::NOT_FOUND, "method not allowed");
    };
    let payload = match body.is_empty() {
        true => Value::Null,
        false => match serde_json::from_slice(&body) {
            Ok(payload) => payload,
            Err(_) => return refused(StatusCode::BAD_REQUEST, "bad request"),
        },
    };
    if found.reach == Reach::Window || (found.reach == Reach::ThisPc && !host_is_local(&headers)) {
        return refused(StatusCode::FORBIDDEN, "method not allowed");
    }
    let args = payload.as_object().map(|body| body.get("args").unwrap_or(&payload));
    let id = request_id(&headers, &payload);
    // A resend replays its own call's answer only: the same id sent to another method, or
    // from another Host (a phone, the website), runs fresh instead of reading that answer.
    let host = headers.get("host").and_then(|h| h.to_str().ok()).unwrap_or_default().trim().to_lowercase();
    let replay_key = id.as_ref().map(|id| format!("{method}\0{host}\0{id}"));
    let run = found.run;
    let traced = method.clone();
    let work = {
        let (api, args) = (Arc::clone(&api), named(&method, args));
        async move {
            let args = args?;
            api.shared.call(&method, &args, || run(Arc::clone(&api), args.clone())).await
        }
    };
    let started = Instant::now();
    let (out, replayed) = match &replay_key {
        Some(key) => api.once(key, work, RESEND_WAIT).await,
        None => (finished(work).await, false),
    };
    // What `ducky_perf_report` names when the window lags: every call goes in its ring
    // (memory only), a slow one also becomes a row on the perf timer.
    crate::perf::trace("panel_call", &traced, started.elapsed().as_secs_f64() * 1000.0, json!({}));
    match out {
        Err(error) => refused(StatusCode::OK, &error),
        Ok(result) => {
            // ponytail: a shared answer is copied per caller; answer from the kept bytes
            // if a profile ever shows this copy.
            let mut reply = json!({"ok": true, "result": Arc::unwrap_or_clone(result)});
            if let Some(id) = id {
                reply["request_id"] = id.into();
                reply["replayed"] = replayed.into();
            }
            (StatusCode::OK, Json(reply))
        }
    }
}

/// `GET /__panel_events?since=N`: a window's long-poll.
pub async fn events(State(api): State<Arc<Api>>, headers: HeaderMap, uri: Uri) -> (StatusCode, Json<Value>) {
    if !trusted(&headers) {
        return refused(StatusCode::UNAUTHORIZED, REFUSED);
    }
    if !signed_in(&headers) {
        return refused(StatusCode::FORBIDDEN, "forbidden");
    }
    let since = uri.query().and_then(|q| q.split('&').find_map(|pair| pair.strip_prefix("since=")));
    let since = since.and_then(|n| n.trim().parse::<i64>().ok()).map_or(0, |n| n.max(0) as u64);
    // head: the newest event when the poll arrived. A page that just loaded replays the
    // backlog up to its first head as history, not live.
    let head = api.push.head();
    let page = api.push.poll(since, POLL_WAIT).await;
    (StatusCode::OK, Json(json!({"cursor": page.cursor, "events": page.events, "head": head})))
}

/// `POST /__panel_shared_mcp` (`panel_httpd`): an agent's adapter found no shared tool server,
/// so the app starts it as its own child (`passthrough::start_daemon`). Missing here, it was a
/// 404 and agents' tools came back only when a new chat started one (S9.23).
pub async fn shared_mcp(State(api): State<Arc<Api>>, headers: HeaderMap) -> Result<Json<Value>, StatusCode> {
    if !trusted(&headers) {
        return Err(StatusCode::UNAUTHORIZED);
    }
    if !host_is_local(&headers) {
        return Err(StatusCode::FORBIDDEN);
    }
    let settings = crate::api::settings::load(&api).await.map(|loaded| loaded.fields).unwrap_or_default();
    Ok(Json(crate::mcp::passthrough::start_daemon(&settings, &crate::app_data_dir()).await))
}

/// `POST /__panel_event`: another process on this PC (an agent's MCP bridge) publishes
/// one event or a list of them. A notification among them is this process's to show.
pub async fn publish(State(api): State<Arc<Api>>, headers: HeaderMap, body: Bytes) -> StatusCode {
    if !trusted(&headers) {
        return StatusCode::UNAUTHORIZED;
    }
    if !host_is_local(&headers) {
        return StatusCode::FORBIDDEN;
    }
    let events = match serde_json::from_slice(&body) {
        Ok(Value::Array(events)) => events,
        Ok(event) => vec![event],
        Err(_) => return StatusCode::BAD_REQUEST,
    };
    api.publish(events.into_iter().filter(|event| event.is_object() && !crate::notify::forwarded(event)).collect());
    StatusCode::NO_CONTENT
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    static RUNS: AtomicUsize = AtomicUsize::new(0);

    /// Answers its arguments and how many runs there were.
    fn echo(_api: Arc<Api>, args: Map<String, Value>) -> Answer {
        Box::pin(async move { Ok(json!({"args": args, "run": RUNS.fetch_add(1, Ordering::SeqCst) + 1})) })
    }

    fn raises(_api: Arc<Api>, _args: Map<String, Value>) -> Answer {
        Box::pin(async { Err("boom".to_string()) })
    }

    static SLOW_RUNS: AtomicUsize = AtomicUsize::new(0);
    static FLAKY_RUNS: AtomicUsize = AtomicUsize::new(0);

    fn slow(_api: Arc<Api>, _args: Map<String, Value>) -> Answer {
        Box::pin(async {
            tokio::time::sleep(Duration::from_millis(150)).await;
            Ok(json!(SLOW_RUNS.fetch_add(1, Ordering::SeqCst) + 1))
        })
    }

    /// Fails the first time.
    fn flaky(_api: Arc<Api>, _args: Map<String, Value>) -> Answer {
        Box::pin(async {
            match FLAKY_RUNS.fetch_add(1, Ordering::SeqCst) {
                0 => Err("not yet".to_string()),
                n => Ok(json!(n + 1)),
            }
        })
    }

    fn api() -> Arc<Api> {
        let method = |run: Run, reach| Method { run, reach };
        let methods = HashMap::from([
            ("agent_send", method(echo, Reach::Anyone)),
            ("save_workflow", method(echo, Reach::Anyone)),
            ("rename_conversation", method(raises, Reach::Anyone)),
            ("open_skill_pack_folder", method(slow, Reach::Anyone)),
            ("delete_conversation", method(flaky, Reach::Anyone)),
            ("list_workflows", method(echo, Reach::Anyone)),
            ("start_verse_lsp", method(echo, Reach::ThisPc)),
            ("pick_project_path", method(echo, Reach::Window)),
        ]);
        assert!(methods.keys().all(|name| in_contract(name)));
        Api::new(Arc::new(Repos::new(std::env::temp_dir())), methods)
    }

    fn headers(pairs: &[(&'static str, &str)]) -> HeaderMap {
        pairs.iter().map(|(name, value)| (axum::http::HeaderName::from_static(name), value.parse().unwrap())).collect()
    }

    /// A call from a page on this PC, unless `headers` name another Host.
    async fn post(api: &Arc<Api>, method: &str, mut headers: HeaderMap, body: Value) -> (u16, Value) {
        if !headers.contains_key("host") {
            headers.insert("host", "127.0.0.1:8765".parse().unwrap());
        }
        let body = if body.is_null() { Bytes::new() } else { Bytes::from(body.to_string()) };
        let (status, Json(reply)) = call(State(Arc::clone(api)), Path(method.to_string()), headers, body).await;
        (status.as_u16(), reply)
    }

    /// A one-shot UI port answering `status`; gives back the request it got.
    fn fake_ui_port(status: u16) -> (u16, std::thread::JoinHandle<String>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = std::thread::spawn(move || {
            let (mut c, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            let n = c.read(&mut buf).unwrap();
            let _ = write!(c, "HTTP/1.1 {status} X\r\nContent-Length: 0\r\n\r\n");
            String::from_utf8_lossy(&buf[..n]).to_string()
        });
        (port, seen)
    }

    #[test]
    fn the_first_allow_switches_both_servers_on() {
        // The backend's half of the ask (the UI port's: `server` `the_first_allow_switches_both_servers_on`).
        let (port, seen) = fake_ui_port(200);
        assert_eq!(confirm_ui_port(i64::from(port), "s3cret"), Ok(()));
        let ask = seen.join().unwrap().to_lowercase();
        assert!(ask.starts_with("post /__require_secret "));
        assert!(ask.contains("x-ducky-local-secret: s3cret\r\n"));
    }

    #[test]
    fn an_unconfirmed_ui_server_refuses_the_allow() {
        let (port, seen) = fake_ui_port(401);
        let err = confirm_ui_port(i64::from(port), "s3cret").unwrap_err();
        assert!(err.contains("local servers stay off") && !err.contains("s3cret"), "{err}");
        seen.join().unwrap();
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        assert!(confirm_ui_port(i64::from(closed), "s3cret").is_err());
        assert!(confirm_ui_port(0x1_0000, "s3cret").is_err());
    }

    #[test]
    fn a_refusal_names_the_header() {
        assert!(REFUSED.contains(SECRET_HEADER) && REFUSED.contains(SECRET_PROTOCOL));
    }

    #[test]
    fn a_required_secret_is_checked_in_its_header_or_a_websocket_protocol() {
        let none = headers(&[]);
        assert!(carries_secret(&none, None), "nothing required, nothing needed");
        assert!(!carries_secret(&none, Some("s3cret")));
        assert!(!carries_secret(&headers(&[("x-ducky-remote-signed-in", "1")]), Some("s3cret")), "the remote mark alone is not enough");
        assert!(!carries_secret(&headers(&[("x-ducky-local-secret", "s3cres")]), Some("s3cret")));
        assert!(carries_secret(&headers(&[("x-ducky-local-secret", "s3cret")]), Some("s3cret")));
        assert!(carries_secret(&headers(&[("sec-websocket-protocol", "chat, ducky-secret.s3cret")]), Some("s3cret")));
    }

    #[test]
    fn a_trusted_entry_wants_the_secret_and_no_other_sites_origin() {
        let s = Some("s3cret");
        assert!(trusted_with(&headers(&[("x-ducky-local-secret", "s3cret")]), s), "secret, no Origin (rpc.py, the hand-off)");
        assert!(!trusted_with(&headers(&[]), s), "no secret");
        let evil = [("x-ducky-local-secret", "s3cret"), ("host", "127.0.0.1:8765"), ("origin", "https://evil.example")];
        assert!(!trusted_with(&headers(&evil), s), "another site's page");
        let own = [("x-ducky-local-secret", "s3cret"), ("host", "127.0.0.1:8765"), ("origin", "http://127.0.0.1:8765")];
        assert!(trusted_with(&headers(&own), s), "the page itself");
    }

    #[test]
    fn files_answer_this_pcs_host_or_the_secret() {
        let s = Some("s3cret");
        assert!(may_read_files_with(&headers(&[("host", "127.0.0.1:8765")]), s));
        assert!(!may_read_files_with(&headers(&[("host", "evil.example:8765")]), s), "a rebinding page");
        assert!(!may_read_files_with(&headers(&[("host", "evil.example:8765")]), None));
        assert!(may_read_files_with(&headers(&[("host", "pc.example"), ("x-ducky-local-secret", "s3cret")]), s), "a phone the UI port vouched for");
    }

    #[test]
    fn every_entry_outside_call_checks_trusted_first() {
        let code = |source: &'static str| &source[..source.find("\nmod tests {").expect("the tests module")];
        let sources = [code(include_str!("router.rs")), code(include_str!("../lib.rs"))];
        let entries = ["pub async fn events(", "pub async fn shared_mcp(", "pub async fn publish(", "async fn open_files(", "async fn panel_rpc(", "async fn panel_rpc_leg("];
        for entry in entries {
            let source = sources.iter().find(|s| s.contains(entry)).unwrap_or_else(|| panic!("{entry} moved"));
            let body = &source[source.find(entry).unwrap()..];
            let first_if = body.find("if !").unwrap_or_else(|| panic!("{entry}: no check"));
            assert!(body[first_if..].starts_with("if !trusted(&headers)") || body[first_if..].starts_with("if !api::router::trusted(&headers)"), "{entry}: trusted is not its first check");
        }
    }

    #[test]
    fn a_hand_made_socket_upgrades_only_with_the_secret_protocol() {
        let upgrade = || "HTTP/1.1 101 Switching Protocols\r\nSec-WebSocket-Accept: k\r\n\r\n".to_string();
        let refused = |answer: Result<String, String>| answer.is_err_and(|a| a.starts_with("HTTP/1.1 401 ") && a.ends_with(REFUSED));
        assert!(refused(socket_answer_with(upgrade(), None, Some("s3cret"))), "no protocol");
        assert!(refused(socket_answer_with(upgrade(), Some("ducky-secret.s3cres"), Some("s3cret"))), "wrong secret");
        assert!(refused(socket_answer_with(upgrade(), Some("ducky-secret.s3cret0"), Some("s3cret"))), "longer secret");
        assert!(refused(socket_answer_with(upgrade(), Some("s3cret"), Some("s3cret"))), "no ducky-secret. prefix");
        let ok = socket_answer_with(upgrade(), Some("ducky-secret.s3cret"), Some("s3cret")).unwrap();
        assert!(ok.starts_with("HTTP/1.1 101 ") && ok.contains("\r\nSec-WebSocket-Protocol: ducky-secret.s3cret\r\n"), "{ok}");
        assert_eq!(socket_answer_with(upgrade(), None, None).unwrap(), upgrade(), "guard off: as before");
    }

    #[tokio::test]
    async fn the_envelope_is_pythons() {
        let api = api();
        let none = HeaderMap::new;
        assert_eq!(post(&api, "no_such_method", none(), json!({"args": []})).await, (404, json!({"ok": false, "error": "method not allowed"})));
        assert_eq!(post(&api, "rename_conversation", none(), json!({"args": ["c", "t"]})).await, (200, json!({"ok": false, "error": "boom"})));
        let (status, reply) = post(&api, "agent_send", none(), json!({"args": ["a", "b", "hi"]})).await;
        assert_eq!((status, &reply["ok"], reply.as_object().unwrap().len()), (200, &json!(true), 2), "{reply}");
        let local = headers(&[("host", "localhost")]);
        let (status, Json(reply)) = call(State(Arc::clone(&api)), Path("agent_send".into()), local, Bytes::from("{not json")).await;
        assert_eq!((status.as_u16(), &reply["ok"]), (400, &json!(false)));
    }

    #[tokio::test]
    async fn each_window_call_goes_in_the_perf_report() {
        // A fast method: the slow one's run count belongs to the resend tests.
        let api = api();
        let (status, _) = post(&api, "list_workflows", HeaderMap::new(), Value::Null).await;
        assert_eq!(status, 200);
        let took = crate::api::reports::perf::longest("panel_call", "list_workflows").expect("the call is in the perf ring");
        assert!(took >= 0.0);
    }

    #[tokio::test]
    async fn arguments_reach_the_method_by_name() {
        let api = api();
        let sent = |body: Value| {
            let api = Arc::clone(&api);
            async move { post(&api, "agent_send", HeaderMap::new(), body).await.1 }
        };
        let by_name = json!({"sender": "a", "to": "b", "message": "hi"});
        assert_eq!(sent(json!({"args": ["a", "b", "hi"]})).await["result"]["args"], by_name);
        assert_eq!(sent(json!({"args": {"message": "hi", "to": "b", "sender": "a", "unknown": 1}})).await["result"]["args"], by_name);
        // No "args": the body is the arguments.
        assert_eq!(sent(by_name.clone()).await["result"]["args"], by_name);
        assert_eq!(sent(json!({"args": ["a", "b", "hi", true]})).await["result"]["args"]["expect_reply"], true);
        assert_eq!(sent(json!({"args": {"sender": "a", "message": "hi"}})).await, json!({"ok": false, "error": "missing argument: to"}));
        assert_eq!(sent(json!({"args": ["a"]})).await["error"], "agent_send() missing 1 required positional argument: 'to'");
        assert_eq!(sent(Value::Null).await["error"], "agent_send() missing 1 required positional argument: 'sender'");
        assert_eq!(sent(json!({"args": [1, 2, 3, 4, 5, 6]})).await["error"], "agent_send() takes 5 positional arguments but 6 were given");
        // `**extra` takes nothing by name, and a method with only defaults needs no body.
        let (_, reply) = post(&api, "save_workflow", HeaderMap::new(), Value::Null).await;
        assert_eq!(reply["result"]["args"], json!({}));
    }

    #[tokio::test]
    async fn the_launchers_pipe_reaches_window_methods_that_http_refuses() {
        let api = api();
        assert_eq!(api.window_methods(), ["pick_project_path"]);
        assert_eq!(post(&api, "pick_project_path", HeaderMap::new(), json!({"args": []})).await.0, 403);
        let out = api.call_from_launcher("pick_project_path", &json!([])).await.unwrap();
        assert_eq!(out["args"], json!({}));
        assert!(api.call_from_launcher("pick_project_path", &json!([1])).await.unwrap_err().contains("positional"));
        assert_eq!(api.call_from_launcher("no_such_method", &json!([])).await, Err("method not allowed".into()));
        assert_eq!(api.call_from_launcher("rename_conversation", &json!(["c", "t"])).await, Err("boom".into()));
    }

    #[tokio::test]
    async fn a_method_answers_only_the_callers_it_may_reach() {
        let api = api();
        let denied = (403, json!({"ok": false, "error": "method not allowed"}));
        let forbidden = (403, json!({"ok": false, "error": "forbidden"}));
        for host in ["127.0.0.1:8765", "localhost", "[::1]:8765", "LOCALHOST:1"] {
            assert_eq!(post(&api, "start_verse_lsp", headers(&[("host", host)]), Value::Null).await.0, 200, "{host}");
            assert_eq!(post(&api, "pick_project_path", headers(&[("host", host)]), Value::Null).await, denied, "{host}");
        }
        // Not this PC: the Python backend's to answer, it knows who is signed in.
        for host in ["pc.uefnducky.org", "192.168.1.20:8765", "127.0.0.1.evil.org", ""] {
            assert_eq!(post(&api, "agent_send", headers(&[("host", host)]), json!(["a", "b", "c"])).await, forbidden, "{host}");
            let Json(page) = events(State(Arc::clone(&api)), headers(&[("host", host)]), "/__panel_events".parse().unwrap()).await.1;
            assert_eq!(page["ok"], false, "{host}");
        }
        let (status, _) = call(State(Arc::clone(&api)), Path("agent_send".into()), HeaderMap::new(), Bytes::new()).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "no Host");
    }

    #[tokio::test]
    async fn another_sites_page_cannot_call_in() {
        let api = api();
        let from = |origin: &str| headers(&[("host", "127.0.0.1:8765"), ("origin", origin)]);
        for origin in ["http://127.0.0.1:8765", "HTTP://127.0.0.1:8765 "] {
            assert_eq!(post(&api, "agent_send", from(origin), json!(["a", "b", "c"])).await.0, 200, "{origin}");
        }
        for origin in ["null", "", "https://evil.org", "http://127.0.0.1:9999", "http://localhost:8765", "http://127.0.0.1:8765.evil.org"] {
            assert_eq!(post(&api, "agent_send", from(origin), json!(["a", "b", "c"])).await.0, 403, "{origin}");
        }
        let Json(table) = reaches(State(Arc::clone(&api))).await;
        assert_eq!((&table["agent_send"], &table["start_verse_lsp"], &table["pick_project_path"]), (&json!("anyone"), &json!("this_pc"), &json!("window")));
    }

    #[tokio::test]
    async fn a_request_id_replays_only_its_own_method_and_host() {
        let api = api();
        let id = |host: &str| headers(&[("x-ducky-request-id", "same-id"), ("host", host)]);
        let (_, first) = post(&api, "agent_send", id("127.0.0.1:8765"), json!({"args": ["a", "b", "hi"]})).await;
        let (_, other) = post(&api, "save_workflow", id("127.0.0.1:8765"), Value::Null).await;
        assert_eq!((&first["replayed"], &other["replayed"]), (&json!(false), &json!(false)), "{other}");
        assert_ne!(first["result"]["run"], other["result"]["run"]);
        let (_, elsewhere) = post(&api, "agent_send", id("localhost:8765"), json!({"args": ["a", "b", "hi"]})).await;
        assert_eq!(elsewhere["replayed"], json!(false), "another Host runs fresh");
        let (_, again) = post(&api, "agent_send", id("127.0.0.1:8765"), json!({"args": ["a", "b", "hi"]})).await;
        assert_eq!((&again["replayed"], &again["result"]), (&json!(true), &first["result"]));
    }

    #[tokio::test]
    async fn a_request_id_runs_the_call_once() {
        let api = api();
        let id = |id: &str| headers(&[("x-ducky-request-id", id)]);
        let args = json!({"args": ["a", "b", "hi"]});
        let (_, first) = post(&api, "agent_send", id("req-1"), args.clone()).await;
        let (_, again) = post(&api, "agent_send", id("req-1"), args.clone()).await;
        assert_eq!((&first["request_id"], &first["replayed"]), (&json!("req-1"), &json!(false)));
        assert_eq!((&again["result"], &again["replayed"]), (&first["result"], &json!(true)));
        // The id may come in the body; another id, a bad id and no id each run for real.
        let in_body = json!({"args": ["a", "b", "hi"], "request_id": "req-1"});
        assert_eq!(post(&api, "agent_send", HeaderMap::new(), in_body).await.1["replayed"], true);
        let (_, other) = post(&api, "agent_send", id("req-2"), args.clone()).await;
        assert_ne!(other["result"]["run"], first["result"]["run"]);
        let (_, bad) = post(&api, "agent_send", id("has space"), args.clone()).await;
        assert_eq!((bad.get("request_id"), bad["result"]["run"] != other["result"]["run"]), (None, true));
        assert_eq!(post(&api, "agent_send", id(&"x".repeat(97)), args).await.1.get("replayed"), None);
    }

    #[tokio::test]
    async fn a_resend_joins_the_run_and_a_failed_call_runs_again() {
        let api = api();
        let id = |id: &str| headers(&[("x-ducky-request-id", id)]);
        let body = json!({"args": ["c"]});
        let (first, resend) =
            tokio::join!(post(&api, "open_skill_pack_folder", id("slow"), body.clone()), post(&api, "open_skill_pack_folder", id("slow"), body.clone()));
        assert_eq!((first.1["result"].clone(), first.1["replayed"].clone()), (json!(1), json!(false)));
        assert_eq!((resend.1["result"].clone(), resend.1["replayed"].clone()), (json!(1), json!(true)));
        assert_eq!(SLOW_RUNS.load(Ordering::SeqCst), 1);

        assert_eq!(post(&api, "delete_conversation", id("flaky"), body.clone()).await.1, json!({"ok": false, "error": "not yet"}));
        let (_, retry) = post(&api, "delete_conversation", id("flaky"), body).await;
        assert_eq!((&retry["result"], &retry["replayed"]), (&json!(2), &json!(false)));
        assert_eq!(api.ledger().order.len(), 2);
    }

    #[tokio::test]
    async fn a_resend_gives_up_on_a_run_that_is_still_going_and_the_run_still_finishes() {
        let api = api();
        let work = || async {
            tokio::time::sleep(Duration::from_millis(120)).await;
            Ok(Arc::new(json!("done")))
        };
        let owner = tokio::spawn({
            let api = Arc::clone(&api);
            async move { api.once("r", work(), RESEND_WAIT).await }
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(api.once("r", work(), Duration::from_millis(10)).await, (Err("request still running".to_string()), true));
        // The caller that started it leaves; the run finishes and a resend gets its answer.
        owner.abort();
        assert_eq!(api.once("r", work(), RESEND_WAIT).await, (Ok(Arc::new(json!("done"))), true));
    }

    #[tokio::test]
    async fn the_ledger_forgets_the_oldest_past_its_limit() {
        let api = api();
        for n in 0..MAX_KEPT + 10 {
            api.once(&format!("id-{n}"), async { Ok(Arc::new(Value::Null)) }, RESEND_WAIT).await.0.unwrap();
        }
        let ledger = api.ledger();
        assert!(ledger.order.len() <= MAX_KEPT + 1 && ledger.rows.len() == ledger.order.len(), "{}", ledger.order.len());
        assert!(!ledger.rows.contains_key("id-0") && ledger.rows.contains_key(&format!("id-{}", MAX_KEPT + 9)));
    }

    #[tokio::test]
    async fn big_answers_kept_for_a_resend_have_a_limit_and_small_ones_stay() {
        let api = api();
        let answer = |bytes: usize| async move { Ok(Arc::new(json!("x".repeat(bytes)))) };
        api.once("write", answer(10), RESEND_WAIT).await.0.unwrap();
        for n in 0..20 {
            api.once(&format!("chat-{n}"), answer(1024 * 1024), RESEND_WAIT).await.0.unwrap();
        }
        assert!(api.held_answers() <= BIG_MAX_BYTES + 1024, "{}", api.held_answers());
        let ledger = api.ledger();
        assert!(ledger.rows.contains_key("write") && ledger.rows.contains_key("chat-19") && !ledger.rows.contains_key("chat-0"));
        assert_eq!(ledger.rows.len(), ledger.order.len());
    }

    #[tokio::test]
    async fn a_call_that_still_waits_keeps_no_old_answer_behind_it() {
        let api = api();
        let waiting = tokio::spawn({
            let api = Arc::clone(&api);
            async move { api.once("question", std::future::pending::<Outcome>(), RESEND_WAIT).await }
        });
        while api.ledger().order.is_empty() {
            tokio::task::yield_now().await;
        }
        api.once("old", async { Ok(Arc::new(Value::Null)) }, RESEND_WAIT).await.0.unwrap();
        let Some(long_ago) = Instant::now().checked_sub(KEEP + Duration::from_secs(1)) else { return };
        api.ledger().rows.get_mut("old").unwrap().done_at = Some(long_ago);
        api.ledger().prune();
        assert_eq!(api.ledger().order, ["question"]);
        waiting.abort();
    }

    #[tokio::test]
    async fn windows_poll_events_and_a_published_event_drops_stale_lists() {
        let api = api();
        let local = || headers(&[("host", "127.0.0.1:1")]);
        let (_, first) = post(&api, "list_workflows", local(), Value::Null).await;
        assert_eq!(post(&api, "list_workflows", local(), Value::Null).await.1, first, "kept for a second");
        let event = json!({"type": "project_changed", "root": "x"});
        let body = json!([event, {"type": "os_notification"}, "not an event"]).to_string();
        assert_eq!(publish(State(Arc::clone(&api)), local(), Bytes::from(body)).await, StatusCode::NO_CONTENT);
        assert_ne!(post(&api, "list_workflows", local(), Value::Null).await.1, first);

        let Json(page) = events(State(Arc::clone(&api)), local(), "/__panel_events?x=1&since=0".parse().unwrap()).await.1;
        assert_eq!(page, json!({"cursor": 1, "events": [event], "head": 1}));
        let one = Bytes::from(json!({"type": "chats_changed"}).to_string());
        assert_eq!(publish(State(Arc::clone(&api)), headers(&[("host", "evil.org")]), one.clone()).await, StatusCode::FORBIDDEN);
        assert_eq!(publish(State(Arc::clone(&api)), local(), Bytes::from("nope")).await, StatusCode::BAD_REQUEST);
        assert_eq!(publish(State(Arc::clone(&api)), local(), one).await, StatusCode::NO_CONTENT);
        let Json(page) = events(State(Arc::clone(&api)), local(), "/__panel_events?since=1".parse().unwrap()).await.1;
        assert_eq!(page, json!({"cursor": 2, "events": [{"type": "chats_changed"}], "head": 2}));
    }

    #[tokio::test]
    async fn a_body_that_is_no_json_tells_a_served_method_from_a_missing_one() {
        let api = api();
        let ask = |method: &str| call(State(Arc::clone(&api)), Path(method.to_string()), headers(&[("host", "localhost")]), Bytes::from("no json"));
        assert_eq!(ask("list_workflows").await.0, StatusCode::BAD_REQUEST);
        assert_eq!(ask("no_such_method").await.0, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn the_shared_tool_server_route_answers_this_pc_only() {
        let api = api();
        let refused = shared_mcp(State(Arc::clone(&api)), headers(&[("host", "evil.org")])).await;
        assert_eq!(refused.err(), Some(StatusCode::FORBIDDEN));
        // From this PC: an answer the adapter reads (`ok` and why), never a 404.
        let Ok(Json(out)) = shared_mcp(State(Arc::clone(&api)), headers(&[("host", "127.0.0.1:1")])).await else { panic!("refused a local caller") };
        assert!(out["ok"].is_boolean(), "{out}");
        assert!(out["ok"] == true || out["error"].is_string(), "{out}");
        // It is routed.
        let code = include_str!("../lib.rs");
        assert!(code.contains(".route(\"/__panel_shared_mcp\", post(api::router::shared_mcp))"));
    }
}
