//! The UEFN listener's HTTP client (`backend/bridge/client.py`): one POST per command, no
//! health GET or port scan first, and nothing polls it in the background
//! (`decision/no-background-uefn`). Commands go one at a time, as the listener runs them;
//! each waits as long as its own `timeout` says and holds no call that is not a
//! listener command.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU16, AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

pub const DEFAULT_PORT: u16 = 4200;
pub const REQUEST_TIMEOUT_S: f64 = 30.0;
/// The one command that may take minutes (a big model), whoever sends it.
const IMPORT: &str = "import_asset";
const IMPORT_TIMEOUT_S: f64 = 180.0;
const POST_TIMEOUT_COOLDOWN_S: f64 = 2.0;
const BUSY_RETRY_SLEEP_S: f64 = 0.15;
const BUSY_RETRY_SLEEP_MAX_S: f64 = 1.0;
const BUSY_FAIL_FAST_S: f64 = 10.0;
const CACHE_MAX_ENTRIES: usize = 256;
/// `_HEALTH_FAIL_FAST_SEC`: the lock guard's ask for the open island.
const HEALTH_FAIL_FAST_S: f64 = 0.35;

pub const BUSY_HINT: &str = "Listener busy — another editor command is still running. \
                             Call only ONE heavy editor tool per assistant message; wait for its result before the next. \
                             Never os.walk Fortnite/AppData from execute_python.";

/// `uefn_modal.SAVE_LISTENER_COMMANDS`: refused while UEFN opened the level past Verse errors.
pub const SAVE_LISTENER_COMMANDS: &[&str] = &["save_current_level", "save_all_dirty", "save_asset", "save_directory", "revision_check_in"];
pub const SKIP_SAVE_ERROR: &str = "Not saved: UEFN opened this level past Verse errors, so its Verse devices are broken in memory \
                                   and saving now would break them for good. Fix Verse and build it clean (workspace_compile_verse); \
                                   Ducky then reloads the map from disk and saving works again.";

const READ_COMMANDS: &[&str] = &[
    "ping", "status", "get_log", "get_editor_log", "get_all_actors", "get_selected_actors", "get_actor_properties",
    "list_assets", "get_asset_info", "get_selected_assets", "does_asset_exist", "search_assets", "get_project_info",
    "get_level_info", "get_viewport_camera", "revision_status",
];

fn cache_ttl(command: &str) -> Option<f64> {
    Some(match command {
        "get_project_info" => 30.0,
        "get_level_info" => 15.0,
        "does_asset_exist" => 10.0,
        "ping" => 5.0,
        "search_assets" | "list_assets" => 12.0,
        "get_all_actors" => 10.0,
        _ => return None,
    })
}

pub fn is_read_command(command: &str) -> bool {
    READ_COMMANDS.contains(&command)
}

/// A failed command, by the exception Python raises for it.
#[derive(Debug, Clone, PartialEq)]
pub enum BridgeError {
    /// `ConnectionError`: UEFN is closed or the listener is down.
    Offline(String),
    /// `RuntimeError`: the listener answered with a failure, or stayed busy.
    Failed(String),
    /// `TimeoutError`: no answer within the call's own timeout.
    Timeout(String),
}

impl BridgeError {
    pub fn kind(&self) -> &'static str {
        match self {
            BridgeError::Offline(_) => "ConnectionError",
            BridgeError::Failed(_) => "RuntimeError",
            BridgeError::Timeout(_) => "TimeoutError",
        }
    }

    pub fn message(&self) -> &str {
        match self {
            BridgeError::Offline(m) | BridgeError::Failed(m) | BridgeError::Timeout(m) => m,
        }
    }

    /// What got in the way, as the `tool.call` count's `no` word, when the text alone can't
    /// say it: a script's own error reads as anything, so "the script was wrong" and "UEFN
    /// stopped answering" (opposite fixes) looked the same. None: the text says it already.
    pub fn word(&self) -> Option<&'static str> {
        match self {
            BridgeError::Offline(_) => Some(OFFLINE),
            BridgeError::Timeout(m) if m.starts_with(CUT_OFF) => Some(OFFLINE),
            BridgeError::Timeout(_) => None,
            BridgeError::Failed(m) if m.starts_with(EDITOR_BUSY) => Some(BUSY),
            BridgeError::Failed(m) => {
                let (command, said) = failed_answer(m)?;
                // Only the listener's own first line: a script's traceback may quote anything.
                let first = said.lines().next().unwrap_or_default().to_lowercase();
                if HELD_BY.iter().any(|held| first.contains(held)) {
                    Some(BUSY)
                } else if SCRIPT_COMMANDS.contains(&command) {
                    Some(SCRIPT_ERROR)
                } else {
                    None
                }
            }
        }
    }

    /// The tool's error answer for this failure. With a [`Self::word`] it is the JSON the usage
    /// count reads its `fail` word from (`gates::fail_of`), still an error result; without one,
    /// the plain `Error executing tool` text as before.
    pub fn tool_error(&self, tool: &str) -> Value {
        match self.word() {
            Some(word) => {
                let said = json!({"ok": false, "fail": word, "error": self.message()});
                json!({"content": [{"type": "text", "text": said.to_string()}], "isError": true})
            }
            None => crate::tools::core::error(tool, self.message()),
        }
    }
}

/// `tool.call` `no` words (`usage_events.json`): the agent's script raised, UEFN went away,
/// a popup or a play session held the editor.
pub const SCRIPT_ERROR: &str = "script_error";
pub const OFFLINE: &str = "offline";
pub const BUSY: &str = "busy";

/// Commands whose failure answer is the agent's own Python raising.
const SCRIPT_COMMANDS: &[&str] = &["execute_python"];
/// A failure answer naming one of these was UEFN held up, not the command being wrong.
const HELD_BY: &[&str] = &["play session", "play in editor", "playing in editor", "pie is running", "during pie", "while pie", "modal", "popup", "dialog"];
const EDITOR_BUSY: &str = "Editor busy";
const CUT_OFF: &str = "UEFN got '";
const FAILED_AT: &str = "UEFN command '";
const FAILED_SAID: &str = "' failed: ";

/// The listener answered `command` with a failure: the words it said.
pub(crate) fn command_failed(command: &str, error: &str, traceback: &str) -> BridgeError {
    BridgeError::Failed(format!("{FAILED_AT}{command}{FAILED_SAID}{error}\n{traceback}").trim().to_string())
}

/// `(command, what the listener said)` of a [`command_failed`] message.
fn failed_answer(message: &str) -> Option<(&str, &str)> {
    message.strip_prefix(FAILED_AT)?.split_once(FAILED_SAID)
}

/// A float as Python's `str()` prints it in an f-string: `30.0`, `2.5`.
pub fn py_float(value: f64) -> String {
    if value.fract() == 0.0 && value.abs() < 1e16 {
        format!("{value:.1}")
    } else {
        format!("{value}")
    }
}

/// `blocked_call_hint` for the popups `rows` lists (`tools_window::guard::popups`): those
/// that hold the editor, by title, and what to do. "" when none does, so the failure reads
/// as before.
fn popup_hint(rows: &[serde_json::Map<String, Value>]) -> String {
    let titles: Vec<String> = rows
        .iter()
        .filter(|row| row.get("blocking") == Some(&Value::Bool(true)))
        .map(|row| row.get("title").and_then(Value::as_str).unwrap_or_default().trim().to_string())
        .filter(|title| !title.is_empty())
        .collect();
    if titles.is_empty() {
        return String::new();
    }
    let names = titles.iter().take(3).map(|title| format!("'{title}'")).collect::<Vec<_>>().join(", ");
    format!(
        " UEFN is showing a popup that holds the editor ({names}): call `uefn_popups` (a capture with its buttons numbered; \
         `uefn_window_capture` for any other UEFN window), pick the button, then `uefn_popup_press(hwnd, n)`. Do not wait it \
         out or retry the call first."
    )
}

/// [`popup_hint`] for the popups up now: the window list alone, never a question to UEFN.
async fn open_popup_hint() -> String {
    // A test never looks at the UEFN open on this PC.
    if cfg!(test) || std::env::var_os("DUCKY_TESTS_ISOLATED_APPDATA").is_some() {
        return String::new();
    }
    let rows = tokio::task::spawn_blocking(crate::tools_window::guard::popups).await.unwrap_or_default();
    popup_hint(&rows)
}

/// A call that timed out after its own `timeout`, naming the popup that holds UEFN if one does.
fn timed_out(command: &str, timeout: f64, hint: &str) -> BridgeError {
    BridgeError::Timeout(format!("Command '{command}' timed out after {}s.{hint}", py_float(timeout)))
}

pub fn offline_error(port: u16) -> BridgeError {
    BridgeError::Offline(format!(
        "UEFN isn't linked to Ducky (listener offline on port {port}): it is closed, has no island open, or lost the link. \
         If UEFN is open, call reload_listener once. Otherwise do NOT retry: skip this step and keep going with the rest. Verse file edits, workspace_list_verse_errors, digests, ducky_* and \
         blender_* work without it."
    ))
}

const NOT_RUNNING: &str = "UEFN listener is not running. Start it in UEFN: Tools → Execute Python Script → \
                           %LOCALAPPDATA%/UEFN-Ducky/listener/launch_listener.py (UEFN ForceEnablePython often \
                           skips project Content/Python/init_unreal.py). Or restart UEFN after Ducky installs \
                           Documents/UnrealEngine/Python/init_unreal.py";

pub struct Listener {
    port: AtomicU16,
    /// One command at a time (`client._listener_lock`).
    lock: tokio::sync::Mutex<()>,
    cache: Mutex<HashMap<(String, String), (Instant, Value)>>,
    /// Writes that landed: a read caches its answer only if none did since it was sent, so a
    /// read finishing after a write never puts the pre-write answer back.
    writes: AtomicU64,
    last_ok: Mutex<Option<Instant>>,
    http: reqwest::Client,
}

static LISTENER: LazyLock<Listener> = LazyLock::new(|| {
    let port = std::env::var("PORT").ok().and_then(|p| p.trim().parse().ok()).unwrap_or(DEFAULT_PORT);
    Listener::new(port)
});

/// This process's listener client.
pub fn listener() -> &'static Listener {
    &LISTENER
}

fn client_tag() -> String {
    let run = std::env::var("DUCKY_RUN_ID").unwrap_or_default();
    let run = run.trim();
    format!("panel:{}{}", std::process::id(), if run.is_empty() { String::new() } else { format!(":{run}") })
}

impl Listener {
    pub fn new(port: u16) -> Listener {
        let http = reqwest::Client::builder().no_proxy().build().unwrap_or_default();
        Listener { port: AtomicU16::new(port), lock: tokio::sync::Mutex::new(()), cache: Mutex::default(), writes: AtomicU64::new(0), last_ok: Mutex::default(), http }
    }

    pub fn port(&self) -> u16 {
        self.port.load(Ordering::Relaxed)
    }

    /// `set_port_override`: the stdio `--port`, or a test's stand-in listener.
    pub fn set_port(&self, port: u16) {
        self.port.store(port, Ordering::Relaxed);
        self.cache.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }

    /// Seconds since a command last got an answer (None: never).
    pub fn since_last_ok(&self) -> Option<f64> {
        self.last_ok.lock().unwrap_or_else(|e| e.into_inner()).map(|at| at.elapsed().as_secs_f64())
    }

    fn get(&self, port: u16, timeout: f64) -> reqwest::RequestBuilder {
        let mut req = self.http.get(format!("http://127.0.0.1:{port}")).timeout(Duration::from_secs_f64(timeout)).header("X-Ducky-Client", client_tag());
        if let Some(version) = std::env::var("UEFN_DUCKY_APP_VERSION").ok().filter(|v| !v.trim().is_empty()) {
            req = req.header("X-Ducky-Version", version.trim().to_string());
        }
        req
    }

    /// `listener_get_health`: the listener's `GET /` answer, None when it does not answer.
    pub async fn health(&self, timeout: f64) -> Option<Value> {
        let resp = self.get(self.port(), timeout).send().await.ok()?;
        serde_json::from_slice(&resp.bytes().await.ok()?).ok()
    }

    /// `listener_ping_port`.
    pub async fn ping_port(&self, port: u16, timeout: f64) -> bool {
        let Ok(resp) = self.get(port, timeout).send().await else { return false };
        let body: Value = resp.bytes().await.ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
        body["status"] == "ok"
    }

    /// Nothing accepts a connection on the listener's port. A listener that is only busy does.
    async fn nobody_listens(&self) -> bool {
        let connect = tokio::net::TcpStream::connect(("127.0.0.1", self.port()));
        matches!(tokio::time::timeout(Duration::from_secs(3), connect).await, Ok(Err(_)))
    }

    async fn busy_message(&self, command: &str) -> String {
        let health = self.health(0.5).await.unwrap_or_default();
        let current = health["current_command"].as_str().filter(|c| !c.trim().is_empty()).or_else(|| health["last_command"].as_str()).unwrap_or_default().trim().to_string();
        let running = if current.is_empty() { String::new() } else { format!(" running `{current}`") };
        let popup = open_popup_hint().await;
        format!("{EDITOR_BUSY}{running} — do not re-issue `{command}`, wait for the current command to finish. {BUSY_HINT}{popup}")
    }

    /// `_post_json_locked`: the listener's whole answer body, waiting out its 503 busy answers.
    async fn post(&self, port: u16, command: &str, params: &Value, timeout: f64) -> Result<Value, BridgeError> {
        // `bridge_version.ensure_current`: once per process, an old bridge refuses and exits.
        if !super::bridge_version::checked() {
            let role = super::bridge_version::role();
            let version = super::bridge_version::own_version();
            let current = tokio::task::spawn_blocking(move || super::bridge_version::ensure_current(role, &version, None, None)).await.unwrap_or(Ok(()));
            current.map_err(BridgeError::Failed)?;
        }
        let payload = serde_json::to_vec(&json!({"command": command, "params": if params.is_object() { params.clone() } else { json!({}) }})).unwrap_or_default();
        let deadline = Instant::now() + Duration::from_secs_f64(timeout.max(1.0));
        let mut busy_since: Option<Instant> = None;
        let mut attempt = 0i32;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                if busy_since.is_some() {
                    return Err(BridgeError::Failed(self.busy_message(command).await));
                }
                return Err(BridgeError::Timeout(format!("Command '{command}' timed out waiting for listener idle")));
            }
            let mut req = self
                .http
                .post(format!("http://127.0.0.1:{port}"))
                .timeout(remaining.max(Duration::from_millis(500)))
                .header("Content-Type", "application/json")
                .header("X-Ducky-Listener", "1")
                .header("X-Ducky-Client", client_tag())
                .body(payload.clone());
            if let Some(version) = std::env::var("UEFN_DUCKY_APP_VERSION").ok().filter(|v| !v.trim().is_empty()) {
                req = req.header("X-Ducky-Version", version.trim().to_string());
            }
            // The listener runs code in UEFN only for a caller holding this run's secret.
            req = crate::send_secret(req);
            let sent = async {
                let resp = req.send().await?;
                let status = resp.status().as_u16();
                match resp.bytes().await {
                    Err(e) if e.is_timeout() => Err(e),
                    body => Ok((status, body)),
                }
            }
            .await;
            match sent {
                Ok((503, _)) => {
                    let since = *busy_since.get_or_insert_with(Instant::now);
                    if since.elapsed().as_secs_f64() >= BUSY_FAIL_FAST_S {
                        return Err(BridgeError::Failed(self.busy_message(command).await));
                    }
                    let sleep = (BUSY_RETRY_SLEEP_S * 2f64.powi(attempt.max(0))).min(BUSY_RETRY_SLEEP_MAX_S);
                    tokio::time::sleep(Duration::from_secs_f64(sleep)).await;
                    attempt += 1;
                }
                // Any other HTTP error, or an answer that isn't JSON: something else (or a
                // listener refusing us) is on the port. Still "not running" for callers, with
                // what actually answered, so a 403 or another program's page is not a mystery.
                Ok((status, raw)) if status >= 400 => return Err(BridgeError::Offline(answered(port, status, &raw.unwrap_or_default()))),
                // It answered, so the command ran: only the answer is lost.
                Ok((_, Err(e))) if command != "reload_listener" => {
                    return Err(BridgeError::Timeout(format!(
                        "{CUT_OFF}{command}' and answered, but {}. The command may have run: check its result before you send it again.",
                        crate::mcp::unreadable(&e)
                    )))
                }
                Ok((status, Ok(raw))) => return serde_json::from_slice(&raw).map_err(|_| BridgeError::Offline(answered(port, status, &raw))),
                Err(e) if e.is_timeout() => {
                    tokio::time::sleep(Duration::from_secs_f64(POST_TIMEOUT_COOLDOWN_S)).await;
                    return Err(timed_out(command, timeout, &open_popup_hint().await));
                }
                Err(e) if e.is_connect() => return Err(offline_error(port)),
                Ok((_, Err(_))) | Err(_) if command == "reload_listener" => {
                    // The listener restarts its own server: a cut connection is the reload happening.
                    return Ok(json!({"success": true, "result": {"ok": true, "reloaded": true, "note": "The listener restarted before it could answer."}}));
                }
                // Reset or cut after the request went out: the command may still run in UEFN.
                Ok((_, Err(_))) | Err(_) => {
                    return Err(BridgeError::Timeout(format!(
                        "{CUT_OFF}{command}' but did not answer in time: it may still be running there. Do not send it \
                         again; wait until the editor is idle (ducky_get_status busy=false), then check its result."
                    )))
                }
            }
        }
    }

    /// `send_command`: the command's `result`, through the editor gateway (a write waits for
    /// `chat`'s turn at the editor lease).
    pub async fn send(&self, chat: &str, command: &str, params: &Value, timeout: f64) -> Result<Value, BridgeError> {
        self.send_as(&json!({"conv_id": chat}), command, params, timeout).await
    }

    /// [`Self::send`] for a tool's caller (`passthrough::IDENTITY_ENV` fields): a change it
    /// makes inside an agent run is journaled for that run (`_record_editor_change`).
    pub async fn send_as(&self, identity: &Value, command: &str, params: &Value, timeout: f64) -> Result<Value, BridgeError> {
        if command == IMPORT {
            return Box::pin(self.import(identity, params, timeout)).await;
        }
        self.send_checked(identity, command, params, timeout).await
    }

    /// An import: the file is looked at first, before the editor is taken; past Verse errors
    /// nothing is saved.
    async fn import(&self, identity: &Value, params: &Value, timeout: f64) -> Result<Value, BridgeError> {
        let warnings = super::import_check::before(params).await.map_err(BridgeError::Failed)?;
        let mut params = params.clone();
        if super::save_first::verse_skip_active().await {
            if let Some(params) = params.as_object_mut() {
                params.insert("save".into(), json!(false));
            }
        }
        let mut out = self.send_checked(identity, IMPORT, &params, timeout.max(IMPORT_TIMEOUT_S)).await?;
        if let Some(out) = out.as_object_mut().filter(|_| !warnings.is_empty()) {
            out.insert("warnings".into(), json!(warnings));
        }
        Ok(out)
    }

    async fn send_checked(&self, identity: &Value, command: &str, params: &Value, timeout: f64) -> Result<Value, BridgeError> {
        let chat = identity["conv_id"].as_str().unwrap_or_default();
        let mutating = !is_read_command(command);
        if mutating {
            // Not linked: said at once. Jan 1 2027: 34 scripts first waited up to a minute for another
            // chat's turn at an editor that was not there.
            if super::gateway::held_by_another(chat).await && self.nobody_listens().await {
                return Err(offline_error(self.port()));
            }
            super::gateway::take_lease(chat, command).await.map_err(BridgeError::Failed)?;
        }
        if SAVE_LISTENER_COMMANDS.contains(&command) && super::save_first::verse_skip_active().await {
            return Err(BridgeError::Failed(SKIP_SAVE_ERROR.into()));
        }
        let _held = mutating.then(|| super::gateway::keep_lease(chat, command));
        // Both run on their own tasks: the call is never held for UEFN's memory.
        let heavy = super::gateway::is_heavy_op(command, params);
        super::gateway::note_heavy(heavy);
        let out = self.send_now(identity, command, params, timeout).await;
        super::gateway::after_heavy(heavy && out.is_ok());
        out
    }

    async fn send_now(&self, identity: &Value, command: &str, params: &Value, timeout: f64) -> Result<Value, BridgeError> {
        let journal = |body: Value, ok: bool, error: String| {
            if super::editor_record::records(identity, command) {
                tokio::spawn(super::editor_record::record(identity.clone(), command.to_string(), params.clone(), body, ok, error));
            }
        };
        let ttl = cache_ttl(command);
        let key = (command.to_string(), canonical(params));
        if ttl.is_some() {
            let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            cache.retain(|_, (until, _)| *until > Instant::now());
            if let Some((_, hit)) = cache.get(&key) {
                return Ok(hit.clone());
            }
        }
        let port = self.port();
        let refused = self.lock_refusal(port, command, params).await;
        if !refused.is_empty() {
            journal(json!({}), false, format!("refused: {refused}"));
            return Err(BridgeError::Failed(format!("UEFN command '{command}' refused: {refused}")));
        }
        let seen = self.writes.load(Ordering::SeqCst);
        let body = {
            let _one_at_a_time = self.lock.lock().await;
            let post = self.post(port, command, params, timeout);
            // A command that changes something may put up a Save prompt or a message box, which
            // holds UEFN and this answer until it is pressed.
            let answer = if is_read_command(command) { post.await } else { Box::pin(super::save_first::with_save_watchdog(post)).await };
            match answer {
                Ok(body) => body,
                Err(error) => {
                    if matches!(error, BridgeError::Offline(_)) {
                        // UEFN went away or switched islands: nothing cached describes it now
                        // (get_project_info kept naming the old island for 30 s).
                        self.cache.lock().unwrap_or_else(|e| e.into_inner()).clear();
                    }
                    return Err(error);
                }
            }
        };
        *self.last_ok.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
        super::island_host::on_uefn_call_ok();
        if body["success"] != true {
            let error = body["error"].as_str().map(str::to_string).unwrap_or_else(|| if body["error"].is_null() { "Unknown error".into() } else { body["error"].to_string() });
            let tb = body["traceback"].as_str().unwrap_or_default().to_string();
            journal(body, false, error.clone());
            return Err(command_failed(command, &error, &tb));
        }
        let result = body.get("result").cloned().unwrap_or(json!({}));
        journal(body, true, String::new());
        if !is_read_command(command) {
            self.writes.fetch_add(1, Ordering::SeqCst);
        }
        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        if !is_read_command(command) {
            // A write drops every cached read but get_project_info (no command changes the island).
            cache.retain(|(cmd, _), _| cmd == "get_project_info");
        } else if self.writes.load(Ordering::SeqCst) != seen {
            // A write landed while this read was out: its answer may be from before it.
        } else if let Some(ttl) = ttl {
            if cache.len() >= CACHE_MAX_ENTRIES {
                cache.clear(); // ponytail: Python drops the oldest; all of them is enough at 256
            }
            cache.insert(key, (Instant::now() + Duration::from_secs_f64(ttl), result.clone()));
        }
        Ok(result)
    }
}

impl Listener {
    /// `_island_lock_refusal`: why `command` must not run (the other PC holds a file it
    /// changes), "" otherwise. Asks the listener for its island only for a guarded command
    /// with targets, and `revision_targets` only when another PC holds locks. Anything
    /// unknown lets the command through.
    pub async fn lock_refusal(&self, port: u16, command: &str, params: &Value) -> String {
        use super::island_locks::{guarded, refusal_for, targets};
        let Some(api) = super::island_host::app().filter(|_| guarded(command)) else { return String::new() };
        let idents = targets(command, params);
        if idents.is_empty() {
            return String::new();
        }
        let health = self.health(HEALTH_FAIL_FAST_S).await.unwrap_or_default();
        let island = health["island_dir"].as_str().unwrap_or_default();
        if island.is_empty() {
            return String::new();
        }
        let locks = crate::verse_editor::island_watch::others_locks(api, island).await;
        let Some(locks) = locks.as_object().filter(|locks| !locks.is_empty()) else { return String::new() };
        let answer = {
            let _one_at_a_time = self.lock.lock().await;
            self.post(port, "revision_targets", &json!({"paths": idents}), 10.0).await
        };
        match answer {
            Ok(body) if body["success"] == true => refusal_for(&idents, locks, &body["result"]["targets"]),
            _ => String::new(),
        }
    }
}

/// `json.dumps(params, sort_keys=True)`'s role: one key for the same arguments.
pub(crate) fn canonical(params: &Value) -> String {
    fn sorted(v: &Value) -> Value {
        match v {
            Value::Object(map) => {
                let mut keys: Vec<_> = map.keys().collect();
                keys.sort();
                Value::Object(keys.into_iter().map(|k| (k.clone(), sorted(&map[k]))).collect())
            }
            Value::Array(items) => Value::Array(items.iter().map(sorted).collect()),
            other => other.clone(),
        }
    }
    sorted(params).to_string()
}

/// The "not running" error with what answered on `port` instead: its status and the start
/// of its body.
fn answered(port: u16, status: u16, raw: &[u8]) -> String {
    let text = String::from_utf8_lossy(raw);
    let start: String = text.trim().chars().take(200).collect();
    format!("{NOT_RUNNING} (port {port} answered HTTP {status}: {start})")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::pyjson::pystr;
    use serde_json::Map;

    /// UEFN ran the command and answered; an antivirus damaged the answer on the way.
    #[tokio::test]
    async fn a_damaged_answer_says_the_command_may_have_run() {
        let app = axum::Router::new().fallback(|| async { axum::Json(json!({"success": true, "result": {}})) });
        let uefn = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let at = uefn.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(uefn, app).await });
        let port = crate::mcp::antivirus_stand_in::before(at).await.port();
        let said = Listener::new(port).post(port, "spawn_actor", &json!({}), 5.0).await.unwrap_err();
        assert!(said.message().contains("arrived damaged") && said.message().contains("may have run"), "{}", said.message());
        assert!(!said.message().contains("did not answer") && !said.message().contains("not running"), "{}", said.message());
        assert_eq!(Listener::new(at.port()).post(at.port(), "spawn_actor", &json!({}), 5.0).await.unwrap()["success"], true);
    }

    #[tokio::test]
    async fn a_closed_port_is_known_at_once_and_a_listener_that_is_only_slow_is_there() {
        let uefn = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = uefn.local_addr().unwrap().port();
        assert!(!Listener::new(port).nobody_listens().await, "it accepts, though it never answers");
        drop(uefn);
        assert!(Listener::new(port).nobody_listens().await);
    }

    #[test]
    fn an_unexpected_answer_says_what_answered() {
        let said = answered(4200, 403, b"{\"error\": \"forbidden\"}");
        assert!(said.starts_with(NOT_RUNNING) && said.contains("HTTP 403") && said.contains("forbidden"));
        assert!(answered(4200, 200, &[b'x'; 5000]).len() < NOT_RUNNING.len() + 260);
    }

    #[test]
    fn a_failed_call_with_an_open_popup_names_it_and_without_one_reads_as_before() {
        let row = |title: &str, blocking: bool| json!({"hwnd": 42, "title": title, "blocking": blocking}).as_object().cloned().unwrap();
        let held = timed_out("save_all_dirty", 30.0, &popup_hint(&[row("Save Content", true), row("Message Log", true)]));
        let said = held.message();
        assert!(said.starts_with("Command 'save_all_dirty' timed out after 30.0s. UEFN is showing a popup that holds the editor ('Save Content', 'Message Log'): call `uefn_popups`"), "{said}");
        assert!(said.ends_with("then `uefn_popup_press(hwnd, n)`. Do not wait it out or retry the call first."), "{said}");
        assert_eq!(held.kind(), "TimeoutError");
        // No popup, or only windows that don't hold the editor: the words of before.
        for rows in [vec![], vec![row("Content Browser", false)], vec![row("  ", true)]] {
            assert_eq!(timed_out("save_all_dirty", 30.0, &popup_hint(&rows)).message(), "Command 'save_all_dirty' timed out after 30.0s.");
        }
        let many: Vec<_> = ["A", "B", "C", "D"].iter().map(|t| row(t, true)).collect();
        assert!(popup_hint(&many).contains("('A', 'B', 'C')"), "at most three named");
    }

    #[test]
    fn python_words() {
        assert_eq!(py_float(30.0), "30.0");
        assert_eq!(py_float(2.5), "2.5");
        assert_eq!(canonical(&json!({"b": 1, "a": {"d": 2, "c": 3}})), canonical(&json!({"a": {"c": 3, "d": 2}, "b": 1})));
        assert!(is_read_command("ping") && !is_read_command("execute_python"));
        assert_eq!(offline_error(4200).kind(), "ConnectionError");
    }

    /// The row the usage count sends for this failed `execute_python`.
    fn counted(error: &BridgeError) -> Map<String, Value> {
        let props = crate::mcp::gates::tool_call_props("execute_python", "", &error.tool_error("execute_python"), 0.1, false);
        crate::api::usage::validate("tool.call", &props).expect("a listed event")
    }

    #[test]
    fn a_script_that_raised_counts_as_a_script_error() {
        let raised = command_failed("execute_python", "NameError: name 'actor' is not defined", "Traceback (most recent call last):\n  File \"<string>\", line 1");
        assert_eq!(raised.word(), Some(SCRIPT_ERROR));
        let row = counted(&raised);
        assert_eq!((row["fail"].as_str(), row["no"].as_str()), (Some("error"), Some(SCRIPT_ERROR)));
        // The agent still reads what its script said.
        assert!(pystr(&raised.tool_error("execute_python")["content"][0]["text"]).contains("NameError: name 'actor' is not defined"));
        // A traceback quoting a popup is still the script's own error.
        let quoted = command_failed("execute_python", "ValueError: bad", "  File \"<string>\", line 3, in show_popup_dialog");
        assert_eq!(quoted.word(), Some(SCRIPT_ERROR));
    }

    #[test]
    fn a_closed_connection_counts_as_offline() {
        assert_eq!(counted(&offline_error(4200))["no"].as_str(), Some(OFFLINE));
        let wrong_program = BridgeError::Offline(answered(4200, 403, b"{}"));
        assert_eq!(wrong_program.word(), Some(OFFLINE));
        // Cut after the request went out: still a timeout for callers, UEFN went away for the count.
        let cut = BridgeError::Timeout(format!("{CUT_OFF}execute_python' but did not answer in time: it may still be running there."));
        assert_eq!((cut.kind(), cut.word()), ("TimeoutError", Some(OFFLINE)));
        assert_eq!(counted(&cut)["no"].as_str(), Some(OFFLINE));
    }

    #[test]
    fn a_popup_or_a_play_session_counts_as_busy() {
        let pie = command_failed("execute_python", "Cannot run while a play session is running", "");
        // `busy` is a `fail` word of its own, so the row needs no `no`.
        assert_eq!(counted(&pie)["fail"].as_str(), Some(BUSY));
        let popup = command_failed("execute_python", "UEFN is showing a modal window", "");
        assert_eq!(popup.word(), Some(BUSY));
        let held = BridgeError::Failed(format!("{EDITOR_BUSY} running `import_asset` — do not re-issue `execute_python`, wait. {BUSY_HINT}"));
        assert_eq!(counted(&held)["fail"].as_str(), Some(BUSY));
    }

    #[test]
    fn a_failure_with_no_word_keeps_its_old_answer() {
        let slow = BridgeError::Timeout("Command 'execute_python' timed out after 120.0s.".into());
        assert_eq!(slow.word(), None);
        assert_eq!(slow.tool_error("execute_python"), crate::tools::core::error("execute_python", slow.message()));
        assert_eq!(command_failed("spawn_actor", "Unknown class", "").word(), None, "only a script's own error is a script error");
        assert_eq!(BridgeError::Failed(SKIP_SAVE_ERROR.into()).word(), None);
        assert_eq!(failed_answer(command_failed("execute_python", "x", "").message()), Some(("execute_python", "x")));
    }
}
