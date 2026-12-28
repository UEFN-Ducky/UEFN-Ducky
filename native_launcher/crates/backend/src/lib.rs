//! Ducky's backend in Rust.
//!
//! The launcher's UI server sends it the paths in `server::RUST_PATHS`; every other path
//! still goes to the Python backend. It speaks the supervisor's contract: one hello line
//! on stdout, and it ends when stdin closes.
//!
//! No call can hold up another: each request is its own task under a time limit
//! ([`guard`]), and blocking work only runs inside `tokio::task::spawn_blocking`
//! (`clippy.toml` lists the calls that are refused anywhere else).

#![deny(clippy::await_holding_lock, clippy::disallowed_methods)]
#![cfg_attr(test, allow(clippy::disallowed_methods))] // test fixtures may block their own runtime
// Shape lints, not bugs: the ports keep Python's signatures and return types.
#![allow(clippy::type_complexity, clippy::too_many_arguments, clippy::result_large_err, clippy::large_enum_variant, clippy::result_unit_err)]
// Conditions, loops and sorts written as Python's are; clippy's rewrites (`!(a || b && c)`) read worse.
#![allow(clippy::nonminimal_bool, clippy::unnecessary_sort_by, clippy::needless_range_loop)]
// ponytail: tools/core/window.rs, tools_window/win.rs and sandbox/programs.rs each declare the
// Win32 calls they use (HWND as isize in one, a pointer in another: the same ABI on Windows).
// One shared win32 module would let this go.
#![allow(clashing_extern_declarations)]

/// This crate's modules: public for its own tests and the launcher. With `whole-app` they are
/// private, so the compiler names every function the shipped app can't reach (`main` below).
macro_rules! modules {
    ($($name:ident)*) => {$(
        #[cfg(not(feature = "whole-app"))]
        pub mod $name;
        #[cfg(feature = "whole-app")]
        mod $name;
    )*};
}

modules!(api cli guard perf proc store verse_editor);
// The areas: each folder gives `methods()` (merged by `api::methods`) and
// `routes(Arc<api::Api>) -> Router` (its test routes, merged under the parity tests).
modules!(
    agent agent_host app_services bridge ducky_link files live mcp notify
    panel_chats panel_misc panel_rest port_automations port_mcp port_models port_window plugins
    sandbox search signing skills sources team_sync terminals tools tools_ext tools_uefn tools_web tools_window
    voice workflows
);

use std::future::Future;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path, State};
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Value};
use tokio::net::TcpListener;

/// Never run. With `whole-app` this crate is checked as a program whose only ways in are the
/// EXEs' command line and what the launcher uses, so the compiler names every function the
/// shipped app can't reach.
#[cfg(feature = "whole-app")]
fn main() -> std::process::ExitCode {
    use api::{account::vault, browser_sites, browser_store, browser_vault_box as vault_box, browser_vault_guard as vault_guard};
    let _launcher = (cli::is_command, bundle_dir, HOST_DIR, store::migrate::schema_of);
    #[cfg(windows)]
    let _start = api::app_info::setup_version;
    let _browser = (browser_sites::never, browser_store::get, vault::browser_running, vault::hello, vault_guard::own, vault_guard::start_helper);
    let _locks = (vault_box::state, vault_box::repair, vault_box::lock, vault_box::unlock, vault_box::leave_open, vault_box::set_aside);
    let _new_key = |key: &dyn vault::Sealer| key.create(0);
    let _reader = (tools_web::browser::refuse, tools_web::browser::wall);
    cli::run(Vec::new())
}

/// The supervisor contract version this backend speaks.
pub const PROTOCOL: i64 = 1;

/// The folder the Python app (`UEFN-Ducky.exe --plugin-host`) and its payload live in, under
/// an install that names the launcher `UEFN-Ducky.exe` (one image name for every process).
pub const HOST_DIR: &str = "host";

/// The PyInstaller payload of the install in `exe_dir`: `host/_internal`, else `_internal`
/// (the layout before the Python app moved into `host/`).
pub fn bundle_dir(exe_dir: &std::path::Path) -> PathBuf {
    let host = exe_dir.join(HOST_DIR).join("_internal");
    if host.is_dir() {
        host
    } else {
        exe_dir.join("_internal")
    }
}

/// Ducky's data folder, where the Python backend looks for it (`frontend/app_paths.py`):
/// `%LOCALAPPDATA%\UEFN-Ducky`, `$XDG_DATA_HOME/UEFN-Ducky`, or
/// `~/Library/Application Support/UEFN-Ducky`.
pub fn app_data_dir() -> PathBuf {
    let dir = |name: &str| std::env::var_os(name).map(PathBuf::from).filter(|p| p.is_absolute());
    let home = || dir("HOME").or_else(|| dir("USERPROFILE")).unwrap_or_default();
    // The Python tests' own redirect, followed on every OS as they follow it.
    let test_dir = || dir("LOCALAPPDATA").filter(|_| std::env::var_os("DUCKY_TESTS_ISOLATED_APPDATA").is_some());
    let base = if cfg!(windows) {
        dir("LOCALAPPDATA").or_else(|| dir("APPDATA")).unwrap_or_else(|| home().join("AppData").join("Local"))
    } else if let Some(test) = test_dir() {
        test
    } else if cfg!(target_os = "macos") {
        home().join("Library").join("Application Support")
    } else {
        dir("XDG_DATA_HOME").unwrap_or_else(|| home().join(".local").join("share"))
    };
    base.join("UEFN-Ducky")
}

/// The launcher's local secret (`server::local_secret`, `<app data>/run/local_secret`),
/// read each time: a relaunch writes a new one. None before the launcher wrote it.
#[allow(clippy::disallowed_methods)] // one small file
pub fn local_secret() -> Option<String> {
    let text = std::fs::read_to_string(app_data_dir().join("run").join("local_secret")).ok()?;
    Some(text.trim().to_string()).filter(|s| !s.is_empty())
}

/// `request` with the local secret's header (`api::router::SECRET_HEADER`), for a call to
/// Ducky's own local server. Never in the URL, where logs would keep it.
pub fn send_secret(request: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
    with_secret(request, local_secret())
}

fn with_secret(request: reqwest::RequestBuilder, secret: Option<String>) -> reqwest::RequestBuilder {
    let value = secret.and_then(|s| reqwest::header::HeaderValue::from_str(&s).ok());
    match value {
        Some(mut value) => {
            // Sensitive: a request's Debug (a log line) prints it as "Sensitive".
            value.set_sensitive(true);
            request.header(api::router::SECRET_HEADER, value)
        }
        None => request,
    }
}

/// From a websocket handshake's header `line`, the offered `ducky-secret.<hex>` protocol:
/// the 101 must echo it, or the browser drops the socket.
pub fn offered_secret_protocol(line: &str) -> Option<String> {
    let (name, value) = line.split_once(':')?;
    if !name.trim().eq_ignore_ascii_case("sec-websocket-protocol") {
        return None;
    }
    value.split(',').map(str::trim).find(|p| p.starts_with("ducky-secret.")).map(str::to_string)
}

/// A 101 `answer` with `protocol` echoed in it (none: as it was).
pub fn echo_protocol(answer: String, protocol: Option<&str>) -> String {
    match protocol {
        Some(p) => answer.replacen("\r\n\r\n", &format!("\r\nSec-WebSocket-Protocol: {p}\r\n\r\n"), 1),
        None => answer,
    }
}

#[cfg(test)]
mod local_secret_tests {
    use super::*;

    #[test]
    fn a_call_to_the_ui_port_carries_the_header() {
        let request = with_secret(reqwest::Client::new().get("http://127.0.0.1:4199/__remote/state"), Some("ab12".into())).build().unwrap();
        assert_eq!(request.headers()["x-ducky-local-secret"], "ab12");
        let bare = with_secret(reqwest::Client::new().get("http://127.0.0.1:4199/__remote/state"), None).build().unwrap();
        assert!(!bare.headers().contains_key("x-ducky-local-secret"));
    }

    #[test]
    fn the_secret_is_in_no_log_line_or_url() {
        let request = with_secret(reqwest::Client::new().post("http://127.0.0.1:4199/__remote/rtc_signal"), Some("ab12".into())).build().unwrap();
        assert!(!request.url().as_str().contains("ab12"));
        // reqwest's Debug of a request (what a log line would print) shows no header values.
        assert!(!format!("{request:?}").contains("ab12"));
    }

    #[test]
    fn a_websocket_endpoint_echoes_the_offered_secret_protocol() {
        assert_eq!(offered_secret_protocol("Sec-WebSocket-Protocol: chat, ducky-secret.ab12\r\n").as_deref(), Some("ducky-secret.ab12"));
        assert_eq!(offered_secret_protocol("Sec-WebSocket-Key: ducky-secret.x\r\n"), None);
        let answer = echo_protocol("HTTP/1.1 101 Switching Protocols\r\nSec-WebSocket-Accept: k\r\n\r\n".into(), Some("ducky-secret.ab12"));
        assert_eq!(answer, "HTTP/1.1 101 Switching Protocols\r\nSec-WebSocket-Accept: k\r\nSec-WebSocket-Protocol: ducky-secret.ab12\r\n\r\n");
        assert_eq!(echo_protocol("A\r\n\r\n".into(), None), "A\r\n\r\n");
    }
}

/// What a panic said (its `&str` / `String` payload), for the caller's error.
pub fn panic_text(payload: &(dyn std::any::Any + Send)) -> String {
    payload.downcast_ref::<&str>().map(|s| (*s).to_string()).or_else(|| payload.downcast_ref::<String>().cloned()).unwrap_or_default()
}

/// "the call panicked", with the panic's own words when it had any.
pub fn panicked(err: tokio::task::JoinError) -> String {
    let said = err.try_into_panic().map(|payload| panic_text(&*payload)).unwrap_or_default();
    if said.is_empty() { "the call panicked".to_string() } else { format!("the call panicked: {said}") }
}

/// Every panic also goes to `logs/backend-panics.log` (where and what), since the
/// launcher keeps only the backend's last stderr line.
#[allow(clippy::disallowed_methods)] // the hook runs on the panicking thread, sync by nature
pub fn log_panics() {
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let at = info.location().map(|l| format!("{}:{}", l.file(), l.line())).unwrap_or_default();
        let line = format!("{} {at} {}\n", unix_now(), panic_text(info.payload()));
        let dir = app_data_dir().join("logs");
        let _ = std::fs::create_dir_all(&dir);
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("backend-panics.log")) {
            let _ = std::io::Write::write_all(&mut f, line.as_bytes());
        }
        default(info);
    }));
}

fn unix_now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// Every route, under the no-freeze guard. `data_dir` holds `ducky.db`.
pub fn router(data_dir: PathBuf) -> Router {
    routes(api::Api::new(Arc::new(store::http::Repos::new(data_dir)), api::methods()))
}

fn routes(api: Arc<api::Api>) -> Router {
    routes_under(api, guard::CALL_LIMIT)
}

/// [`routes`], with `limit` for every route that sets none of its own.
fn routes_under(api: Arc<api::Api>, limit: Duration) -> Router {
    // For the web tools' permission questions.
    tools_web::keep_app(&api);
    let routes = Router::new()
        .route("/__rs/health", get(health))
        .route("/__fonts/{slug}/{name}", get(font))
        .route("/__panel_api/{method}", post(api::router::call))
        .route("/__panel_event", post(api::router::publish))
        .route("/__panel_shared_mcp", post(api::router::shared_mcp))
        .route("/__panel_boot", post(page_boot))
        .with_state(Arc::clone(&api));
    // An agent's `/mcp` session lives as long as the agent: outside the call limit.
    let mcp = mcp::server::router(Arc::clone(&api));
    #[cfg(feature = "parity-tests")]
    let (routes, mcp) = with_test_probes(&api, routes, mcp);
    // A window's poll waits 20 s by design, a sign-in waits for the person to approve its
    // code, a Verse build or push takes UEFN up to two minutes, and a video upload is up to
    // 200 MB (Settings → Videos) as base64: each sets its own limit, and is no slow call.
    let mut waits = Router::new().route("/__panel_events", get(api::router::events)).route("/__panel_rpc", post(panel_rpc).get(panel_rpc_leg));
    // Free storage removes images one engine command after another (each with its own limit)
    // and reads the disk before and after: cut at 30 s on a slow engine, the person's click
    // was answered "timed out" while the removal went on unseen. A volume delete is the same:
    // one engine command of up to 60 s per volume. A backup exports the whole volume and
    // checks the archive, a restore reads it back, the backups list checks every archive, and
    // an attach or detach restarts the target's service: all inside their own call.
    #[rustfmt::skip]
    let own = [
        "duckyos_login", "compile_verse_project", "push_verse_changes", "stage_video_attachment",
        "sandbox_storage_apply", "sandbox_volume_remove", "sandbox_delete_volumes",
        "sandbox_backup", "sandbox_restore", "sandbox_restore_copy", "sandbox_backups", "sandbox_volume_attach", "sandbox_volume_detach",
    ];
    for method in own {
        let call = move |api: State<Arc<api::Api>>, headers: HeaderMap, body: Bytes| own_limit(api, method, headers, body);
        waits = waits.route(&format!("/__panel_api/{method}"), post(call));
    }
    // Every other Sandbox tab call may reach the VM's engine, where one command has a minute
    // of its own and a call runs several: cut at 30 s on a slow engine, a click was answered
    // "timed out" while its work went on unseen. They keep the guard, at the engine's scale.
    let mut engine = Router::new();
    for method in sandbox::panel::CATALOG.iter().map(|m| m.name).filter(|name| !own.contains(name)) {
        let call = move |api: State<Arc<api::Api>>, headers: HeaderMap, body: Bytes| own_limit(api, method, headers, body);
        engine = engine.route(&format!("/__panel_api/{method}"), post(call));
    }
    let engine = guard::wrap(engine.with_state(Arc::clone(&api)), SANDBOX_CALL_LIMIT);
    // An agent's sandbox tool from the Python tool server (`sandbox_tools.py`): a build or a
    // clone runs inside its call and has its own limit there. No page calls it.
    let tool = |api: State<Arc<api::Api>>, headers: HeaderMap, body: Bytes| own_limit(api, "sandbox_call", headers, body);
    let tool = Router::new().route("/__panel_api/sandbox_call", post(tool)).with_state(Arc::clone(&api));
    let engine = engine.merge(guard::wrap(tool, SANDBOX_TOOL_LIMIT));
    // The page's media and plugin files stream (a video plays for minutes): no call limit.
    let files = files::serve::routes(Arc::clone(&api)).route("/__panel_open_files", post(open_files));
    guard::wrap(routes, limit).merge(engine).merge(waits.with_state(api)).merge(files).merge(mcp)
        // A message's files go inline as base64: axum's own 2 MB cap refused them. Big, not
        // unlimited: the largest is a 200 MB video (Settings → Videos), ~270 MB as base64,
        // and with no cap at all one request could take every byte of memory.
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
}

/// The largest request body any route takes (a 200 MB video as base64, with room).
pub const MAX_BODY_BYTES: usize = 320 * 1024 * 1024;

/// The routes with the test probes (`/__rs/*`) beside them: the repo route opens sealed rows
/// for whoever asks, and `panel_chats` can point turns at any URL. Only the parity tests'
/// build (`--features parity-tests`) has this function, it mounts them only when the tests
/// mark their environment, and they stay behind the secret and this PC's Host.
#[cfg(feature = "parity-tests")]
fn with_test_probes(api: &Arc<api::Api>, routes: Router, mcp: Router) -> (Router, Router) {
    if std::env::var_os("DUCKY_TESTS_ISOLATED_APPDATA").is_none() {
        return (routes, mcp);
    }
    let mut tests = Router::new();
    let store = Router::new().route("/__rs/store/{repo}/{function}", post(store::http::call));
    tests = tests.merge(store.with_state(Arc::clone(&api.repos)));
    tests = tests.merge(Router::new().route("/__rs/api/methods", get(api::router::reaches)).with_state(Arc::clone(api)));
    // The account's agent limits are fetched after a sign-in, which only a real site answers.
    let caps = |State(api): State<Arc<api::Api>>| async move { Json(json!({"ok": api::account::fetch_agent_caps(&api).await.is_ok()})) };
    tests = tests.merge(Router::new().route("/__rs/account/agent_caps", post(caps)).with_state(Arc::clone(api)));
    // Any usage event and a batch sent now: the page may only report its own few events.
    let usage = |State(api): State<Arc<api::Api>>, Path(what): Path<String>, Json(body): Json<Value>| async move { Json(api::usage::probe(&api, &what, &body).await) };
    tests = tests.merge(Router::new().route("/__rs/usage/{what}", post(usage)).with_state(Arc::clone(api)));
    // The health report's rules, on the processes and command lines a test makes up.
    let health = |Path(what): Path<String>, Json(body): Json<Value>| async move { Json(api::health::check(&what, &body)) };
    tests = tests.merge(Router::new().route("/__rs/health/{what}", post(health)).with_state(Arc::clone(api)));
    // The scrubber and the error words, on any text.
    let reports = |Path(what): Path<String>, Json(body): Json<Value>| async move { Json(api::reports::check(&what, body["text"].as_str().unwrap_or_default())) };
    tests = tests.merge(Router::new().route("/__rs/reports/{what}", post(reports)));
    // An update check now, and the update status of a copy the test describes.
    let update = |State(api): State<Arc<api::Api>>, Path(what): Path<String>, Json(body): Json<Value>| async move { Json(api::update::probe(&api, &what, &body).await) };
    tests = tests.merge(Router::new().route("/__rs/update/{what}", post(update)).with_state(Arc::clone(api)));
    // The lore calls, and the changelist drops on a changelist the test makes up.
    let lore = |Path(what): Path<String>, Json(body): Json<Value>| async move { Json(verse_editor::lore::probe(&what, &body).await) };
    tests = tests.merge(Router::new().route("/__rs/lore/{what}", post(lore)));
    // One round of the island watch on the island a test names, and what agents read of it.
    let watch = |State(api): State<Arc<api::Api>>, Path(what): Path<String>, Json(body): Json<Value>| async move { Json(verse_editor::island_watch::probe(&api, &what, &body).await) };
    tests = tests.merge(Router::new().route("/__rs/island_watch/{what}", post(watch)).with_state(Arc::clone(api)));
    // Each area's own test routes.
    let areas: [fn(Arc<api::Api>) -> Router; 27] = [
        files::routes,
        search::routes,
        skills::routes,
        ducky_link::routes,
        notify::routes,
        tools_uefn::routes,
        tools_web::routes,
        bridge::routes,
        tools::routes,
        agent::routes,
        workflows::routes,
        terminals::routes,
        sandbox::routes,
        voice::routes,
        plugins::routes,
        panel_rest::routes,
        panel_chats::routes,
        panel_misc::routes,
        tools_ext::routes,
        agent_host::routes,
        app_services::routes,
        team_sync::routes,
        live::routes,
        sources::routes,
        signing::routes,
        port_automations::routes,
        port_window::routes,
    ];
    for area in areas {
        tests = tests.merge(area(Arc::clone(api)));
    }
    // `mcp::routes` holds `/mcp` itself and the tests' MCP probes.
    (routes.merge(tests.route_layer(axum::middleware::from_fn(test_route_guard))), mcp::routes(Arc::clone(api)))
}

/// The `/__rs/*` test probes answer only this PC's Host with the secret (when one is set),
/// as the panel's own entries do: they open sealed rows and redirect turns.
#[cfg(feature = "parity-tests")]
async fn test_route_guard(req: axum::extract::Request, next: axum::middleware::Next) -> axum::response::Response {
    use axum::response::IntoResponse;
    if !api::router::trusted(req.headers()) || !from_this_pc(req.headers()) {
        return (StatusCode::FORBIDDEN, Json(json!({"error": "forbidden"}))).into_response();
    }
    next.run(req).await
}

/// `POST /__panel_boot` (`main.tsx`, `boot.js`): the window's page started, or hit an error
/// before it could. The page does nothing with the answer.
async fn page_boot(State(api): State<Arc<api::Api>>, headers: HeaderMap, body: Bytes) -> Json<Value> {
    let said: Value = serde_json::from_slice(&body).unwrap_or_default();
    if api::router::trusted(&headers) && from_this_pc(&headers) {
        if said["started"] == true {
            panel_rest::panel::page_started(&api).await;
        } else if let Some(error) = said["error"].as_str().filter(|error| !error.trim().is_empty()) {
            panel_rest::panel::page_error(error).await;
        }
    }
    Json(json!({"ok": true}))
}

/// `POST /__panel_open_files` (`ducky_instance::HANDOFF_PATH`): a launch's files and
/// `uefn-ducky://` links for the page's queue. A second launch also raises the window;
/// `?show=0` is the launcher handing over its own first launch, which raises nothing.
async fn open_files(uri: Uri, headers: HeaderMap, body: Bytes) -> (StatusCode, Json<Value>) {
    if !api::router::trusted(&headers) {
        return untrusted();
    }
    if !from_this_pc(&headers) {
        return (StatusCode::FORBIDDEN, Json(json!({"error": "forbidden"})));
    }
    let ask: Value = serde_json::from_slice(&body).unwrap_or_default();
    let strings = |key: &str| -> Vec<String> { ask[key].as_array().into_iter().flatten().filter_map(Value::as_str).map(String::from).collect() };
    if uri.query() != Some("show=0") {
        launcher_event("show", json!({}));
    }
    panel_rest::os::enqueue_open_paths(&strings("paths"));
    panel_rest::os::enqueue_deep_links(&strings("links"));
    (StatusCode::OK, Json(json!({"ok": true})))
}

/// The island watch's alert, as R6's notifications announce one.
fn island_alert(title: &str, status: &str, detail: &str) {
    if let Some(api) = bridge::island_host::app() {
        notify::alert(api, notify::Alert { title: title.into(), status: status.into(), detail: detail.into(), ..Default::default() });
    }
}

/// How long a Sandbox tab call may run: several engine commands, each with its own minute
/// (`sandbox::vm::engine`), where [`guard::CALL_LIMIT`] is shorter than one of them.
const SANDBOX_CALL_LIMIT: Duration = Duration::from_secs(5 * 60);
/// How long an agent's sandbox tool may run over `sandbox_call`: past the longest wait of its
/// caller (`_TIMEOUTS` in `sandbox_tools.py`), so the caller's own limit ends it first.
const SANDBOX_TOOL_LIMIT: Duration = Duration::from_secs(65 * 60);

async fn own_limit(api: State<Arc<api::Api>>, method: &str, headers: HeaderMap, body: Bytes) -> (StatusCode, Json<Value>) {
    api::router::call(api, Path(method.to_string()), headers, body).await
}

/// How long one `/__panel_rpc` leg waits before answering `{pending}` (the caller, in
/// `backend/panel/rpc.py`, asks again with `GET ?id=`).
const RPC_LEG: Duration = Duration::from_secs(20);
/// The window the person last used takes a Show me within this, else any window may.
const RPC_ACK: Duration = Duration::from_millis(2500);
/// Positional `args` names of the steer calls (they also take `params`).
const STEER_ARGS: [(&str, &[&str]); 3] = [("steer_take", &["conv_id"]), ("steer_ack", &["conv_id", "lease_id"]), ("steer_pending", &["conv_id"])];

/// `panel_httpd.host_is_local`: only a caller on this PC reaches the broker.
fn from_this_pc(headers: &HeaderMap) -> bool {
    let host = headers.get("host").and_then(|h| h.to_str().ok()).unwrap_or_default();
    let host = host.split('/').next().unwrap_or_default().trim().to_lowercase();
    let name = if host.starts_with('[') {
        format!("{}]", host.split(']').next().unwrap_or_default())
    } else if host.matches(':').count() == 1 {
        host.split(':').next().unwrap_or_default().to_string()
    } else {
        host
    };
    ["127.0.0.1", "localhost", "::1", "[::1]"].contains(&name.as_str())
}

fn rpc_reply(status: StatusCode, body: Value) -> (StatusCode, Json<Value>) {
    (status, Json(body))
}

/// No local secret, or another site's Origin ([`api::router::trusted`]).
fn untrusted() -> (StatusCode, Json<Value>) {
    rpc_reply(StatusCode::UNAUTHORIZED, json!({"error": api::router::REFUSED}))
}

/// One leg's answer: the result, or `{pending, request_id}` while nobody has answered.
fn rpc_leg(request_id: &str, result: Option<Value>) -> (StatusCode, Json<Value>) {
    match result {
        Some(result) => rpc_reply(StatusCode::OK, json!({"result": result})),
        None => rpc_reply(StatusCode::OK, json!({"pending": true, "request_id": request_id})),
    }
}

/// `POST /__panel_rpc` (`panel_httpd.py`): a tool asks the windows something (a question,
/// a Show me, a list of targets). The request goes out as a `ui_rpc_request` event; a
/// window answers through `ui_rpc_respond`, which wakes this leg. A question's desktop
/// alert is raised by `ui_rpc::submit`.
async fn panel_rpc(State(api): State<Arc<api::Api>>, headers: HeaderMap, body: Bytes) -> (StatusCode, Json<Value>) {
    use panel_rest::ui_rpc;
    if !api::router::trusted(&headers) {
        return untrusted();
    }
    if !from_this_pc(&headers) {
        return rpc_reply(StatusCode::FORBIDDEN, json!({"error": "forbidden"}));
    }
    let payload: Value = serde_json::from_slice(&body).unwrap_or_default();
    let method = payload["method"].as_str().unwrap_or_default().trim().to_string();
    let positional = STEER_ARGS.iter().find(|(m, _)| *m == method).filter(|_| payload["params"].is_null()).and_then(|(_, names)| {
        let args = payload["args"].as_array()?;
        Some(names.iter().zip(args).map(|(n, v)| (n.to_string(), v.clone())).collect::<serde_json::Map<_, _>>())
    });
    let Some(params) = positional.or_else(|| payload["params"].as_object().cloned()).filter(|_| !method.is_empty()) else {
        return rpc_reply(StatusCode::BAD_REQUEST, json!({"error": "method and params required"}));
    };
    if let Some(answer) = own_rpc(&api, &method, &params).await {
        return answer;
    }
    let failed = |error: String| rpc_reply(StatusCode::INTERNAL_SERVER_ERROR, json!({"error": error}));
    if method == "question_gate" {
        let conv_id = params.get("conv_id").and_then(Value::as_str).unwrap_or_default().trim().to_string();
        return match ui_rpc::question_gate(&api, &conv_id, RPC_LEG).await {
            Ok(blocked) => rpc_reply(StatusCode::OK, json!({"result": {"blocked": blocked}})),
            Err(error) => failed(error),
        };
    }
    let window = ui_rpc::window_for(&method).await;
    let mut sent = params.clone();
    if !window.is_empty() {
        sent.insert("_for_client".into(), window.clone().into());
    }
    let (request_id, event) = match ui_rpc::submit(&api, &method, &sent).await {
        Ok(submitted) => submitted,
        Err(error) => return failed(error),
    };
    api.publish(vec![event.clone()]);
    if !window.is_empty() && !ui_rpc::wait_ack(&request_id, RPC_ACK).await {
        // The window the person last used didn't take it (closed?): any window may.
        let mut anyone = event;
        anyone["params"] = Value::Object(params);
        api.publish(vec![anyone]);
    }
    rpc_leg(&request_id, ui_rpc::wait(&request_id, RPC_LEG).await)
}

/// `GET /__panel_rpc?id=<request_id>`: the next leg of a request still waiting.
async fn panel_rpc_leg(headers: HeaderMap, uri: Uri) -> (StatusCode, Json<Value>) {
    if !api::router::trusted(&headers) {
        return untrusted();
    }
    if !from_this_pc(&headers) {
        return rpc_reply(StatusCode::FORBIDDEN, json!({"error": "forbidden"}));
    }
    let id = uri.query().and_then(|q| q.split('&').find_map(|pair| pair.strip_prefix("id="))).unwrap_or_default().trim().to_string();
    if id.is_empty() {
        return rpc_reply(StatusCode::BAD_REQUEST, json!({"error": "id required"}));
    }
    rpc_leg(&id, panel_rest::ui_rpc::wait(&id, RPC_LEG).await)
}

/// The `/__panel_rpc` calls this backend answers itself, not through a page: the held
/// messages (`steer_*`, `panel_httpd._steer_rpc`), an agent's workflow run, the agent runs,
/// and the desktop spotlight. None: the broker's.
async fn own_rpc(api: &Arc<api::Api>, method: &str, params: &serde_json::Map<String, Value>) -> Option<(StatusCode, Json<Value>)> {
    use panel_chats::steer::STEER;
    let text = |name: &str| params.get(name).map(store::pyjson::pystr).unwrap_or_default().trim().to_string();
    let now = || std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64());
    let ok = |result: Value| Some(rpc_reply(StatusCode::OK, json!({"result": result})));
    let conv_id = text("conv_id");
    match method {
        "steer_take" => ok(panel_chats::steer::hand_over(&conv_id).await),
        "steer_ack" => {
            let shown = STEER.lock().unwrap_or_else(|e| e.into_inner()).ack(&conv_id, &text("lease_id"));
            panel_chats::steer::show(api, &conv_id, shown).await;
            Some(rpc_reply(StatusCode::OK, json!({"ok": true, "result": {"ok": true}})))
        }
        "steer_pending" => ok(json!({"pending": STEER.lock().unwrap_or_else(|e| e.into_inner()).has_queued(&conv_id, now())})),
        "context_checkpoint_take" => {
            let n = |name: &str| params.get(name).and_then(Value::as_i64).unwrap_or(0);
            ok(json!({"note": panel_chats::context_checkpoint::take_mid_turn(api, &conv_id, n("tokens"), n("window")).await}))
        }
        "workflow_start" => {
            workflows::tools::start_background_run(Arc::clone(api), params.clone());
            ok(json!({"ok": true}))
        }
        "workflow_trigger" => {
            // A Store plugin's `emit_automation`: its workflows run here, in this runner's one
            // running set, in the background so the plugin's own thread goes on at once.
            let (api, args, tid) = (Arc::clone(api), params.clone(), text("trigger_id"));
            tokio::spawn(async move {
                let _ = workflows::runner::emit_workflow_trigger(api, args).await;
            });
            ok(json!({"ok": true, "started": true, "trigger_id": tid}))
        }
        "agent_runs" => {
            let runs = &agent::turn::state::RUNS;
            let cancel = text("cancel");
            if !cancel.is_empty() {
                runs.cancel(&cancel, params.get("by_user").is_none_or(store::pyjson::truthy));
            }
            ok(runs.snapshot())
        }
        // Drawn by the window over the other program (`spotlight`), answered by `__spotlight_closed`.
        "window_show" => Some(rpc_reply(StatusCode::OK, panel_rest::ui_rpc::window_show(api, params, RPC_LEG).await)),
        _ => None,
    }
}

/// `GET /__fonts/<slug>/<file>`: a font Appearance cached (`panel_httpd`'s `_FONT_RE` route).
async fn font(Path((slug, name)): Path<(String, String)>) -> axum::response::Response {
    use axum::response::IntoResponse;
    let Some(file) = api::app_info::fonts::font_file(&slug, &name) else { return StatusCode::NOT_FOUND.into_response() };
    let Ok(data) = tokio::fs::read(&file).await else { return StatusCode::NOT_FOUND.into_response() };
    let kind = if name.ends_with(".css") { "text/css" } else { "font/woff2" };
    ([("content-type", kind), ("cache-control", "max-age=31536000, immutable")], data).into_response()
}

async fn health() -> Json<Value> {
    Json(json!({
        "ok": true,
        "version": env!("CARGO_PKG_VERSION"),
        "pid": std::process::id(),
        "slow_calls": guard::SLOW_CALLS.load(Ordering::Relaxed),
        "scheduler": SCHEDULER.load(Ordering::Relaxed),
        "mcp": MCP.load(Ordering::Relaxed),
        "plugin_host": plugins::host_running(),
    }))
}

/// The line the supervisor waits for (`supervisor::protocol::Hello`). `window_methods`: the
/// window-only methods the launcher sends here over stdin ([`answer_launcher`]).
pub fn hello_line(port: u16) -> String {
    let mut window: Vec<_> = api::methods().into_iter().filter(|(_, m)| m.reach == api::Reach::Window).map(|(name, _)| name).collect();
    window.sort_unstable();
    json!({
        "t": "hello",
        "protocol": PROTOCOL,
        "port": port,
        "origin": format!("http://127.0.0.1:{port}"),
        "pid": std::process::id(),
        "app_version": env!("CARGO_PKG_VERSION"),
        "window_methods": window,
    })
    .to_string()
}

/// `{"t":"call","id","name","args"}` lines the launcher wrote to stdin.
pub type LauncherCalls = tokio::sync::mpsc::UnboundedReceiver<Value>;

/// The supervisor's line cap: a longer result line would be dropped and its page call hang.
const MAX_LINE: usize = 64 * 1024 * 1024;

/// The contract's `result` line for one launcher call (an error when the answer is too big).
fn result_line(id: &Value, out: Result<Value, String>) -> String {
    let line = match out {
        Ok(value) => json!({"t": "result", "id": id, "ok": true, "value": value}),
        Err(error) => json!({"t": "result", "id": id, "ok": false, "error": error}),
    }
    .to_string();
    if line.len() < MAX_LINE {
        return line;
    }
    json!({"t": "result", "id": id, "ok": false, "error": format!("answer is {} bytes, over the bridge limit", line.len())}).to_string()
}

/// Answer each launcher call on its own task; results go out on stdout, one line each.
async fn answer_launcher(api: Arc<api::Api>, mut calls: LauncherCalls, out: std::sync::mpsc::Sender<String>) {
    while let Some(call) = calls.recv().await {
        WINDOW_SPOKE.store(true, Ordering::Relaxed);
        let (api, out) = (Arc::clone(&api), out.clone());
        tokio::spawn(async move {
            let name = call["name"].as_str().unwrap_or_default();
            let answer = match window_said(&api, name, &call["id"], &call["args"]) {
                true => Ok(Value::Null),
                false => api.call_from_launcher(name, &call["args"]).await,
            };
            let _ = out.send(result_line(&call["id"], answer));
        });
    }
}

/// What the window says by itself, no page's call: true when `name` is one of these. The
/// senders are `app/src/ui.rs` and `unix_ui.rs`; a name only one side knows is a feature that
/// is dead without an error (`every_word_between_backend_window_and_page_has_both_ends`).
fn window_said(api: &Arc<api::Api>, name: &str, id: &Value, args: &Value) -> bool {
    match name {
        // A file dialog's answer goes to the pick that asked for it.
        "__dialog_result" => {
            port_window::pick::answer(id, args.get(0).cloned().unwrap_or(Value::Null));
        }
        // A click on a notification, once the window is up.
        "__toast_clicked" => notify::clicked(api, &args[0], &args[1]),
        // The main window went to the tray, started there, or came back.
        "__window_hidden" => api::update::switch::window_hidden(api, args[0] == true),
        // A Show me on another program's window is up or closed: whoever asked hears it.
        "__spotlight_closed" => {
            use panel_rest::ui_rpc::{spotlight_answer, SPOTLIGHT_CLOSED};
            let (api, args) = (Arc::clone(api), args.clone());
            tokio::spawn(async move { spotlight_answer(&api, SPOTLIGHT_CLOSED, &args).await });
        }
        _ => return false,
    }
    true
}

/// The stdout line writer once [`serve`] runs (launcher events go out beside the results).
static LAUNCHER_OUT: std::sync::OnceLock<std::sync::mpsc::Sender<String>> = std::sync::OnceLock::new();
/// The window made a call: it is there and reads the events. A backend that was started on
/// its own (a test) has none, and nobody would ever answer what it asks.
static WINDOW_SPOKE: AtomicBool = AtomicBool::new(false);

/// A window reads this backend's events and answers them.
pub fn launcher_attached() -> bool {
    WINDOW_SPOKE.load(Ordering::Relaxed)
}

/// One `{"t":"event"}` line for the window (`window_open`, `toast`, `dialog`, ...); dropped
/// before [`serve`] runs.
pub fn launcher_event(name: &str, data: Value) {
    if let Some(out) = LAUNCHER_OUT.get() {
        let _ = out.send(json!({"t": "event", "name": name, "data": data}).to_string());
    }
}

/// One thread writes stdout, so result lines never interleave.
fn stdout_writer() -> std::sync::mpsc::Sender<String> {
    let (tx, rx) = std::sync::mpsc::channel::<String>();
    std::thread::spawn(move || {
        use std::io::Write;
        for line in rx {
            let mut out = std::io::stdout().lock();
            if writeln!(out, "{line}").and_then(|()| out.flush()).is_err() {
                return;
            }
        }
    });
    tx
}

/// The workflow scheduler runs unless `DUCKY_WORKFLOW_SCHEDULER=off` (the tests). A `python`
/// left from older setups runs it too: there is no Python scheduler to hand it to.
fn rust_schedules(named: Option<&str>) -> bool {
    named.map(str::trim) != Some("off")
}

/// Whether this backend runs a background service the Python backend used to own (presence,
/// usage sender, UEFN watch, app services, start sweep). This is the only backend now, so
/// unset means on: nothing set these flags, and each service was silently off from
/// 1.2.534. `<name>=off` turns one off; any other value (a `python` left from older setups
/// too) keeps it on. Under the isolated tests, and with `DUCKY_SERVICES=off` (a test that
/// runs the real program: one added later is off too), a service runs only when the test
/// opts in with `rust`, because each one calls the site or touches UEFN.
pub fn owns_service(name: &str) -> bool {
    let tested = std::env::var_os("DUCKY_TESTS_ISOLATED_APPDATA").is_some() || std::env::var("DUCKY_SERVICES").is_ok_and(|all| all.trim() == "off");
    owns(std::env::var(name).ok().as_deref(), tested)
}

fn owns(named: Option<&str>, tested: bool) -> bool {
    match named.map(str::trim).unwrap_or_default() {
        "rust" => true,
        "off" => false,
        _ => !tested,
    }
}

/// What startup started, for `/__rs/health`: the workflow scheduler, and the agents' `/mcp`.
static SCHEDULER: AtomicBool = AtomicBool::new(false);
static MCP: AtomicBool = AtomicBool::new(false);

/// Agents' `Ducky-Backend mcp` relays to this process's `/mcp` once it is published. Not with
/// `DUCKY_MCP_PUBLISH=off` or under the parity tests' own data folder: they call `/mcp`
/// without the token publishing sets (they publish by route), and never touch the app's file.
fn publishes_mcp(named: Option<&str>, isolated: bool) -> bool {
    !isolated && named.map(str::trim) != Some("off")
}

/// The `/mcp` token of a backend that doesn't publish, for its hello line (its parent, a test
/// harness, sends it back); None when it publishes (agents read the published file).
pub fn unpublished_mcp_token() -> Option<String> {
    let publishes = publishes_mcp(std::env::var("DUCKY_MCP_PUBLISH").ok().as_deref(), std::env::var_os("DUCKY_TESTS_ISOLATED_APPDATA").is_some());
    (!publishes).then(mcp::server::unpublished_token)
}

async fn publish_mcp(origin: &str, api: &Arc<api::Api>) {
    if !publishes_mcp(std::env::var("DUCKY_MCP_PUBLISH").ok().as_deref(), std::env::var_os("DUCKY_TESTS_ISOLATED_APPDATA").is_some()) {
        return;
    }
    match mcp::server::start(origin, api).await {
        Ok(()) => MCP.store(true, Ordering::Relaxed),
        Err(why) => eprintln!("agents' MCP not published: {why}"),
    }
}

/// SIGTERM or SIGHUP, the two a Linux or macOS sign-out and shutdown send. Listening from
/// the call on: one sent before the returned future is first polled is not lost.
#[cfg(unix)]
fn close_signals() -> io::Result<impl Future<Output = ()> + Send + 'static> {
    use tokio::signal::unix::{signal, SignalKind};
    let (mut term, mut hup) = (signal(SignalKind::terminate())?, signal(SignalKind::hangup())?);
    Ok(async move {
        tokio::select! {
            _ = term.recv() => {}
            _ = hup.recv() => {}
        }
    })
}

/// `stop`, or a close signal: then the same graceful end as Quit. The system may kill the
/// process before that end is reached, so `closed` runs first, the moment the signal came.
#[cfg(unix)]
async fn stop_or_signal(stop: impl Future<Output = ()>, signals: impl Future<Output = ()>, closed: impl FnOnce() + Send + 'static) {
    tokio::select! {
        () = stop => {}
        () = signals => {
            let _ = tokio::task::spawn_blocking(closed).await;
        }
    }
}

/// How long requests still in flight may hold up a close. Every window keeps one open that waits
/// up to 20 s for the next event (`api::push::POLL_WAIT`), and the launcher ends this process 5 s
/// after its bye: everything after the last request has to fit in there.
const IN_FLIGHT: Duration = Duration::from_secs(1);

/// `served` to its end, or until `most` after `stopped`.
async fn finish_requests(served: impl Future<Output = io::Result<()>>, stopped: tokio::sync::oneshot::Receiver<()>, most: Duration) -> io::Result<()> {
    let late = async {
        let _ = stopped.await;
        tokio::time::sleep(most).await;
    };
    tokio::select! {
        ended = served => ended,
        () = late => Ok(()),
    }
}

/// Serve until `stop` resolves; requests in flight finish first, for [`IN_FLIGHT`] at most.
pub async fn serve(listener: TcpListener, stop: impl Future<Output = ()> + Send + 'static, calls: LauncherCalls) -> io::Result<()> {
    // The local-secret guard, before any request can be answered: every call must carry the
    // launcher's secret, on every OS. Set once; never logged or handed to a child.
    if let Some(secret) = api::router::secret_if_required() {
        api::router::require_local_secret(secret);
    }
    // Windows ends a sign-out through the launcher; here the backend gets the signal itself,
    // and without a handler each sign-out read as a crash at the next start.
    #[cfg(unix)]
    let stop = {
        let signals = close_signals();
        async move {
            match signals {
                Ok(signals) => stop_or_signal(stop, signals, || api::reports::boot::mark("closed", "")).await,
                Err(why) => {
                    eprintln!("close signals not caught: {why}");
                    stop.await;
                }
            }
        }
    };
    let repos = Arc::new(store::http::Repos::new(app_data_dir()));
    let perf = tokio::spawn(perf::run(Arc::clone(&repos)));
    let api = api::Api::new(Arc::clone(&repos), api::methods());
    // Walls, watchdog and PC check are connected before any program, server or terminal can
    // start (else the wrapper refuses with `NO_RULES`). It only registers hooks: no blocking.
    sandbox::start_up(&api);
    // Builds a stopped backend left `running` read interrupted from now on, on disk too.
    tokio::task::spawn_blocking(sandbox::builds::settle_all);
    // Drive letters a Ducky that was killed left mapped go now, not at the first walled run.
    tokio::task::spawn_blocking(sandbox::walls::drives::release_stale);
    let out = LAUNCHER_OUT.get_or_init(stdout_writer).clone();
    let launcher = tokio::spawn(answer_launcher(Arc::clone(&api), calls, out));
    // This is the app process: its UEFN calls run the island watch, which alerts here.
    bridge::island_host::install(Arc::clone(&api));
    bridge::island_host::set_alert(island_alert);
    tools::panel::ui::set_window_prepare(tools_window::spotlight::prepare_window_show);
    std::sync::LazyLock::force(&api::update::STARTED);
    let usage = owns_service("DUCKY_USAGE_SENDER").then(|| tokio::spawn(api::usage::run(Arc::clone(&api))));
    // The run's boot record (Setup's "did it open" check and the crash reports read it),
    // then `app.open` with how the run before ended (a new PC's first batch goes at once).
    {
        let (api, sends) = (Arc::clone(&api), usage.is_some());
        tokio::spawn(async move {
            let before = tokio::task::spawn_blocking(|| api::reports::boot::begin(api::site::app_version())).await.unwrap_or_default();
            if let Some(question) = api::reports::boot::crash_question(&before) {
                notify::start_alert(question);
            }
            // How far the run got and its memory from here on: 1.2.546's first crash report
            // read `Stages: launch 0.0s` with no heartbeat, so a start-up death and one hours
            // in looked the same. The page itself adds `page_started` ([`page_boot`]).
            let _ = tokio::task::spawn_blocking(|| api::reports::boot::stage("hello")).await;
            // A window that stays blank and never reports leaves `page_missing` in the record.
            tokio::spawn(panel_rest::panel::watch_for_page(tokio::time::sleep(panel_rest::panel::PAGE_LIMIT)));
            // This version started: reset its failed-start count in versions/boot.json
            // (Python's app_versions.clear_starts), or the next hops mark it bad.
            let versions = api::update::versions::Versions::of(api.repos.data_dir());
            let _ = tokio::task::spawn_blocking(move || versions.clear_starts(api::site::app_version())).await;
            // An update only swaps the app folder: the install's own files (the starter, the
            // uninstaller) follow the version that now runs, or they stay the old ones.
            // On its own: it may copy programs and ask Windows about their signatures, and the
            // heartbeat and `app.open` below never wait for it.
            if owns_service("DUCKY_INSTALL_REFRESH") {
                drop(tokio::task::spawn_blocking(api::update::versions::refresh_install));
            }
            tokio::spawn(api::reports::boot::run_heartbeat(|| crate::agent::turn::state::RUNS.running().len()));
            if sends {
                api::usage_events::app_opened(&api, &before, None).await;
                // The launcher asked before this start and passed the answer down.
                app_services::low_memory::count_start_answer(&api).await;
            }
        });
    }
    // Agents' shared tool server, started now: one left in the state file died with the last
    // app, and waiting for a new chat to start one left every agent without tools (S9.23).
    if owns_service("DUCKY_SHARED_MCP_START") {
        let api = Arc::clone(&api);
        tokio::spawn(async move {
            if let Ok(loaded) = api::settings::load(&api).await {
                mcp::passthrough::start_daemon(&loaded.fields, &app_data_dir()).await;
            }
        });
    }
    // No plugin panel is open yet: rows a crash left would tell a plugin its panel is open.
    if owns_service("DUCKY_PRESENCE_RESET") {
        let (api, began) = (Arc::clone(&api), store::now());
        tokio::spawn(async move {
            if let Ok(store) = api.repos.store().await {
                let _ = plugins::panel_presence::forget_all(store, began).await;
            }
        });
    }
    let closing = Arc::clone(&api);
    // The UEFN watch revives a crashed UEFN.
    if owns_service("DUCKY_UEFN_WATCH") {
        panel_misc::uefn_watch::start(Arc::clone(&api));
    }
    // UEFN's Verse popups on project open are answered: nothing waits behind them.
    if owns_service("DUCKY_POPUP_GUARD") {
        tools_window::guard::start(Arc::clone(&api));
    }
    // What the person changes outside Ducky (VS Code, UEFN) shows in Changes.
    if owns_service("DUCKY_EDIT_WATCH") {
        files::watch::start(Arc::clone(&api));
    }
    // A Ducky process in a connection loop is caught before Windows runs out of ports.
    if owns_service("DUCKY_SOCKET_WATCH") {
        api::socket_watch::start(Arc::clone(&api));
    }
    // The team keeper's minute tick: members and leads left idle with open steps go on.
    if owns_service("DUCKY_TEAM_KEEPER") {
        agent::teams::keep::start_ticker(Arc::clone(&api));
    }
    // The sandbox sweep: forgotten sandboxes and build folders go, ones with a keep note stay.
    if owns_service("DUCKY_SANDBOX_SWEEP") {
        sandbox::start_sweeper(Arc::clone(&api));
    }
    // The session services: the newest-bits ship and the Ducky sync loop between your PCs.
    if owns_service("DUCKY_APP_SERVICES") {
        app_services::start(Arc::clone(&api));
    }
    // 'Start with Windows' and the `uefn-ducky://` links were written by the old app's
    // installer only: since 1.2.534 a new PC had neither. Each start writes them again.
    if owns_service("DUCKY_SHELL_ENTRIES") {
        let api = Arc::clone(&api);
        tokio::spawn(async move { panel_chats::agent_settings::register_at_start(&api).await });
    }
    // The workflow scheduler (`DUCKY_WORKFLOW_SCHEDULER=off`: none, as in the tests).
    if rust_schedules(std::env::var("DUCKY_WORKFLOW_SCHEDULER").ok().as_deref()) {
        workflows::scheduler::start_scheduler(Arc::clone(&api));
        SCHEDULER.store(true, Ordering::Relaxed);
    }
    let origin = format!("http://127.0.0.1:{}", listener.local_addr()?.port());
    let _ = plugins::ORIGIN.set(origin.clone());
    publish_mcp(&origin, &api).await;
    // The plugin host: its pool now, so the plugin methods reach it. Its processes start
    // with the first call, or at once when the launcher names Rust's (`DUCKY_PLUGIN_HOST=rust`).
    // ponytail: until then Python's app may load the same plugins in its own process.
    let named = std::env::var("DUCKY_PLUGIN_HOST").ok();
    let env_path = |name: &str| std::env::var_os(name).filter(|v| !v.is_empty()).map(PathBuf::from);
    if let Some(cmd) = plugins::host_command(named.as_deref(), env_path("DUCKY_PLUGIN_PYTHON"), env_path("DUCKY_APP_DIR"), std::env::current_exe().ok()) {
        plugins::start(&api, cmd, named.as_deref().map(str::trim) == Some("rust")).await;
        // Installed Store plugins and skills update themselves.
        if owns_service("DUCKY_PLUGIN_UPDATES") {
            plugins::updates::start();
        }
    }
    // Each gates itself: the data-key fetch and one sealing pass (presence when named),
    // and the AppData sweep once the launcher names Rust's.
    api::account::settle_at_start(Arc::clone(&api));
    api::maintenance::sweep_at_start(Arc::clone(&api));
    let (stopping, stopped) = tokio::sync::oneshot::channel();
    let stop = async move {
        stop.await;
        let _ = stopping.send(());
    };
    let served = async { axum::serve(listener, routes(api)).with_graceful_shutdown(stop).await };
    let served = finish_requests(served, stopped, IN_FLIGHT).await;
    // Stopped on purpose: the next start must not read this run as a crash. Said first: the
    // launcher ends a backend that is still closing 5 s after its bye.
    api::reports::boot::mark("closed", "");
    // Every sandbox program and forward ends, then the walls' drive letters are unmapped.
    // ponytail: 15 s for the programs to end; past that the letters go anyway.
    let programs = async {
        if tokio::time::timeout(std::time::Duration::from_secs(15), sandbox::shutdown()).await.is_err() {
            let _ = tokio::task::spawn_blocking(sandbox::shut_down).await;
        }
    };
    // Beside them, for the same 5 s: team changes that still wait are sent, then the plugin hosts stop.
    tokio::join!(programs, plugins::close());
    perf.abort();
    launcher.abort();
    if let Some(usage) = usage {
        usage.abort();
        api::usage_events::app_closing(&closing).await;
    }
    // What the last seconds traced is stored before the process ends.
    if perf::waiting() {
        if let Ok(store) = repos.store().await {
            let _ = perf::flush(store).await;
        }
    }
    served
}

#[cfg(test)]
mod tests {
    use super::*;

    fn local() -> HeaderMap {
        HeaderMap::from_iter([(axum::http::header::HOST, "127.0.0.1:4199".parse().unwrap())])
    }

    fn api_in(name: &str) -> (Arc<api::Api>, PathBuf) {
        let dir = std::env::temp_dir().join(format!("ducky-panel-rpc-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        (api::Api::new(Arc::new(store::http::Repos::new(dir.clone())), panel_rest::methods()), dir)
    }

    #[tokio::test]
    async fn a_question_asked_here_is_answered_by_a_window_and_wakes_the_caller() {
        let (api, dir) = api_in("ask");
        let ask = json!({"method": "ask_user", "params": {"conv_id": "chat-rpc-1", "questions": [{"id": "go", "prompt": "Go?"}]}});
        let caller = tokio::spawn(panel_rpc(State(Arc::clone(&api)), local(), Bytes::from(ask.to_string())));
        // The fake window: it reads the request from its event poll and answers it.
        let page = api.push.poll(0, Duration::from_secs(5)).await;
        let request = page.events.iter().find(|e| e["type"] == "ui_rpc_request").expect("the question went to the windows");
        assert_eq!((&request["method"], &request["params"]["conv_id"]), (&json!("ask_user"), &json!("chat-rpc-1")));
        let rid = request["request_id"].as_str().unwrap().to_string();
        let answer = json!({"args": {"request_id": rid, "payload": {"ok": true, "answers": {"go": {"selected": ["yes"]}}}}});
        let (status, Json(answered)) = api::router::call(State(Arc::clone(&api)), Path("ui_rpc_respond".into()), local(), Bytes::from(answer.to_string())).await;
        assert_eq!((status, &answered["result"]), (StatusCode::OK, &json!(true)), "{answered}");
        let (status, Json(reply)) = tokio::time::timeout(Duration::from_secs(5), caller).await.expect("the caller woke").unwrap();
        assert_eq!(status, StatusCode::OK);
        assert_eq!(reply["result"]["answers"]["go"]["selected"], json!(["yes"]), "{reply}");
        // Answered: the chat's gate is open again, at once.
        let gate = json!({"method": "question_gate", "params": {"conv_id": "chat-rpc-1"}});
        let (_, Json(open)) = tokio::time::timeout(Duration::from_secs(5), panel_rpc(State(Arc::clone(&api)), local(), Bytes::from(gate.to_string()))).await.unwrap();
        assert_eq!(open, json!({"result": {"blocked": false}}));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_call_carrying_a_photo_is_not_refused_for_its_size() {
        let (api, dir) = api_in("big-body");
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/__panel_api/ui_rpc_respond", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, routes(api)).await });
        // Over axum's own 2 MB: a phone photo as base64.
        let body = json!({"args": {"request_id": "none", "payload": {"photo": "A".repeat(3 * 1024 * 1024)}}}).to_string();
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let reply = client.post(&url).header("content-type", "application/json").body(body).send().await.unwrap();
        assert_eq!(reply.status(), reqwest::StatusCode::OK);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn the_page_starting_keeps_the_version_an_update_swapped_in() {
        // 1.2.534 to 1.2.552 answered this route and wrote nothing: on Linux and macOS each
        // update was undone after a minute.
        let (api, dir) = api_in("page-boot");
        let versions = dir.join("versions");
        std::fs::create_dir_all(&versions).unwrap();
        std::fs::write(versions.join("appimage_swap.json"), json!({"version": api::site::app_version()}).to_string()).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/__panel_boot", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, routes(api)).await });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let kept = versions.join("appimage_swap.ok");
        for (said, started) in [(r#"{"error":"Could not load /assets/index.js"}"#, false), (r#"{"started":true}"#, true)] {
            let reply = client.post(&url).body(said).send().await.unwrap();
            assert_eq!(reply.status(), reqwest::StatusCode::OK);
            assert_eq!(kept.exists(), started, "{said}");
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_sandbox_tab_call_is_answered_on_its_own_route_with_time_for_the_engine() {
        // One engine command may take a minute and a machine look runs three: the 30 s every
        // other route gets is shorter than one of them.
        let command = crate::sandbox::vm::engine::CALL_LIMIT;
        assert!(guard::CALL_LIMIT < command && SANDBOX_CALL_LIMIT >= command * 3);
        let (api, dir) = api_in("sandbox-route");
        let body = json!({"args": {}}).to_string();
        // The method's own answer, asked without a route.
        let (status, Json(direct)) = api::router::call(State(Arc::clone(&api)), Path("sandbox_checks".into()), local(), Bytes::from(body.clone())).await;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/__panel_api/sandbox_checks", listener.local_addr().unwrap());
        // Building the routes panics if a tab method is routed twice.
        tokio::spawn(async move { axum::serve(listener, routes(api)).await });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let reply = client.post(&url).header("content-type", "application/json").body(body).send().await.unwrap();
        // The same answer through its route: a path no route serves answers no JSON at all.
        assert_eq!(reply.status().as_u16(), status.as_u16());
        let routed: Value = serde_json::from_str(&reply.text().await.unwrap()).expect("the method's JSON answer");
        assert_eq!(routed.get("ok"), direct.get("ok"), "{routed} / {direct}");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Every sandbox tool over `sandbox_call` was cut at the 30 s of the other routes, while its
    /// caller waited up to an hour for it.
    #[tokio::test]
    async fn a_long_sandbox_tool_is_answered_where_another_call_is_cut() {
        use api::{Method, Reach};
        let slow = || Method {
            run: |_, _| {
                Box::pin(async {
                    tokio::time::sleep(Duration::from_millis(600)).await;
                    Ok(json!({"ok": true, "output": "built"}))
                })
            },
            reach: Reach::ThisPc,
        };
        let (_, dir) = api_in("sandbox-tool");
        let methods = std::collections::HashMap::from([("sandbox_call", slow()), ("list_workflows", slow())]);
        let api = api::Api::new(Arc::new(store::http::Repos::new(dir.clone())), methods);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/__panel_api", listener.local_addr().unwrap());
        // The real routes, with a short limit in place of the 30 s.
        tokio::spawn(async move { axum::serve(listener, routes_under(api, Duration::from_millis(100))).await });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let ask = |method: &str, args: Value| client.post(format!("{base}/{method}")).header("content-type", "application/json").body(json!({"args": args}).to_string()).send();
        let (tool, other) = tokio::join!(ask("sandbox_call", json!({"name": "run", "args": {}})), ask("list_workflows", json!({})));
        let tool = tool.unwrap();
        assert_eq!(tool.status(), reqwest::StatusCode::OK);
        let said = tool.text().await.unwrap();
        assert!(said.contains("built"), "{said}");
        assert_eq!(other.unwrap().status(), reqwest::StatusCode::GATEWAY_TIMEOUT);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_sandbox_tools_route_outlasts_its_python_caller() {
        let source = include_str!("../../../../ducky_app/backend/tools/core/sandbox_tools.py");
        let table = source.split_once("\n_TIMEOUTS = {").expect("the table").1.split_once('}').unwrap().0;
        let waits: Vec<f64> = table.split(',').filter(|row| !row.trim().is_empty()).map(|row| row.rsplit(':').next().unwrap().trim().parse().expect(row)).collect();
        let longest = waits.iter().copied().fold(0.0, f64::max);
        assert!(waits.len() > 10 && longest >= 3600.0, "{waits:?}");
        assert!(SANDBOX_TOOL_LIMIT.as_secs_f64() > longest, "{longest}");
    }

    #[tokio::test]
    async fn the_broker_answers_this_pc_only_and_leaves_pythons_methods_to_python() {
        let (api, dir) = api_in("edges");
        let post = |headers: HeaderMap, body: Value| panel_rpc(State(Arc::clone(&api)), headers, Bytes::from(body.to_string()));
        let remote = HeaderMap::from_iter([(axum::http::header::HOST, "pc.uefnducky.org".parse().unwrap())]);
        assert_eq!(post(remote.clone(), json!({"method": "ask_user", "params": {}})).await.0, StatusCode::FORBIDDEN);
        assert_eq!(panel_rpc_leg(remote, "/__panel_rpc?id=x".parse().unwrap()).await.0, StatusCode::FORBIDDEN);
        assert_eq!(post(local(), json!({"method": "ask_user"})).await.0, StatusCode::BAD_REQUEST);
        assert_eq!(post(local(), json!({"method": "", "params": {}})).await.0, StatusCode::BAD_REQUEST);
        let (status, Json(lease)) = post(local(), json!({"method": "steer_take", "args": ["c"]})).await;
        assert_eq!((status, &lease["result"]["lease_id"]), (StatusCode::OK, &json!("")));
        let Json(pending) = post(local(), json!({"method": "steer_pending", "params": {"conv_id": "c"}})).await.1;
        assert_eq!(pending, json!({"result": {"pending": false}}));
        let (status, Json(no_id)) = panel_rpc_leg(local(), "/__panel_rpc".parse().unwrap()).await;
        assert_eq!((status, no_id), (StatusCode::BAD_REQUEST, json!({"error": "id required"})));
        // An id this broker never gave (Python's, or gone) answers at once.
        let Json(unknown) = panel_rpc_leg(local(), "/__panel_rpc?id=nope".parse().unwrap()).await.1;
        assert_eq!(unknown, json!({"result": {"error": "unknown request_id"}}));
        assert!(["localhost", "[::1]:1", "LOCALHOST:4199"].iter().all(|h| from_this_pc(&HeaderMap::from_iter([(axum::http::header::HOST, h.parse().unwrap())]))));
        assert!(!from_this_pc(&HeaderMap::from_iter([(axum::http::header::HOST, "127.0.0.1.evil.org".parse().unwrap())])));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_sent_turn_runs_until_its_stop() {
        let dir = std::env::temp_dir().join(format!("ducky-turn-stop-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let api = api::Api::new(Arc::new(store::http::Repos::new(dir.clone())), panel_chats::methods());
        // A model on 127.0.0.1 that takes each step and never answers: the turn runs until its Stop.
        let model = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", model.local_addr().unwrap());
        let held = tokio::spawn(async move {
            let mut open = Vec::new();
            while let Ok((socket, _)) = model.accept().await {
                open.push(socket);
            }
        });
        let (who, chats) = (api.repos.who().await.unwrap(), api.repos.chats().await.unwrap());
        let doc = json!({"id": "live-rs", "title": "live", "folder_id": "", "created": 1.0, "updated": 2.0, "model": "m", "provider": "fake"});
        let doc = doc.as_object().cloned().unwrap();
        let save = store::chat_messages::Save { project_id: "_no_project".into(), doc, messages: None, dirty_from: None, expect_rev: None, base_hashes: None, dirty_rows: Vec::new() };
        chats.conv_save(who, save).await.unwrap();
        panel_chats::send::set_fake_provider(&url);
        let call = |method: &str, args: Value| api::router::call(State(Arc::clone(&api)), Path(method.to_string()), local(), Bytes::from(json!({"args": args}).to_string()));
        let running = |reply: &Value| reply["result"].as_array().is_some_and(|ids| ids.contains(&json!("live-rs")));

        let Json(sent) = call("send_message", json!({"conv_id": "live-rs", "text": "Do the thing", "mode": "agent", "model": "m"})).await.1;
        assert!(sent["result"]["run_id"].as_str().is_some_and(|id| !id.is_empty()), "{sent}");
        let Json(listed) = call("list_running_agents", json!({})).await.1;
        assert!(running(&listed), "{listed}");
        let Json(stopped) = call("cancel_agent", json!({"conv_id": "live-rs"})).await.1;
        assert_eq!(stopped["result"], json!(true), "{stopped}");
        let Json(idle) = call("wait_for_agent_idle", json!({"conv_id": "live-rs", "timeout": 5.0})).await.1;
        assert_eq!(idle["result"], json!(true), "{idle}");
        // Never a kept answer: a stopped chat is off the list at once.
        let Json(listed) = call("list_running_agents", json!({})).await.1;
        assert!(!running(&listed), "{listed}");

        // A send that came while a stopped turn was still ending (a coding agent's takes up to
        // 15 s) is not left behind it: it is the chat's next run once that turn has ended.
        let Json(sent) = call("send_message", json!({"conv_id": "live-rs", "text": "Again", "mode": "agent", "model": "m"})).await.1;
        assert!(sent["result"]["run_id"].as_str().is_some_and(|id| !id.is_empty()), "{sent}");
        // Stopped and not yet ended: nothing else runs between these two calls.
        agent::turn::state::RUNS.cancel("live-rs", true);
        agent::turn::state::RUNS.queue_person_send("live-rs", "After the stop", "agent", Vec::new());
        let who = api.repos.who().await.unwrap();
        let said = |row: &Value| row["role"] == "user" && (row["text"] == "After the stop" || row["content"] == "After the stop");
        let mut rows = chats.messages_get(who.clone(), "live-rs".to_string()).await.unwrap_or_default();
        for _ in 0..250 {
            if rows.iter().any(said) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
            rows = chats.messages_get(who.clone(), "live-rs".to_string()).await.unwrap_or_default();
        }
        assert!(rows.iter().any(said), "{rows:?}");
        let Json(listed) = call("list_running_agents", json!({})).await.1;
        assert!(running(&listed), "the send's own run: {listed}");
        let Json(stopped) = call("cancel_agent", json!({"conv_id": "live-rs"})).await.1;
        assert_eq!(stopped["result"], json!(true), "{stopped}");
        let Json(idle) = call("wait_for_agent_idle", json!({"conv_id": "live-rs", "timeout": 5.0})).await.1;
        assert_eq!(idle["result"], json!(true), "{idle}");

        panel_chats::send::set_fake_provider("");
        held.abort();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_sign_out_signal_marks_the_run_closed_and_ends_the_serve() {
        extern "C" {
            fn raise(sig: i32) -> i32;
        }
        // SIGHUP and SIGTERM are 1 and 15 on Linux and macOS.
        for sig in [1, 15] {
            let signals = close_signals().expect("the handlers");
            let marked = Arc::new(AtomicBool::new(false));
            let seen = Arc::clone(&marked);
            let ended = stop_or_signal(std::future::pending::<()>(), signals, move || seen.store(true, Ordering::SeqCst));
            // SAFETY: the signal goes to this process, whose handler was set just above.
            assert_eq!(unsafe { raise(sig) }, 0);
            tokio::time::timeout(Duration::from_secs(5), ended).await.expect("the signal ends the serve");
            assert!(marked.load(Ordering::SeqCst), "marked closed before the shutdown: signal {sig}");
        }
        // Quit still ends it the usual way, with nothing marked by the signal path.
        let marked = Arc::new(AtomicBool::new(false));
        let seen = Arc::clone(&marked);
        stop_or_signal(std::future::ready(()), std::future::pending(), move || seen.store(true, Ordering::SeqCst)).await;
        assert!(!marked.load(Ordering::SeqCst));
    }

    #[test]
    fn the_scheduler_runs_unless_turned_off() {
        for (named, rust) in [(None, true), (Some(""), true), (Some("rust"), true), (Some("python"), true), (Some("off"), false)] {
            assert_eq!(rust_schedules(named), rust, "{named:?}");
        }
    }

    #[test]
    fn a_service_runs_unless_turned_off_or_in_the_isolated_tests() {
        for (named, isolated, runs) in [(None, false, true), (Some(""), false, true), (Some("rust"), false, true), (Some("off"), false, false), (Some("python"), false, true), (None, true, false), (Some("python"), true, false), (Some("rust"), true, true)] {
            assert_eq!(owns(named, isolated), runs, "{named:?} {isolated}");
        }
        // The install refresh writes the install folder and the shell entries the registry:
        // gated like the others (off above under the tests, on in the installed app).
        for name in ["DUCKY_INSTALL_REFRESH", "DUCKY_SHELL_ENTRIES", "DUCKY_PRESENCE_RESET"] {
            assert!(SERVICES.contains(&name), "{name}");
        }
    }

    /// Every background service `serve` starts, by its flag.
    const SERVICES: [&str; 13] = [
        "DUCKY_USAGE_SENDER",
        "DUCKY_INSTALL_REFRESH",
        "DUCKY_SHARED_MCP_START",
        "DUCKY_PRESENCE_RESET",
        "DUCKY_UEFN_WATCH",
        "DUCKY_POPUP_GUARD",
        "DUCKY_EDIT_WATCH",
        "DUCKY_SOCKET_WATCH",
        "DUCKY_TEAM_KEEPER",
        "DUCKY_SANDBOX_SWEEP",
        "DUCKY_APP_SERVICES",
        "DUCKY_SHELL_ENTRIES",
        "DUCKY_PLUGIN_UPDATES",
    ];

    /// A service started outside `owns_service` would run under the tests too, and one
    /// missing from the list above has nothing checking that it starts at all.
    #[test]
    fn every_service_serve_starts_is_gated_and_listed() {
        let text = std::fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src").join("lib.rs")).unwrap();
        let start = text.find("pub async fn serve(").unwrap();
        let body = &text[start..start + text[start..].find("\n}\n").unwrap()];
        let mut named: Vec<&str> = body.split(concat!("owns_service", "(\"")).skip(1).filter_map(|rest| rest.split('"').next()).collect();
        let mut listed = SERVICES.to_vec();
        named.sort_unstable();
        listed.sort_unstable();
        assert_eq!(named, listed);
    }

    /// Six services sat behind an opt-in `DUCKY_X=rust` flag no launcher ever set, so the
    /// installed app never ran them (offline PC, no remote connect, no sync). A new
    /// background service goes through `owns_service` instead.
    #[test]
    fn no_service_waits_for_a_flag_nobody_sets() {
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut stack = vec![src];
        let mut found = Vec::new();
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).unwrap().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                } else if path.extension().is_some_and(|e| e == "rs") {
                    let text = std::fs::read_to_string(&path).unwrap();
                    if text.contains(concat!("is_ok_and(|who| who == ", "\"rust\")")) {
                        found.push(path.display().to_string());
                    }
                }
            }
        }
        assert!(found.is_empty(), "opt-in service gates: {found:?}");
    }

    /// A folder's sources as one text each, without their tests.
    fn product_sources(dir: &std::path::Path, ends: &[&str]) -> Vec<String> {
        let (mut stack, mut found) = (vec![dir.to_path_buf()], Vec::new());
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).unwrap_or_else(|why| panic!("{}: {why}", dir.display())).flatten() {
                let (path, name) = (entry.path(), entry.file_name().to_string_lossy().into_owned());
                if path.is_dir() {
                    stack.push(path);
                } else if ends.iter().any(|end| name.ends_with(end)) && !name.contains(".test.") {
                    let text = std::fs::read_to_string(&path).unwrap().replace("\r\n", "\n");
                    found.push(text.split("\n#[cfg(test)]\nmod tests {").next().unwrap_or_default().to_string());
                }
            }
        }
        found
    }

    /// The backend, the window and the page call each other by plain words, and a word only one
    /// side knows is a feature that is dead without an error. From 1.2.534 to 1.2.553 no PC
    /// showed a notification: the window waited for `toast` and nobody sent it.
    #[test]
    fn every_word_between_backend_window_and_page_has_both_ends() {
        use std::collections::BTreeSet;
        let repo = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..");
        let words = |text: &str, pattern: &str| -> BTreeSet<String> { regex::Regex::new(pattern).unwrap().captures_iter(text).map(|c| c[1].to_string()).collect() };
        let backend = product_sources(&repo.join("native_launcher/crates/backend/src"), &[".rs"]).join("\n");
        let window = product_sources(&repo.join("native_launcher/app/src"), &[".rs"]).join("\n");
        let page = product_sources(&repo.join("ducky_app/frontend/ui_web/web/src"), &[".ts", ".tsx"]).join("\n");

        // Backend to window: each event has its arm in both windows, and no arm waits for nothing.
        let mut sent = words(&backend, r#"launcher_event\(\s*"(\w+)""#);
        sent.extend(words(&backend, r#""t": "event", "name": "(\w+)""#));
        assert!(sent.contains("toast") && sent.contains("window_open"), "{sent:?}");
        for file in ["ui.rs", "unix_ui.rs"] {
            let text = std::fs::read_to_string(repo.join("native_launcher/app/src").join(file)).unwrap().replace("\r\n", "\n");
            let at = text.find("fn on_event(").unwrap_or_else(|| panic!("{file} has no on_event"));
            let indent = at - text[..at].rfind('\n').map_or(0, |line| line + 1);
            let body = &text[at..];
            let body = &body[..body.find(&format!("\n{}}}\n", " ".repeat(indent))).expect("its end")];
            // Only the arms of its own `match`, not of one inside an arm.
            let arm = format!("\n{}\"", " ".repeat(indent + 8));
            let heard: BTreeSet<String> = body.split(&arm).skip(1).flat_map(|rest| words(&format!("\"{}", rest.split("=>").next().unwrap_or_default()), r#""(\w+)""#)).collect();
            let (dead, deaf): (Vec<_>, Vec<_>) = (sent.difference(&heard).collect(), heard.difference(&sent).collect());
            assert!(dead.is_empty(), "{file} doesn't know what the backend sends: {dead:?}");
            assert!(deaf.is_empty(), "{file} waits for what nobody sends: {deaf:?}");
        }

        // Window to backend: what it says by itself.
        let (asked, said) = (words(&window, r#""(__\w+)"\.into\(\)"#), &include_str!("lib.rs")[include_str!("lib.rs").find("fn window_said(").expect("window_said")..]);
        let known = words(&said[..said.find("_ => return false").expect("its last arm")], r#""(__\w+)" =>"#);
        assert_eq!(asked, known, "the window's words and the backend's `window_said`");

        // Window to page.
        let shown = words(&window, r#"event_message\(\s*"([\w-]+)""#);
        let unheard: Vec<_> = shown.iter().filter(|name| !page.contains(&format!("ducky-native-{name}"))).collect();
        assert!(unheard.is_empty(), "the page doesn't listen for the window's {unheard:?}");

        // Backend to page.
        let published = words(&backend, r#"publish\(\s*vec!\[\s*json!\(\{\s*"type":\s*"(\w+)""#);
        assert!(published.len() > 20 && published.contains("open_target"), "{published:?}");
        let unread: Vec<_> = published.iter().filter(|name| !page.contains(&format!("\"{name}\""))).collect();
        assert!(unread.is_empty(), "no page reads these events: {unread:?}");

        // The Settings tabs a clicked notification names are ones the page opens from there.
        let tabs = words(&backend, r#"const \w+_TAB: &str = "(\w+)""#);
        assert!(tabs.contains("Support"), "{tabs:?}");
        let opens = std::fs::read_to_string(repo.join("ducky_app/frontend/ui_web/web/src/remote/openFromParent.ts")).unwrap();
        let shut: Vec<_> = tabs.iter().filter(|tab| !opens.contains(&format!("\"{tab}\""))).collect();
        assert!(shut.is_empty(), "a click on these notifications opens nothing: {shut:?}");
    }

    #[test]
    fn mcp_is_published_unless_off_or_in_the_parity_tests_folder() {
        for (named, isolated, publish) in [(None, false, true), (Some(""), false, true), (Some("off"), false, false), (None, true, false)] {
            assert_eq!(publishes_mcp(named, isolated), publish, "{named:?} {isolated}");
        }
    }

    /// The panel methods (`api_contract.json`) only Python serves. Port one, then take it off.
    /// These were the deleted Python window's own (its wiring, and a sidebar-only layout the
    /// page no longer has), never called by the page (`test_no_orphan_methods.py` holds that).
    const STILL_PYTHON_METHODS: &[&str] = &["bind_tk_root", "bind_window", "get_sidebar_only_saved_bounds", "set_sidebar_only_layout"];

    /// Every panel method Rust answers: this backend's table, the UI port's routes, and the
    /// launcher's own window and pane methods.
    fn rust_served_methods() -> std::collections::HashSet<String> {
        let quoted = regex::Regex::new(r#""(\w+)""#).unwrap();
        let block = |text: &str, start: &str| -> Vec<String> {
            let from = text.find(start).unwrap_or_else(|| panic!("no {start}"));
            let body = &text[from..from + text[from..].find("];").unwrap()];
            quoted.captures_iter(body).map(|c| c[1].to_string()).collect()
        };
        let mut served: std::collections::HashSet<String> = api::methods().keys().map(|n| n.to_string()).collect();
        served.extend(include_str!("../../server/src/rust_methods.txt").split_whitespace().map(str::to_string));
        let port = regex::Regex::new(r#""/__panel_api/(\w+)""#).unwrap();
        served.extend(port.captures_iter(include_str!("../../server/src/lib.rs")).map(|c| c[1].to_string()));
        served.extend(block(include_str!("../../shim/src/lib.rs"), "pub const WINDOW_NAMES"));
        served.extend(block(include_str!("../../../app/src/browser_pane.rs"), "pub(super) const METHODS"));
        served.extend(block(include_str!("../../../app/src/capture.rs"), "pub(super) const METHODS"));
        served
    }

    #[test]
    fn every_panel_method_is_served_by_rust_or_on_the_still_python_list() {
        let contract: serde_json::Map<String, Value> = serde_json::from_str(include_str!("../../../../ducky_app/frontend/ui_web/api_contract.json")).unwrap();
        assert!(contract.len() > 500, "found only {} panel methods", contract.len());
        let served = rust_served_methods();
        let mut unported: Vec<&str> = contract.keys().map(String::as_str).filter(|n| !served.contains(*n) && !STILL_PYTHON_METHODS.contains(n)).collect();
        unported.sort_unstable();
        assert!(unported.is_empty(), "{} of {} panel methods only Python serves; port them or add to STILL_PYTHON_METHODS: {unported:?}", unported.len(), contract.len());
        let stale: Vec<&str> = STILL_PYTHON_METHODS.iter().copied().filter(|n| served.contains(*n) || !contract.contains_key(*n)).collect();
        assert!(stale.is_empty(), "served by Rust or gone, take off STILL_PYTHON_METHODS: {stale:?}");
    }

    #[test]
    fn hello_names_the_window_methods_and_results_fit_the_pipe() {
        let hello: Value = serde_json::from_str(&hello_line(4199)).unwrap();
        let window = hello["window_methods"].as_array().unwrap();
        assert!(window.contains(&json!("get_mcp_config")) && window.contains(&json!("test_key")), "{window:?}");
        assert!(!window.contains(&json!("list_workflows")));
        let ok: Value = serde_json::from_str(&result_line(&json!("js-1"), Ok(json!({"a": 1})))).unwrap();
        assert_eq!(ok, json!({"t": "result", "id": "js-1", "ok": true, "value": {"a": 1}}));
        let big: Value = serde_json::from_str(&result_line(&json!("js-2"), Ok(json!("x".repeat(MAX_LINE))))).unwrap();
        assert_eq!((&big["ok"], big["error"].as_str().unwrap().contains("bridge limit")), (&json!(false), true));
    }

    #[tokio::test]
    async fn a_launcher_call_is_answered_on_the_pipe() {
        let (api, dir) = api_in("pipe");
        let (tx, calls) = tokio::sync::mpsc::unbounded_channel();
        let (out, lines) = std::sync::mpsc::channel();
        let task = tokio::spawn(answer_launcher(api, calls, out));
        tx.send(json!({"t": "call", "id": "js-7", "name": "no_such_method", "args": []})).unwrap();
        let line = tokio::task::spawn_blocking(move || lines.recv_timeout(Duration::from_secs(5))).await.unwrap().unwrap();
        assert_eq!(serde_json::from_str::<Value>(&line).unwrap(), json!({"t": "result", "id": "js-7", "ok": false, "error": "method not allowed"}));
        task.abort();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn every_area_table_is_served_once() {
        let all = api::methods();
        for name in ["workflow_sync", "claim_tab", "appdata_open"].into_iter().chain(port_mcp::methods().into_keys()).chain(port_models::methods().into_keys()) {
            assert!(all.contains_key(name), "{name}");
        }
    }

    /// Setup's "Install" runs `ensure_starter_llm_gateways` as a bridge job; bridge jobs and
    /// workflow steps look names up in `api::methods()`, which once lacked the port_* tables.
    #[tokio::test]
    async fn a_bridge_job_finds_every_port_method() {
        let (api, dir) = api_in("bridge-job");
        let started = crate::workflows::services::method(
            &api,
            "bridge_job_start",
            json!({"name": "ensure_starter_llm_gateways", "args": [false]}),
        )
        .await
        .unwrap();
        assert_eq!(started["ok"], json!(true), "{started}");
        assert!(started["job_id"].as_str().is_some_and(|id| !id.is_empty()), "{started}");
        // A workflow step reaches the forwarded port_models calls the same way.
        let answer = crate::workflows::services::method(&api, "has_any_api_key", json!({})).await;
        assert!(!answer.as_ref().is_err_and(|e| e.starts_with(crate::workflows::services::NOT_HERE)), "{answer:?}");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// `serve` binds and answers; it can't run in a unit test, so its source is checked.
    #[test]
    fn the_backend_switches_the_guard_on_at_start_where_required() {
        let source = include_str!("lib.rs");
        let code = &source[..source.find("\nmod tests {").expect("the tests module")];
        let serve = &code[code.find("pub async fn serve(").expect("serve")..];
        let switch = "api::router::require_local_secret(secret)";
        assert_eq!(code.matches(switch).count(), 1, "switched on exactly once");
        assert_eq!(code.matches("api::router::secret_if_required()").count(), 1);
        let on = serve.find(switch).expect("inside serve");
        let listening = serve.find("axum::serve(listener").expect("serve listens");
        assert!(on < listening, "the guard is on before the listener serves");
        assert!(on < serve.find("answer_launcher").expect("launcher calls"), "and before anything else starts");
    }

    #[test]
    fn the_backend_connects_the_sandbox_at_start() {
        let source = include_str!("lib.rs");
        let code = &source[..source.find("\nmod tests {").expect("the tests module")];
        let serve = &code[code.find("pub async fn serve(").expect("serve")..];
        let call = "sandbox::start_up(&api)";
        assert_eq!(code.matches("sandbox::start_up(").count(), 1, "connected exactly once");
        let on = serve.find(call).expect("inside serve");
        assert!(on < serve.find("axum::serve(listener").expect("serve listens"), "before the listener serves");
        assert!(on < serve.find("answer_launcher").expect("launcher calls"), "before launcher calls are answered");
    }

    #[test]
    fn the_backend_gives_its_drive_letters_back_at_exit_and_takes_stale_ones_at_start() {
        let source = include_str!("lib.rs");
        let code = &source[..source.find("\nmod tests {").expect("the tests module")];
        let serve = &code[code.find("pub async fn serve(").expect("serve")..];
        let listening = serve.find("axum::serve(listener").expect("serve listens");
        // A killed Ducky's letters: at start, off the async threads.
        let stale = serve.find("spawn_blocking(sandbox::walls::drives::release_stale)").expect("stale letters at start");
        assert!(serve.find("sandbox::start_up(&api)").unwrap() < stale && stale < listening);
        // A normal stop: the programs end, then the letters are unmapped, even when the programs are slow.
        let exit = serve.find("sandbox::shutdown()").expect("the sandbox shuts down with the backend");
        assert!(listening < exit && exit < serve.find("spawn_blocking(sandbox::shut_down)").expect("the letters go anyway"));
    }

    /// A window's wait for events held every close until the launcher ended the backend: nothing
    /// after it ran. A request that is nearly done still gets its answer.
    #[tokio::test]
    async fn an_open_wait_for_events_never_holds_a_close_up() {
        use std::time::Instant;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let waits = |ms: u64| get(move || async move { tokio::time::sleep(Duration::from_millis(ms)).await });
        let app = Router::new().route("/events", waits(60_000)).route("/save", waits(300));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let at = listener.local_addr().unwrap();
        let (stop, asked) = tokio::sync::oneshot::channel::<()>();
        let (stopping, stopped) = tokio::sync::oneshot::channel();
        let stop_seen = async move {
            let _ = asked.await;
            let _ = stopping.send(());
        };
        let served = async { axum::serve(listener, app).with_graceful_shutdown(stop_seen).await };
        let served = tokio::spawn(finish_requests(served, stopped, IN_FLIGHT));
        let ask = |path: &'static str| async move {
            let mut wire = tokio::net::TcpStream::connect(at).await.unwrap();
            wire.write_all(format!("GET {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n").as_bytes()).await.unwrap();
            wire
        };
        let (_open, mut save) = (ask("/events").await, ask("/save").await);
        tokio::time::sleep(Duration::from_millis(100)).await;
        let began = Instant::now();
        stop.send(()).unwrap();
        served.await.unwrap().unwrap();
        assert!(began.elapsed() < Duration::from_secs(3), "{:?}", began.elapsed());
        let mut answer = String::new();
        save.read_to_string(&mut answer).await.unwrap();
        assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
    }

    /// The launcher ends a backend 5 s after its bye: a close that was still working then read as
    /// a crash at the next start, and team changes that waited were never sent.
    #[test]
    fn a_close_is_written_down_first_and_sends_the_teams_changes() {
        let source = include_str!("lib.rs");
        let code = &source[..source.find("\nmod tests {").expect("the tests module")];
        let serve = &code[code.find("pub async fn serve(").expect("serve")..];
        let end = &serve[serve.find("axum::serve(listener").expect("serve listens")..];
        assert!(end.contains("finish_requests(served, stopped, IN_FLIGHT)"), "no open request holds it up");
        let closed = end.find("boot::mark(\"closed\", \"\")").expect("the run is marked closed");
        assert!(closed < end.find("sandbox::shutdown()").expect("the sandbox"), "before anything that can take long");
        assert!(end.contains("tokio::join!(programs, plugins::close());") && !end.contains("plugins::stop()"));
        // The install's refresh runs beside the start, never ahead of the heartbeat.
        assert!(serve.contains("drop(tokio::task::spawn_blocking(api::update::versions::refresh_install));"));
    }

    /// Every route has a body cap, and it still fits the biggest real upload (a 200 MB
    /// video sent as base64).
    #[test]
    fn request_bodies_are_capped_but_fit_a_video() {
        let source = include_str!("lib.rs");
        let code = &source[..source.find("\nmod tests {").expect("the tests module")];
        assert!(!code.contains("DefaultBodyLimit::disable()"), "no route takes an unlimited body");
        assert!(code.contains(".layer(DefaultBodyLimit::max(MAX_BODY_BYTES))"));
        const { assert!(MAX_BODY_BYTES > 200 * 1024 * 1024 * 4 / 3 + 1024 * 1024) };
    }

    /// A shipped build has no `/__rs/*` probe: they mount only with the parity-tests feature
    /// (never a default) and the tests' environment, behind the secret and this PC's Host.
    #[test]
    fn the_test_probes_are_compiled_only_into_the_parity_build() {
        let source = include_str!("lib.rs");
        let code = &source[..source.find("\nmod tests {").expect("the tests module")];
        let gate = "#[cfg(feature = \"parity-tests\")]\nfn with_test_probes(";
        let start = code.find(gate).expect("the probes are compiled only with the feature");
        let end = start + code[start..].find("\n}\n").expect("its end");
        let body = &code[start..end];
        assert!(body.contains("if std::env::var_os(\"DUCKY_TESTS_ISOLATED_APPDATA\").is_none() {\n        return (routes, mcp);"), "only the tests' environment mounts them");
        assert!(body.contains("tests.route_layer(axum::middleware::from_fn(test_route_guard))"), "guarded");
        for (at, _) in code.match_indices("\"/__rs/") {
            // `/__rs/health` is the launcher's own liveness check: it is in every build.
            if code[at..].starts_with("\"/__rs/health\"") {
                continue;
            }
            assert!(start < at && at < end, "a /__rs/ route outside the parity block at byte {at}");
        }
        let manifest = include_str!("../Cargo.toml");
        let defaults = manifest.split("\n[features]").nth(1).unwrap_or_default().lines().find(|l| l.starts_with("default"));
        assert!(defaults.is_none_or(|l| !l.contains("parity-tests")), "parity-tests is never a default feature");
    }
}
