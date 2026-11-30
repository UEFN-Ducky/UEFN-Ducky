//! Ducky's UI port, served by the launcher.
//!
//! Static UI files come straight from the version folder, so the page paints before the
//! Python backend is up. Backend paths (`/api/*`, `/__*`), websocket upgrades and every
//! path with no file here (plugin panels under `/plugin-ui/`, fonts, chat attachments,
//! generated images) are held until the backend's hello gives its origin, then tunnelled
//! to it byte for byte. Requests still held when the hold window (30 s from start) ends get
//! a 503 (a missing file a 404).
//!
//! Paths under [`RUST_PATHS`], the question broker and every panel method the Rust backend
//! serves ([`RUST_METHODS`]) go to the Rust backend (`Ducky-Backend`) while it is up;
//! without it they go to the Python backend like every other path.

pub mod port;
pub mod remote;

use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

pub const DEFAULT_HOLD: Duration = Duration::from_secs(30);

/// Every `/__panel_api/<name>` the Rust backend serves, one name a line. The backend's test
/// `api::router::tests::every_served_method_is_routed_to_rust` keeps it equal to its method
/// table (this crate can't link that one), so a ported method routes to Rust by itself.
pub const RUST_METHODS: &str = include_str!("rust_methods.txt");

/// A panel method the Rust backend serves; the turn and update calls follow their switch.
/// ponytail: a line scan of ~500 names per panel call; a set if it ever shows in a profile.
pub fn ported(path: &str) -> bool {
    let served = path.strip_prefix("/__panel_api/").is_some_and(|name| RUST_METHODS.lines().any(|m| m.trim() == name));
    served && !routed(TURN_PATHS, path) && !routed(UPDATE_PATHS, path)
}

/// Paths the Rust backend answers besides its panel methods: an entry ending in `/` is a
/// prefix, any other the whole path (`/__panel_api/get_settings`).
pub const RUST_PATHS: &[&str] = &[
    "/__rs/",
    "/__panel_api/get_appearance",
    // The sidebar's folders and chats (R5.7): a move or delete stops the chat's agent.
    "/__panel_api/list_folders",
    "/__panel_api/list_conversations",
    "/__panel_api/list_all_conversations",
    "/__panel_api/list_conversations_for_file",
    "/__panel_api/create_folder",
    "/__panel_api/rename_folder",
    "/__panel_api/rename_conversation",
    "/__panel_api/set_muted",
    "/__panel_api/delete_folder",
    "/__panel_api/delete_conversation",
    "/__panel_api/move_conversation",
    "/__panel_api/apply_sidebar_layout",
    "/__panel_api/group_set_leader",
    "/__panel_api/group_remove",
    "/__panel_api/list_local_chats",
    "/__panel_api/adopt_local_chats",
    "/__panel_api/delete_local_chats",
    // A chat's page (R5.6b): a turn running in this backend shows as running.
    "/__panel_api/load_messages",
    "/__panel_api/load_tool_result",
    "/__panel_api/load_tool_file_edits",
    // Ports with no state of Python's (Wire 2): the workspace search, skill drafts, fonts.
    "/__panel_api/search_workspace",
    "/__panel_api/replace_workspace",
    "/__panel_api/draft_skill_pack",
    "/__panel_api/draft_subskill",
    "/__panel_api/cache_font",
    "/__fonts/",
    // A chat's permissions, duckies and setup (R7-G1): rows of the chats and settings stores.
    "/__panel_api/set_agent_allow_everything",
    "/__panel_api/get_agent_permissions",
    "/__panel_api/set_agent_permission_mode",
    "/__panel_api/remove_agent_permission_rule",
    "/__panel_api/clear_agent_permission_rules",
    "/__panel_api/list_saved_agent_permissions",
    "/__panel_api/revoke_saved_agent_permission",
    "/__panel_api/list_agent_profiles",
    "/__panel_api/archive_agent_profile",
    "/__panel_api/unarchive_agent_profile",
    "/__panel_api/save_agent_profile",
    "/__panel_api/save_agent_profile_override",
    "/__panel_api/delete_agent_profile",
    "/__panel_api/duplicate_agent_profile",
    "/__panel_api/save_chat_file",
    "/__panel_api/create_conversation",
    "/__panel_api/finish_first_run_setup",
    "/__panel_api/apply_ducky_config",
    "/__panel_api/get_conversation_skills",
    "/__panel_api/set_conversation_skills",
    "/__panel_api/set_conversation_skill_selection",
    "/__panel_api/set_default_skill_selection",
    "/__panel_api/set_default_enabled_skills",
    "/__panel_api/set_conversation_ducky_style",
    "/__panel_api/list_ducky_catalog",
    "/__panel_api/upload_custom_ducky",
    "/__panel_api/delete_custom_ducky",
    "/__panel_api/list_custom_verse_templates",
    "/__panel_api/get_custom_verse_template",
    "/__panel_api/save_custom_verse_template",
    "/__panel_api/delete_custom_verse_template",
    // The Changes drawer (R7-G2): the journal on disk, whichever backend wrote it.
    "/__panel_api/list_changesets",
    "/__panel_api/get_changeset",
    "/__panel_api/get_changeset_entry_contents",
    "/__panel_api/revert_changeset_entry",
    "/__panel_api/revert_changeset",
    "/__panel_api/archive_changesets",
    "/__panel_api/delete_changeset_entries",
    "/__panel_api/clear_changesets",
];

/// A person's turns: send, Stop, steer, held messages, Continue, resend, restart from here.
/// They go to Rust together, unless `DUCKY_AGENT_RUNNER=python` ([`rust_runs_chats`]); split,
/// a Stop or a steer sent to one backend misses the turn the other runs.
pub const TURN_PATHS: &[&str] = &[
    "/__panel_api/send_message",
    "/__panel_api/cancel_agent",
    "/__panel_api/steer_message",
    "/__panel_api/list_running_agents",
    "/__panel_api/wait_for_agent_idle",
    "/__panel_api/continue_interrupted",
    "/__panel_api/resend_last_user_message",
    "/__panel_api/run_held_messages",
    "/__panel_api/held_for_model",
    "/__panel_api/rewind_to_message",
];

/// The Rust backend runs a person's turns unless `DUCKY_AGENT_RUNNER=python` (the backend
/// reads the same variable; its `agent_runner` setting hands a turn on to Python from
/// there). Read once.
pub fn rust_runs_chats() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| turns_on(std::env::var("DUCKY_AGENT_RUNNER").ok().as_deref()))
}

/// Rust unless this switch (`DUCKY_AGENT_RUNNER`, `DUCKY_UPDATER`) says `python`.
fn turns_on(env: Option<&str>) -> bool {
    !env.is_some_and(|who| who.trim().eq_ignore_ascii_case("python"))
}

/// `path` is one of [`TURN_PATHS`] and Rust runs the turns (`on`).
pub fn turn_routed(on: bool, path: &str) -> bool {
    on && routed(TURN_PATHS, path)
}

/// The broker, the ported methods, and the groups that move together on their switch.
fn switched(path: &str) -> bool {
    routed(QUESTION_BROKER, path) || ported(path) || update_routed(rust_updates(), path) || turn_routed(rust_runs_chats(), path)
}

/// The app update's calls (R7.2j): the status, the background updater and the Setup
/// download. They go to Rust together unless `DUCKY_UPDATER=python` names Python's updater
/// the one that runs ([`rust_updates`]): split, one backend would download while the
/// other got the window's reports.
pub const UPDATE_PATHS: &[&str] = &[
    "/__panel_api/get_app_update_status",
    "/__panel_api/run_network_test",
    "/__panel_api/get_auto_update_status",
    "/__panel_api/report_update_ui",
    "/__panel_api/apply_auto_update_now",
    "/__panel_api/check_auto_update_now",
    "/__panel_api/apply_update",
    "/__panel_api/get_update_progress",
    "/__panel_api/cancel_update",
    "/__panel_api/launch_uninstall",
];

/// The Rust backend's updater runs unless `DUCKY_UPDATER=python` (the backends read the
/// same variable). Read once.
pub fn rust_updates() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| turns_on(std::env::var("DUCKY_UPDATER").ok().as_deref()))
}

/// `path` is one of [`UPDATE_PATHS`] and the Rust updater is the one (`on`).
pub fn update_routed(on: bool, path: &str) -> bool {
    on && routed(UPDATE_PATHS, path)
}

/// The question broker (`backend/src/panel_rest/ui_rpc.rs`) lives in one process: the
/// tools' requests (`/__panel_rpc`) and the windows' answers to them go to Rust together
/// (a test checks it). An unanswered question is kept by whichever backend asked it, so it
/// survives a reload or restart on either.
pub const QUESTION_BROKER: &[&str] = &[
    "/__panel_rpc",
    "/__panel_api/ui_rpc_respond",
    "/__panel_api/ui_rpc_pending_questions",
    "/__panel_api/ui_rpc_ack",
    "/__panel_api/ui_rpc_claim",
    "/__panel_api/ui_rpc_active",
];

/// `/__panel_rpc` methods that are not the broker's: they stay on the Python backend even
/// when the broker moved (the held messages, workflow and agent runs, the Tk spotlight).
pub const PYTHON_RPC: &[&str] = &["steer_take", "steer_ack", "steer_pending", "workflow_start", "agent_runs", "window_show"];

/// True when the Rust backend answers this path.
pub fn is_rust(path: &str) -> bool {
    routed(RUST_PATHS, path) || switched(path)
}

/// True when the Rust backend answers this request. It answers a panel call from this PC
/// only: a phone or the website (any other Host) is signed in with the Python backend,
/// until this port owns the remote sign-in ([`Server::own_remote_auth`]).
pub fn goes_to_rust(head: &Head) -> bool {
    to_rust(RUST_PATHS, head, false)
}

/// `remote_signed_in`: this port signed that other Host in itself, so its panel calls are
/// the Rust backend's too (which still refuses it what only this PC may call).
fn to_rust(paths: &[&str], head: &Head, remote_signed_in: bool) -> bool {
    (routed(paths, &head.path) || switched(&head.path)) && (head.local || remote_signed_in || !head.path.starts_with("/__panel"))
}

/// Where one `POST /__panel_rpc` goes once the broker moved: Rust, unless its method is
/// one of [`PYTHON_RPC`] (or the body is no JSON object, which Python refuses as before).
pub fn rpc_goes_to_rust(body: &[u8]) -> bool {
    let payload: serde_json::Value = serde_json::from_slice(body).unwrap_or_default();
    let method = payload["method"].as_str().map(str::trim).unwrap_or_default();
    payload.is_object() && !PYTHON_RPC.contains(&method)
}

/// The Host header names this PC (`panel_httpd.host_is_local`).
pub(crate) fn host_is_local(host: &str) -> bool {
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

fn routed(paths: &[&str], path: &str) -> bool {
    paths.iter().any(|p| if p.ends_with('/') { path.starts_with(p) } else { path == *p })
}
const MAX_HEAD: usize = 64 * 1024;
/// A `/__panel_rpc` body read whole to pick its backend (a question with its options).
const MAX_RPC_BODY: usize = 4 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
enum GateState {
    Waiting,
    Open(SocketAddr),
    Closed,
}

/// Where backend requests go: waiting, released to an address, or closed (503).
#[derive(Debug)]
pub struct Gate {
    state: Mutex<GateState>,
    cv: Condvar,
    deadline: Instant,
}

impl Gate {
    pub fn new(hold: Duration) -> Self {
        Gate { state: Mutex::new(GateState::Waiting), cv: Condvar::new(), deadline: Instant::now() + hold }
    }

    /// Release held and future requests to the backend.
    pub fn release(&self, addr: SocketAddr) {
        *self.state.lock().unwrap() = GateState::Open(addr);
        self.cv.notify_all();
    }

    /// The backend is gone for good: answer 503 at once.
    pub fn close(&self) {
        *self.state.lock().unwrap() = GateState::Closed;
        self.cv.notify_all();
    }

    /// Back to holding (a backend restart); the hold window does not restart.
    pub fn hold(&self) {
        *self.state.lock().unwrap() = GateState::Waiting;
    }

    /// The backend address when released, without waiting.
    pub fn now(&self) -> Option<SocketAddr> {
        match &*self.state.lock().unwrap() {
            GateState::Open(a) => Some(*a),
            _ => None,
        }
    }

    /// The backend address, waiting until release or the hold deadline.
    pub fn wait(&self) -> Option<SocketAddr> {
        let mut st = self.state.lock().unwrap();
        loop {
            match &*st {
                GateState::Open(a) => return Some(*a),
                GateState::Closed => return None,
                GateState::Waiting => {
                    let now = Instant::now();
                    if now >= self.deadline {
                        return None;
                    }
                    st = self.cv.wait_timeout(st, self.deadline - now).unwrap().0;
                }
            }
        }
    }
}

/// `http://127.0.0.1:N` (the hello `origin`) to a socket address.
pub fn origin_addr(origin: &str) -> Option<SocketAddr> {
    let rest = origin.strip_prefix("http://").unwrap_or(origin);
    let host = rest.split('/').next()?;
    host.to_socket_addrs().ok()?.find(|a| a.is_ipv4()).or_else(|| host.to_socket_addrs().ok()?.next())
}

/// Folders static files come from, first match wins (index.html from the first). Hashed
/// asset names are unique per build, so a page loaded from an older root keeps finding its
/// chunks after [`Server::prefer_root`] puts the backend's own build first.
type Roots = Arc<Mutex<Vec<PathBuf>>>;
/// The remote sign-in, once this port owns it ([`Server::own_remote_auth`]).
type RemoteSlot = Arc<Mutex<Option<Arc<remote::Auth>>>>;

/// A running UI server.
pub struct Server {
    addr: SocketAddr,
    gate: Arc<Gate>,
    rust: Arc<Gate>,
    stop: Arc<AtomicBool>,
    roots: Roots,
    remote: RemoteSlot,
}

/// What one connection needs to route its request.
struct Routes {
    roots: Vec<PathBuf>,
    gate: Arc<Gate>,
    rust: Arc<Gate>,
    rust_paths: &'static [&'static str],
    remote: Option<Arc<remote::Auth>>,
}

impl Server {
    /// Bind `127.0.0.1:port` (0 = any, for tests) and serve `root`.
    pub fn bind(port: u16, root: impl Into<PathBuf>, hold: Duration) -> io::Result<Server> {
        let listener = TcpListener::bind(("127.0.0.1", port))?;
        Ok(Server::start(listener, root.into(), hold))
    }

    pub fn start(listener: TcpListener, root: PathBuf, hold: Duration) -> Server {
        Server::start_with(listener, root, hold, RUST_PATHS)
    }

    /// [`Server::start`] with its own routed paths (tests: a group not yet moved).
    pub fn start_with(listener: TcpListener, root: PathBuf, hold: Duration, rust_paths: &'static [&'static str]) -> Server {
        let addr = listener.local_addr().expect("local addr");
        let gate = Arc::new(Gate::new(hold));
        // Never waited on: a request only goes to Rust when it is up right now.
        let rust = Arc::new(Gate::new(Duration::ZERO));
        let stop = Arc::new(AtomicBool::new(false));
        let roots: Roots = Arc::new(Mutex::new(vec![root]));
        let remote: RemoteSlot = Arc::default();
        let (g, rs, s, r, rm) = (gate.clone(), rust.clone(), stop.clone(), roots.clone(), remote.clone());
        thread::spawn(move || {
            for conn in listener.incoming() {
                if s.load(Ordering::SeqCst) {
                    break;
                }
                if let Ok(stream) = conn {
                    let routes = Routes { roots: r.lock().unwrap().clone(), gate: g.clone(), rust: rs.clone(), rust_paths, remote: rm.lock().unwrap().clone() };
                    thread::spawn(move || {
                        let _ = handle(stream, &routes);
                    });
                }
            }
        });
        Server { addr, gate, rust, stop, roots, remote }
    }

    /// From now on this port signs remote browsers in and refuses the ones it did not
    /// (`/__remote_login`, the cookie check, one Remote View viewer), before any backend
    /// sees them. ponytail: the launcher calls this only once no backend checks remote
    /// cookies of its own (R7.3 deletes Python's); until then Python keeps that state.
    pub fn own_remote_auth(&self, auth: Arc<remote::Auth>) {
        *self.remote.lock().unwrap() = Some(auth);
    }

    /// Serve `root` first from now on (the build the backend runs); earlier roots stay as
    /// fallbacks for pages already loaded from them.
    pub fn prefer_root(&self, root: impl Into<PathBuf>) {
        let root = root.into();
        let mut roots = self.roots.lock().unwrap();
        roots.retain(|r| r != &root);
        roots.insert(0, root);
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn gate(&self) -> &Arc<Gate> {
        &self.gate
    }

    /// Where [`RUST_PATHS`] go: release it to the Rust backend's address, close it when
    /// that backend is gone.
    pub fn rust_gate(&self) -> &Arc<Gate> {
        &self.rust
    }

    /// Release backend requests to the hello `origin`; false when it does not parse.
    pub fn release_origin(&self, origin: &str) -> bool {
        match origin_addr(origin) {
            Some(a) => {
                self.gate.release(a);
                true
            }
            None => false,
        }
    }

    /// Stop accepting (connections in flight finish).
    pub fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect_timeout(&self.addr, Duration::from_millis(200));
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Parsed request head: what routing needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Head {
    pub method: String,
    pub path: String,
    pub websocket: bool,
    /// The Host header names this PC.
    pub local: bool,
}

pub fn parse_head(head: &[u8]) -> Option<Head> {
    let text = std::str::from_utf8(head).ok()?;
    let mut lines = text.split("\r\n");
    let mut first = lines.next()?.split(' ');
    let method = first.next()?.to_string();
    let target = first.next()?;
    let path = target.split(['?', '#']).next().unwrap_or("/").to_string();
    let (mut websocket, mut local) = (false, false);
    for l in lines {
        let mut kv = l.splitn(2, ':');
        let k = kv.next().unwrap_or("").trim();
        let v = kv.next().unwrap_or("").trim();
        websocket |= k.eq_ignore_ascii_case("upgrade") && v.eq_ignore_ascii_case("websocket");
        local |= k.eq_ignore_ascii_case("host") && host_is_local(v);
    }
    Some(Head { method, path, websocket, local })
}

/// True when the backend answers this request (held until hello).
pub fn is_backend(head: &Head) -> bool {
    head.websocket || head.path == "/api" || head.path.starts_with("/api/") || head.path.starts_with("/__")
}

fn handle(mut client: TcpStream, routes: &Routes) -> io::Result<()> {
    client.set_read_timeout(Some(Duration::from_secs(30)))?;
    let mut buf = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];
    let end = loop {
        let n = client.read(&mut chunk)?;
        if n == 0 {
            return Ok(());
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(i) = find(&buf, b"\r\n\r\n") {
            break i + 4;
        }
        if buf.len() > MAX_HEAD {
            return respond(&mut client, 431, "text/plain", b"request head too large", false);
        }
    };
    let head = match parse_head(&buf[..end]) {
        Some(h) => h,
        None => return respond(&mut client, 400, "text/plain", b"bad request", false),
    };
    // A request that got this far past an owned remote sign-in was authorized by it.
    let mut to_rust = to_rust(routes.rust_paths, &head, routes.remote.is_some());
    if to_rust && head.path == "/__panel_rpc" && head.method == "POST" {
        // The method picks the backend: read the whole (small) body first.
        let want = content_length(&buf[..end]).filter(|n| *n <= MAX_RPC_BODY).unwrap_or(0);
        while buf.len() < end + want {
            let n = client.read(&mut chunk)?;
            if n == 0 {
                return Ok(());
            }
            buf.extend_from_slice(&chunk[..n]);
        }
        to_rust = rpc_goes_to_rust(&buf[end..]);
    }
    client.set_read_timeout(None)?;
    let mut viewer = None;
    if let Some(auth) = &routes.remote {
        match remote_gate(&mut client, auth, &head, &buf[..end])? {
            Remote::Answered => return Ok(()),
            Remote::Viewer(id) => viewer = Some((auth, id)),
            Remote::Pass => {}
        }
    }
    let served = route(client, routes, &head, &buf, to_rust);
    if let Some((auth, id)) = viewer {
        auth.forget_viewer(id);
    }
    served
}

fn route(mut client: TcpStream, routes: &Routes, head: &Head, buf: &[u8], to_rust: bool) -> io::Result<()> {
    let (roots, gate, rust) = (&routes.roots, &routes.gate, &routes.rust);
    // Rust down or mid-restart: the connect fails and Python answers, as before the move.
    if let Some(upstream) = rust.now().filter(|_| to_rust).and_then(connect) {
        if head.path == "/__panel_rpc" && head.method == "GET" {
            // A re-poll leg of a request Python's broker gave (a desktop spotlight) is Python's.
            if let Some(answer) = rust_leg(upstream, buf) {
                client.write_all(&answer)?;
                let _ = client.shutdown(Shutdown::Both);
                return Ok(());
            }
        } else {
            return tunnel(client, upstream, buf);
        }
    }
    let backend = is_backend(head);
    // The Python server answers more than /api and /__ (plugin panels' kit CSS/JS sat on 404:
    // every plugin drew as bare HTML), so anything without a file here is the backend's.
    let root = roots.iter().find(|r| resolve_static(r, &head.path).is_some_and(|f| f.is_file()));
    match root {
        Some(root) if !backend => serve_static(&mut client, root, head),
        _ => match gate.wait() {
            Some(addr) => match connect(addr) {
                Some(upstream) => tunnel(client, upstream, buf),
                None => respond(&mut client, 502, "text/plain", b"Ducky backend unreachable", false),
            },
            None if backend => respond(&mut client, 503, "text/plain", b"Ducky backend not ready", false),
            None => respond(&mut client, 404, "text/plain", b"not found", false),
        },
    }
}

/// What the remote sign-in made of one request.
enum Remote {
    /// Refused, or answered here (a login, the sessions' state).
    Answered,
    /// A Remote View viewer, kept until its stream ends.
    Viewer(u64),
    Pass,
}

/// The remote sign-in's part of a request (`panel_httpd` `_remote_authorized`,
/// `/__remote_login`, `/__window_stream`), and this PC's own `/__remote/*` calls: the
/// backend's `remote_status` reads `GET /__remote/state`, and `remote_sign_out_all` /
/// `remote_set_enabled(false)` post `/__remote/sign_out_all`.
fn remote_gate(client: &mut TcpStream, auth: &Arc<remote::Auth>, head: &Head, raw: &[u8]) -> io::Result<Remote> {
    let host = header(raw, "host").unwrap_or_default().trim().to_lowercase();
    if !auth.request_is_authorized(&host, &head.path, header(raw, "cookie")) {
        refuse(client, head, raw)?;
        return Ok(Remote::Answered);
    }
    match head.path.as_str() {
        "/__remote_login" if head.method == "GET" => {
            let token = query_value(raw, "t").unwrap_or_default();
            let cookie = (!head.local && auth.consume_login_token(&token)).then(|| auth.issue_cookie(&host)).flatten();
            let Some(cookie) = cookie else {
                refuse(client, head, raw)?;
                return Ok(Remote::Answered);
            };
            let max_age = remote::COOKIE_IDLE_S;
            let name = remote::COOKIE_NAME;
            let out = format!("HTTP/1.1 302 Found\r\nLocation: /\r\nSet-Cookie: {name}={cookie}; Path=/; HttpOnly; Secure; SameSite=None; Max-Age={max_age}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            client.write_all(out.as_bytes())?;
            let _ = client.shutdown(Shutdown::Write);
            Ok(Remote::Answered)
        }
        "/__remote/state" if head.local => {
            let state = serde_json::json!({"sessions": auth.session_count(), "session_list": auth.session_summaries(), "viewers": auth.viewer_count()});
            respond(client, 200, "application/json", state.to_string().as_bytes(), false)?;
            Ok(Remote::Answered)
        }
        "/__remote/sign_out_all" if head.local && head.method == "POST" => {
            auth.sign_out_all();
            respond(client, 200, "application/json", br#"{"ok": true}"#, false)?;
            Ok(Remote::Answered)
        }
        path if path.starts_with("/__remote/") => {
            respond(client, 403, "text/plain", b"forbidden", false)?;
            Ok(Remote::Answered)
        }
        "/__window_stream" if head.websocket => Ok(Remote::Viewer(auth.add_viewer(client.try_clone()?))),
        _ => Ok(Remote::Pass),
    }
}

/// A refused request, as Python's `send_error(403)` answers it: the desktop's paths and
/// fetches get the plain 403, a framed page an empty page, a top-level page the site.
fn refuse(client: &mut TcpStream, head: &Head, raw: &[u8]) -> io::Result<()> {
    let dest = header(raw, "sec-fetch-dest").unwrap_or_default().to_lowercase();
    let accept = header(raw, "accept").unwrap_or_default().to_lowercase();
    let desktop = head.path.starts_with("/__panel") || head.path.starts_with("/__window");
    if desktop || !(dest == "document" || dest == "iframe" || accept.contains("text/html")) {
        return respond(client, 403, "text/plain", b"forbidden", false);
    }
    if dest == "iframe" {
        return respond(client, 403, "text/html; charset=utf-8", b"<!doctype html><meta charset=\"utf-8\">", false);
    }
    client.write_all(b"HTTP/1.1 302 Found\r\nLocation: https://uefnducky.org/profile\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")?;
    let _ = client.shutdown(Shutdown::Write);
    Ok(())
}

/// One header's value from a request head (the first of that name).
fn header<'a>(raw: &'a [u8], name: &str) -> Option<&'a str> {
    let text = std::str::from_utf8(raw).ok()?;
    text.split("\r\n").skip(1).find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.trim().eq_ignore_ascii_case(name).then(|| value.trim())
    })
}

/// One query value from the request line, `%xx` and `+` decoded (`parse_qs`).
fn query_value(raw: &[u8], name: &str) -> Option<String> {
    let line = std::str::from_utf8(raw).ok()?.split("\r\n").next()?;
    let query = line.split(' ').nth(1)?.split('#').next()?.split_once('?')?.1;
    query.split('&').find_map(|pair| {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        (key == name).then(|| percent_decode(&value.replace('+', " ")))?
    })
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

/// The `Content-Length` of a request or response head.
fn content_length(head: &[u8]) -> Option<usize> {
    std::str::from_utf8(head).ok()?.split("\r\n").find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.trim().eq_ignore_ascii_case("content-length").then(|| value.trim().parse().ok())?
    })
}

/// The Rust backend's whole answer to a `/__panel_rpc` re-poll leg, or None when it never
/// gave that id (`unknown request_id`) or did not answer: then Python's broker has it.
fn rust_leg(mut upstream: TcpStream, request: &[u8]) -> Option<Vec<u8>> {
    // A leg waits 20 s at most for its answer.
    upstream.set_read_timeout(Some(Duration::from_secs(60))).ok()?;
    upstream.write_all(request).ok()?;
    let (mut answer, mut chunk) = (Vec::new(), [0u8; 4096]);
    let end = loop {
        if let Some(i) = find(&answer, b"\r\n\r\n") {
            break i + 4;
        }
        let n = upstream.read(&mut chunk).ok().filter(|n| *n > 0)?;
        answer.extend_from_slice(&chunk[..n]);
    };
    let want = end + content_length(&answer[..end])?;
    while answer.len() < want {
        let n = upstream.read(&mut chunk).ok().filter(|n| *n > 0)?;
        answer.extend_from_slice(&chunk[..n]);
    }
    let _ = upstream.shutdown(Shutdown::Both);
    find(&answer[end..], b"unknown request_id").is_none().then_some(answer)
}

fn connect(addr: SocketAddr) -> Option<TcpStream> {
    TcpStream::connect_timeout(&addr, Duration::from_secs(5)).ok()
}

/// Raw two-way copy: the backend sees the exact request (and websocket frames).
fn tunnel(client: TcpStream, mut upstream: TcpStream, already: &[u8]) -> io::Result<()> {
    let _ = upstream.set_nodelay(true);
    let _ = client.set_nodelay(true);
    upstream.write_all(already)?;
    let (mut c_read, mut u_write) = (client.try_clone()?, upstream.try_clone()?);
    let up = thread::spawn(move || {
        let _ = io::copy(&mut c_read, &mut u_write);
        let _ = u_write.shutdown(Shutdown::Write);
    });
    let (mut u_read, mut c_write) = (upstream, client);
    let _ = io::copy(&mut u_read, &mut c_write);
    let _ = c_write.shutdown(Shutdown::Both);
    let _ = u_read.shutdown(Shutdown::Both);
    let _ = up.join();
    Ok(())
}

/// `%xx` decoding of a URL path; None for bad escapes or non-UTF-8.
fn percent_decode(path: &str) -> Option<String> {
    let b = path.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            let hex = std::str::from_utf8(b.get(i + 1..i + 3)?).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// File under `root` for a URL path; None when it escapes the root.
pub fn resolve_static(root: &Path, url_path: &str) -> Option<PathBuf> {
    let decoded = percent_decode(url_path)?;
    let rel = decoded.trim_start_matches('/');
    let rel = if rel.is_empty() || rel.ends_with('/') { format!("{rel}index.html") } else { rel.to_string() };
    let rel_path = Path::new(&rel);
    if rel.contains('\\') || rel_path.components().any(|c| !matches!(c, Component::Normal(_))) {
        return None;
    }
    let full = root.join(rel_path);
    if full.is_dir() {
        return Some(full.join("index.html"));
    }
    Some(full)
}

pub fn content_type(path: &Path) -> &'static str {
    match path.extension().and_then(|e| e.to_str()).map(|e| e.to_ascii_lowercase()).as_deref() {
        Some("html") | Some("htm") => "text/html; charset=utf-8",
        Some("js") | Some("mjs") => "text/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("json") | Some("map") => "application/json",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("jpg") | Some("jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("ico") => "image/x-icon",
        Some("woff2") => "font/woff2",
        Some("woff") => "font/woff",
        Some("ttf") => "font/ttf",
        Some("wasm") => "application/wasm",
        Some("txt") => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

fn serve_static(client: &mut TcpStream, root: &Path, head: &Head) -> io::Result<()> {
    if head.method != "GET" && head.method != "HEAD" {
        return respond(client, 405, "text/plain", b"method not allowed", false);
    }
    let file = match resolve_static(root, &head.path) {
        Some(f) => f,
        None => return respond(client, 403, "text/plain", b"forbidden", false),
    };
    match std::fs::read(&file) {
        Ok(body) => respond(client, 200, content_type(&file), &body, head.method == "HEAD"),
        Err(_) => respond(client, 404, "text/plain", b"not found", false),
    }
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        302 => "Found",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        431 => "Request Header Fields Too Large",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        _ => "",
    }
}

fn respond(client: &mut TcpStream, status: u16, ctype: &str, body: &[u8], head_only: bool) -> io::Result<()> {
    let mut out = format!(
        "HTTP/1.1 {status} {}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nCache-Control: no-cache\r\nConnection: close\r\n",
        reason(status),
        body.len()
    );
    if status == 503 {
        out.push_str("Retry-After: 1\r\n");
    }
    out.push_str("\r\n");
    client.write_all(out.as_bytes())?;
    if !head_only {
        client.write_all(body)?;
    }
    client.flush()?;
    let _ = client.shutdown(Shutdown::Write);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_question_broker_moves_to_rust_as_one() {
        assert!(QUESTION_BROKER.iter().all(|path| is_rust(path)), "every QUESTION_BROKER path is Rust's");
    }

    #[test]
    fn an_rpc_goes_to_rust_unless_python_keeps_its_method() {
        assert!(rpc_goes_to_rust(br#"{"method": "ask_user", "params": {}}"#));
        assert!(rpc_goes_to_rust(br#"{"method": "question_gate", "params": {"conv_id": "c"}}"#));
        assert!(!rpc_goes_to_rust(br#"{"method": " steer_take ", "args": ["c"]}"#));
        assert!(!rpc_goes_to_rust(br#"{"method": "window_show", "params": {}}"#));
        assert!(!rpc_goes_to_rust(b"not json") && !rpc_goes_to_rust(b"[1]"));
        assert_eq!(content_length(b"POST / HTTP/1.1\r\ncontent-length: 12\r\n\r\n"), Some(12));
        assert_eq!(content_length(b"GET / HTTP/1.1\r\n\r\n"), None);
    }

    #[test]
    fn the_update_calls_go_to_rust_only_with_its_updater() {
        assert!(update_routed(true, "/__panel_api/apply_update"));
        assert!(update_routed(true, "/__panel_api/get_auto_update_status"));
        assert!(!update_routed(false, "/__panel_api/apply_update"));
        assert!(!update_routed(true, "/__panel_api/get_settings"));
        assert!(turn_routed(true, "/__panel_api/send_message") && turn_routed(true, "/__panel_api/cancel_agent"));
        assert!(!turn_routed(false, "/__panel_api/send_message"));
        assert!(!turn_routed(true, "/__panel_api/list_changesets") && is_rust("/__panel_api/list_changesets"));
        assert!(update_routed(turns_on(None), "/__panel_api/apply_update"), "Rust's updater by default");
        assert!(!update_routed(turns_on(Some("python")), "/__panel_api/apply_update"), "the escape hatch");
        // The switched groups never route by the method list, whatever their switch says.
        assert!(!ported("/__panel_api/send_message") && !ported("/__panel_api/apply_update"));
    }

    #[test]
    fn a_turn_goes_to_rust_without_the_env_var() {
        assert!(turn_routed(turns_on(None), "/__panel_api/send_message"));
        assert!(turn_routed(turns_on(Some("rust")), "/__panel_api/steer_message"));
        assert!(!turn_routed(turns_on(Some(" Python")), "/__panel_api/send_message"), "the escape hatch");
    }

    #[test]
    fn a_routed_entry_is_a_prefix_or_one_whole_path() {
        let paths = ["/__rs/", "/__panel_api/get_settings"];
        assert!(routed(&paths, "/__rs/health") && routed(&paths, "/__panel_api/get_settings"));
        // One method moving must not take the methods that start with its name.
        assert!(!routed(&paths, "/__panel_api/get_settings_schema"));
        assert!(!routed(&paths, "/__panel_api/") && !routed(&paths, "/__rs"));
    }
}
