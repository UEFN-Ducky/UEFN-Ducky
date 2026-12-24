//! Ducky's UI port, served by the launcher.
//!
//! Static UI files come straight from the version folder (`/remote-ducky/` is the same
//! build), so the page paints before any backend is up. This port signs remote browsers in
//! ([`remote`]) and holds Remote View's stream itself ([`window_stream`]).
//!
//! Paths under [`RUST_PATHS`] (the page's media and plugin panels among them), the question
//! broker and every panel method the Rust backend serves ([`RUST_METHODS`]) are tunnelled
//! byte for byte to the Rust backend (`Ducky-Backend`) while it is up. Any other backend
//! path (`/api/*`, `/__*`, websockets, a path with no file here) is held until the Python
//! backend's hello gives its origin; requests still held when the hold window (30 s from
//! start) ends get a 503 (a missing file a 404).

pub mod port;
pub mod remote;
pub mod window_stream;

use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use hmac::{Hmac, Mac};
use sha2::Sha256;

pub const DEFAULT_HOLD: Duration = Duration::from_secs(30);
/// How long a start waits for the UI port the closing Ducky still holds ([`Server::bind_when_free`]).
pub const PORT_WAIT: Duration = Duration::from_secs(30);
/// How often a server on another port looks whether its own is free ([`Server::bind_ui`]).
const PORT_CHECK: Duration = Duration::from_secs(2);

/// Every `/__panel_api/<name>` the Rust backend serves, one name a line. The backend's test
/// `api::router::tests::every_served_method_is_routed_to_rust` keeps it equal to its method
/// table (this crate can't link that one), so a ported method routes to Rust by itself.
pub const RUST_METHODS: &str = include_str!("rust_methods.txt");

/// A panel method the Rust backend serves.
/// ponytail: a line scan of ~500 names per panel call; a set if it ever shows in a profile.
pub fn ported(path: &str) -> bool {
    path.strip_prefix("/__panel_api/").is_some_and(|name| RUST_METHODS.lines().any(|m| m.trim() == name))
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
    // The page's files that are not the UI build (`backend/src/files/serve.rs`) and its
    // boot report.
    "/duckies/custom/",
    "/generated-images/",
    "/chat-attachments/",
    "/workflow-media/",
    "/tool-captures/",
    "/project-thumb/",
    "/project-media/",
    "/model-files/",
    "/plugin-ui/",
    "/user-sounds/",
    "/__panel_boot",
];

/// A person's turns: send, Stop, steer, held messages, Continue, resend, restart from here.
/// They go to Rust together: split, a Stop or a steer sent to one backend misses the turn
/// the other runs.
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

/// The broker, the ported methods, and the groups that move together.
fn switched(path: &str) -> bool {
    routed(QUESTION_BROKER, path) || ported(path) || routed(UPDATE_PATHS, path) || routed(TURN_PATHS, path)
}

/// The app update's calls (R7.2j): the status, the background updater and the Setup
/// download. They go to Rust together: split, one backend would download while the other
/// got the window's reports.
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

/// True when the Rust backend answers this path.
pub fn is_rust(path: &str) -> bool {
    routed(RUST_PATHS, path) || switched(path)
}

/// True when the Rust backend answers this request before any remote sign-in is known: a
/// panel call from this PC only (a phone or the website passes this port's sign-in first,
/// [`remote`]).
pub fn goes_to_rust(head: &Head) -> bool {
    to_rust(RUST_PATHS, head, false)
}

/// `remote_signed_in`: this port signed that other Host in itself, so its panel calls are
/// the Rust backend's too (which still refuses it what only this PC may call).
fn to_rust(paths: &[&str], head: &Head, remote_signed_in: bool) -> bool {
    (routed(paths, &head.path) || switched(&head.path)) && (head.local || remote_signed_in || !head.path.starts_with("/__panel"))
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
/// Connections served at once (one thread each). Past it a new one is closed unanswered, so
/// a local caller can't pile up threads that each wait 30 s on a slow head.
/// ponytail: a flat cap well above the window's own sockets and streams; per-peer if it bites.
const MAX_CONNECTIONS: usize = 512;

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
/// The local secret a request from this PC must carry, once [`Server::require_secret`] set it.
type SecretSlot = Arc<Mutex<Option<String>>>;

/// A running UI server.
pub struct Server {
    addr: SocketAddr,
    parts: Parts,
}

/// What every port of a [`Server`] answers from.
#[derive(Clone)]
struct Parts {
    gate: Arc<Gate>,
    rust: Arc<Gate>,
    rust_paths: &'static [&'static str],
    roots: Roots,
    remote: RemoteSlot,
    secret: SecretSlot,
    stop: Arc<AtomicBool>,
    /// The ports listened on: [`Server::stop`] wakes each.
    ports: Arc<Mutex<Vec<SocketAddr>>>,
    /// Connections served now, on every port together ([`MAX_CONNECTIONS`]).
    open: Arc<AtomicUsize>,
}

impl Parts {
    /// Answer `listener`'s connections until [`Server::stop`].
    fn accept(&self, listener: TcpListener) {
        {
            let mut ports = self.ports.lock().unwrap();
            if self.stop.load(Ordering::SeqCst) {
                return; // stopped before this port was there to wake
            }
            ports.extend(listener.local_addr().ok());
        }
        for conn in listener.incoming() {
            if self.stop.load(Ordering::SeqCst) {
                break;
            }
            if let Ok(stream) = conn {
                if self.open.fetch_add(1, Ordering::SeqCst) >= MAX_CONNECTIONS {
                    self.open.fetch_sub(1, Ordering::SeqCst);
                    drop(stream);
                    continue;
                }
                let held = Held(self.open.clone());
                let routes = Routes {
                    roots: self.roots.lock().unwrap().clone(),
                    gate: self.gate.clone(),
                    rust: self.rust.clone(),
                    rust_paths: self.rust_paths,
                    remote: self.remote.lock().unwrap().clone(),
                    secret: self.secret.lock().unwrap().clone(),
                    slot: self.secret.clone(),
                };
                thread::spawn(move || {
                    let _held = held;
                    let _ = handle(stream, &routes);
                });
            }
        }
    }
}

/// What one connection needs to route its request.
struct Routes {
    roots: Vec<PathBuf>,
    gate: Arc<Gate>,
    rust: Arc<Gate>,
    rust_paths: &'static [&'static str],
    remote: Option<Arc<remote::Auth>>,
    secret: Option<String>,
    /// The server's own slot: [`REQUIRE_SECRET_PATH`] switches the guard on through it.
    slot: SecretSlot,
}

impl Server {
    /// Bind `127.0.0.1:port` (0 = any, for tests) and serve `root`.
    pub fn bind(port: u16, root: impl Into<PathBuf>, hold: Duration) -> io::Result<Server> {
        let listener = TcpListener::bind(("127.0.0.1", port))?;
        Ok(Server::start(listener, root.into(), hold))
    }

    /// [`Server::bind`], waiting up to `wait` while `port` is still taken: an update, restart
    /// or rollback starts the next Ducky while the last one's window is still closing on it.
    /// A launcher that gave up at once opened the backend's own address, which has no page
    /// (an empty 404 after updates, Dec 2026).
    pub fn bind_when_free(port: u16, root: impl Into<PathBuf>, hold: Duration, wait: Duration) -> io::Result<Server> {
        let (root, deadline) = (root.into(), Instant::now() + wait);
        loop {
            match TcpListener::bind(("127.0.0.1", port)) {
                Ok(listener) => return Ok(Server::start(listener, root, hold)),
                Err(e) if e.kind() == io::ErrorKind::AddrInUse && Instant::now() < deadline => thread::sleep(Duration::from_millis(100)),
                Err(e) => return Err(e),
            }
        }
    }

    /// The window's page: `port` once it is free ([`Server::bind_when_free`]), else any free
    /// port, so the window always has one. A last Ducky still ending its terminals past the
    /// wait left the next one without its port, and the window opened the backend's address,
    /// which has no page: the empty 404 again after the 1.2.547 update (Dec 11 2026).
    /// The page keeps that port (its own origin) until the next start; the port asked for
    /// answers too once it is free ([`Server::take_back`]).
    pub fn bind_ui(port: u16, root: impl Into<PathBuf>, hold: Duration, wait: Duration) -> io::Result<Server> {
        let root = root.into();
        if let Ok(server) = Server::bind_when_free(port, root.clone(), hold, wait) {
            return Ok(server);
        }
        let server = Server::bind(0, root, hold)?;
        server.take_back(port, wait);
        Ok(server)
    }

    /// Answer on `port` too, once it has been free for `wait`. The agents' tools and every
    /// other caller outside the window use that one: a frozen last Ducky kept it from them,
    /// and ending that one helped only at the next start (Dec 24 2026). Not at once: a Ducky
    /// of another account that restarts is back on it within `wait`.
    fn take_back(&self, port: u16, wait: Duration) {
        let parts = self.parts.clone();
        thread::spawn(move || {
            let mut free_since = None;
            while !parts.stop.load(Ordering::SeqCst) {
                thread::sleep(PORT_CHECK.min(wait));
                match TcpListener::bind(("127.0.0.1", port)) {
                    Ok(listener) if free_since.get_or_insert_with(Instant::now).elapsed() >= wait => return parts.accept(listener),
                    Ok(_) => {}
                    Err(_) => free_since = None,
                }
            }
        });
    }

    pub fn start(listener: TcpListener, root: PathBuf, hold: Duration) -> Server {
        Server::start_with(listener, root, hold, RUST_PATHS)
    }

    /// [`Server::start`] with its own routed paths (tests: a group not yet moved).
    pub fn start_with(listener: TcpListener, root: PathBuf, hold: Duration, rust_paths: &'static [&'static str]) -> Server {
        let addr = listener.local_addr().expect("local addr");
        let parts = Parts {
            gate: Arc::new(Gate::new(hold)),
            // Never waited on: a request only goes to Rust when it is up right now.
            rust: Arc::new(Gate::new(Duration::ZERO)),
            rust_paths,
            roots: Arc::new(Mutex::new(vec![root])),
            remote: Arc::new(Mutex::new(Some(Arc::new(remote::Auth::new(app_data_dir()))))),
            secret: Arc::default(),
            stop: Arc::default(),
            ports: Arc::default(),
            open: Arc::default(),
        };
        let answering = parts.clone();
        thread::spawn(move || answering.accept(listener));
        Server { addr, parts }
    }

    /// From now on a request naming this PC as its Host gets a 401 unless it carries
    /// `secret` ([`carries_secret`]); the UI build's own files need none. A sandbox that can
    /// reach loopback must not inherit this port's trust (S2.5). The launcher passes
    /// [`local_secret`]; a remote browser stays the sign-in's ([`remote`]).
    pub fn require_secret(&self, secret: impl Into<String>) {
        *self.parts.secret.lock().unwrap() = Some(secret.into());
    }

    /// This port signs remote browsers in and refuses the ones it did not (`/__remote_login`,
    /// the cookie check, one Remote View viewer), before any backend sees them. It starts
    /// with the sign-in kept in Ducky's data folder; this swaps it (tests: their own folder).
    pub fn own_remote_auth(&self, auth: Arc<remote::Auth>) {
        *self.parts.remote.lock().unwrap() = Some(auth);
    }

    /// Serve `root` first from now on (the build the backend runs); earlier roots stay as
    /// fallbacks for pages already loaded from them.
    pub fn prefer_root(&self, root: impl Into<PathBuf>) {
        let root = root.into();
        let mut roots = self.parts.roots.lock().unwrap();
        roots.retain(|r| r != &root);
        roots.insert(0, root);
    }

    /// Serve `root` last: what's left when the folders picked at start are gone (a version
    /// folder removed or promoted while the window stays open).
    pub fn fallback_root(&self, root: impl Into<PathBuf>) {
        let root = root.into();
        let mut roots = self.parts.roots.lock().unwrap();
        if !roots.contains(&root) {
            roots.push(root);
        }
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn gate(&self) -> &Arc<Gate> {
        &self.parts.gate
    }

    /// Where [`RUST_PATHS`] go: release it to the Rust backend's address, close it when
    /// that backend is gone.
    pub fn rust_gate(&self) -> &Arc<Gate> {
        &self.parts.rust
    }

    /// Release backend requests to the hello `origin`; false when it does not parse.
    pub fn release_origin(&self, origin: &str) -> bool {
        match origin_addr(origin) {
            Some(a) => {
                self.parts.gate.release(a);
                true
            }
            None => false,
        }
    }

    /// Stop accepting (connections in flight finish).
    pub fn stop(&self) {
        self.parts.stop.store(true, Ordering::SeqCst);
        for addr in self.parts.ports.lock().unwrap().drain(..) {
            let _ = TcpStream::connect_timeout(&addr, Duration::from_millis(200));
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop();
    }
}

/// One counted connection: [`MAX_CONNECTIONS`] counts it down when its thread ends.
struct Held(Arc<AtomicUsize>);

impl Drop for Held {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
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
    let (mut websocket, mut local, mut hosts) = (false, false, 0);
    for l in lines {
        let mut kv = l.splitn(2, ':');
        let k = kv.next().unwrap_or("").trim();
        let v = kv.next().unwrap_or("").trim();
        websocket |= k.eq_ignore_ascii_case("upgrade") && v.eq_ignore_ascii_case("websocket");
        if k.eq_ignore_ascii_case("host") {
            hosts += 1;
            local = host_is_local(v);
        }
    }
    // Two Host headers: `local` and `header()` could each read a different one (400).
    if hosts > 1 {
        return None;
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
    let mut head = match parse_head(&buf[..end]) {
        Some(h) => h,
        None => return respond(&mut client, 400, "text/plain", b"bad request", false),
    };
    let mut end = end;
    let mut signed = false;
    if let Some(link) = split_signed(&head) {
        let carried = routes.secret.as_deref().is_some_and(|s| carries_secret(&buf[..end], s));
        signed = link.valid(routes.secret.as_deref().unwrap_or_else(|| local_secret()));
        // A signed page's `../../_kit/ducky.js` keeps the page's token, which covers its own
        // folder only: refused, the panel drew with no colours or fonts. The kit is public.
        let kit = link.plain.starts_with(PLUGIN_KIT);
        // Off, or a caller that sent the header anyway: an old link still opens its file.
        if signed || carried || kit || routes.secret.is_none() {
            (buf, end) = unsigned(&buf, end, &link.sig);
            head.path = link.plain;
        }
    }
    // A request that got this far past an owned remote sign-in was authorized by it.
    let to_rust = to_rust(routes.rust_paths, &head, routes.remote.is_some());
    if let Some(secret) = &routes.secret {
        if head.local && !signed && !carries_secret(&buf[..end], secret) && !is_static(routes, &head, to_rust) && !is_public(&head) {
            return respond(&mut client, 401, "text/plain", REFUSED.as_bytes(), false);
        }
    }
    if head.path == LOCAL_SECRET_PATH {
        return give_secret(&mut client, routes, &head, &buf[..end]);
    }
    if head.path == REQUIRE_SECRET_PATH {
        return switch_on(&mut client, routes, &head, &buf[..end]);
    }
    client.set_read_timeout(None)?;
    let mut signed_in = false;
    if let Some(auth) = &routes.remote {
        if remote_gate(&mut client, auth, routes, &head, &buf, end)? {
            return Ok(());
        }
        let host = header(&buf[..end], "host").unwrap_or_default().trim().to_lowercase();
        signed_in = !head.local && auth.cookie_ok(header(&buf[..end], "cookie"), &host);
    }
    // A remote browser never holds the secret: a request its cookie signed in carries ours.
    let vouch = routes.secret.as_deref().filter(|_| signed_in);
    route(client, routes, &head, &marked(&buf, end, signed_in, head.websocket, vouch), to_rust)
}

/// The header a local caller sends the secret in ([`Server::require_secret`]).
pub const SECRET_HEADER: &str = "x-ducky-local-secret";
/// A websocket can't set headers: it offers the subprotocol `ducky-secret.<secret>`, and the
/// endpoint answering it must echo that value back (a browser drops a socket whose offered
/// protocol is not answered).
pub const SECRET_PROTOCOL: &str = "ducky-secret.";

/// A refused local request's body: it names what was missing, so a caller someone forgot
/// shows up in its first test run instead of as a blank page.
pub const REFUSED: &str = "unauthorized: this PC's callers send the x-ducky-local-secret header (websockets: the ducky-secret.<secret> protocol), read from <app data>/run/local_secret";

/// The secret [`Server::require_secret`] wants, on every OS: any browser page can POST to
/// or open a websocket on 127.0.0.1, and walled programs may reach local ports, so being
/// on this PC vouches for nobody (`backend::api::router::secret_if_required`).
pub fn secret_if_required() -> Option<String> {
    Some(local_secret().to_string())
}

/// `POST` here with the secret header turns this port's guard on for the rest of the run:
/// the backend's first "Allow local servers" asks it before the Allow is stored (S2.5g).
pub const REQUIRE_SECRET_PATH: &str = "/__require_secret";

fn switch_on(client: &mut TcpStream, routes: &Routes, head: &Head, raw: &[u8]) -> io::Result<()> {
    let secret = local_secret();
    if head.method != "POST" || !head.local || !carries_secret(raw, secret) {
        return respond(client, 401, "text/plain", REFUSED.as_bytes(), false);
    }
    // Never off again, never a different secret: only an empty slot is filled.
    routes.slot.lock().unwrap().get_or_insert_with(|| secret.to_string());
    respond(client, 200, "text/plain", b"ok", false)
}

/// `<app data>/run/local_secret`: this run's secret, for Ducky's other local callers (the
/// MCP bridge, plugin hosts, the backend). Sandbox walls deny the folder.
pub fn local_secret_path(app_data: &Path) -> PathBuf {
    app_data.join("run").join("local_secret")
}

/// This process's secret: 32 random bytes as hex, made at the first call and written to
/// [`local_secret_path`] then. Never a cookie: cookies ignore ports, so the window would
/// send it to a sandbox's page on another port.
/// ponytail: one secret per launcher run; a caller started before it re-reads the file on a 401.
pub fn local_secret() -> &'static str {
    static SECRET: OnceLock<String> = OnceLock::new();
    SECRET.get_or_init(|| {
        let mut bytes = [0u8; 32];
        getrandom::getrandom(&mut bytes).expect("the OS random source");
        let secret: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        // A test's server must never replace the running Ducky's file.
        if !cfg!(test) {
            let _ = write_secret(&app_data_dir(), &secret);
        }
        secret
    })
}

/// Write `secret` to [`local_secret_path`] (owner-only on macOS and Linux), whole or not at all.
pub fn write_secret(app_data: &Path, secret: &str) -> io::Result<()> {
    let path = local_secret_path(app_data);
    std::fs::create_dir_all(app_data.join("run"))?;
    let tmp = path.with_extension("tmp");
    let mut file = std::fs::OpenOptions::new();
    file.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut file, 0o600);
    file.open(&tmp)?.write_all(secret.as_bytes())?;
    std::fs::rename(&tmp, &path)
}

/// The secret a running Ducky wrote ([`local_secret`]), for a caller in another process.
pub fn read_secret(app_data: &Path) -> Option<String> {
    std::fs::read_to_string(local_secret_path(app_data)).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

/// The request head carries `secret`: in [`SECRET_HEADER`], or offered as a websocket
/// subprotocol ([`SECRET_PROTOCOL`]). Compared in constant time.
pub fn carries_secret(raw: &[u8], secret: &str) -> bool {
    let same = |given: &str| given.len() == secret.len() && given.bytes().zip(secret.bytes()).fold(0u8, |acc, (a, b)| acc | (a ^ b)) == 0;
    let offered = |v: &str| v.split(',').filter_map(|p| p.trim().strip_prefix(SECRET_PROTOCOL)).any(same);
    header(raw, SECRET_HEADER).is_some_and(same) || header(raw, "sec-websocket-protocol").is_some_and(offered)
}

/// `GET /__local_secret`: the secret, as `{"secret"}`, to a page on this PC whose request
/// already carries it. The desktop window adds the header to its own origin's requests, so
/// its page learns the value for what it can't send a header on (websockets) without the
/// value ever being in the page's URL or source. Sent with no CORS header: another site's
/// page (a sandbox's port) can't read the answer.
pub const LOCAL_SECRET_PATH: &str = "/__local_secret";

fn give_secret(client: &mut TcpStream, routes: &Routes, head: &Head, raw: &[u8]) -> io::Result<()> {
    let secret = routes.secret.clone().unwrap_or_else(|| local_secret().to_string());
    if head.method != "GET" || !head.local || !carries_secret(raw, &secret) {
        return respond(client, 401, "text/plain", REFUSED.as_bytes(), false);
    }
    respond(client, 200, "application/json", serde_json::json!({"secret": secret}).to_string().as_bytes(), false)
}

/// The 101 answer's `Sec-WebSocket-Protocol` line for a handshake that offered
/// [`SECRET_PROTOCOL`] (empty when none): a browser drops a socket whose offered protocol
/// is not echoed.
pub fn secret_protocol_echo(raw: &[u8]) -> String {
    let offered = header(raw, "sec-websocket-protocol").and_then(|v| v.split(',').map(str::trim).find(|p| p.starts_with(SECRET_PROTOCOL)));
    offered.map(|p| format!("Sec-WebSocket-Protocol: {p}\r\n")).unwrap_or_default()
}

/// A UI build file this port serves itself: the page must paint before it has any secret.
fn is_static(routes: &Routes, head: &Head, to_rust: bool) -> bool {
    !to_rust && !is_backend(head) && routes.roots.iter().any(|r| resolve_static(r, &head.path).is_some_and(|f| f.is_file()))
}

/// The UI kit every plugin panel shares.
const PLUGIN_KIT: &str = "/plugin-ui/_kit/";

/// Read-only files with nothing private in them: cached web fonts and the plugin panels'
/// shared kit, which a plugin page loads beside its own folder (no token of its own).
fn is_public(head: &Head) -> bool {
    let read = head.method == "GET" || head.method == "HEAD";
    read && !head.websocket && !head.path.contains("..") && (["/__fonts/", PLUGIN_KIT].iter().any(|p| head.path.starts_with(p)) || workflow_signed(&head.path))
}

/// `/workflow-media/<sig>/<token>/<name>`: signed with the workflow key the backend holds,
/// which checks it before it opens the file (`files::serve`).
fn workflow_signed(path: &str) -> bool {
    let Some(rest) = path.strip_prefix("/workflow-media/") else { return false };
    let mut parts = rest.splitn(3, '/');
    let sig = parts.next().unwrap_or_default();
    sig.len() == 32 && sig.bytes().all(|b| b.is_ascii_hexdigit()) && parts.next().is_some_and(|t| !t.is_empty()) && parts.next().is_some_and(|n| !n.is_empty())
}

/// The media routes a signed link opens without the secret header (the macOS and Linux
/// web views can't add one to `<img>`, `<video>`, fonts or an iframe), and whether its
/// signature covers the folder (the first segment: a model's textures, a plugin's assets)
/// rather than the one file. `/workflow-media/` signs with its own key, checked by the backend.
pub const SIGNED_ROUTES: [(&str, bool); 8] = [
    ("project-media", false),
    ("project-thumb", false),
    ("chat-attachments", false),
    ("generated-images", false),
    ("tool-captures", false),
    ("user-sounds", false),
    ("model-files", true),
    ("plugin-ui", true),
];

/// What a link's signature is made over: `ducky-media:<route>/<file or folder>`, the URL's
/// own (percent-encoded) text.
pub const SIGNED_PREFIX: &str = "ducky-media:";

/// The 32 hex characters a link carries as `/<route>/~<sig>/<rest>`: HMAC-SHA256 of
/// [`SIGNED_PREFIX`] + `scope`, keyed with the local secret. In the path, not the query:
/// a relative URL (a texture, a plugin's script) keeps it.
pub fn media_signature(secret: &str, scope: &str) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("HMAC takes any key");
    mac.update(SIGNED_PREFIX.as_bytes());
    mac.update(scope.as_bytes());
    mac.finalize().into_bytes().iter().take(16).map(|b| format!("{b:02x}")).collect()
}

/// A request for `/<route>/~<sig>/<rest>` under [`SIGNED_ROUTES`].
struct SignedLink {
    sig: String,
    /// The path without the token, as the backend routes it.
    plain: String,
    scope: String,
}

impl SignedLink {
    fn valid(&self, secret: &str) -> bool {
        let want = media_signature(secret, &self.scope);
        want.len() == self.sig.len() && want.bytes().zip(self.sig.bytes()).fold(0u8, |acc, (a, b)| acc | (a ^ b)) == 0
    }
}

/// A read of a signed media link: one file, or one folder for the folder routes; never a
/// websocket, a write, `..`, or a path outside [`SIGNED_ROUTES`].
fn split_signed(head: &Head) -> Option<SignedLink> {
    if !(head.method == "GET" || head.method == "HEAD") || head.websocket {
        return None;
    }
    let path = head.path.strip_prefix('/')?;
    let (route, folder) = SIGNED_ROUTES.iter().copied().find(|(r, _)| path.strip_prefix(r).is_some_and(|p| p.starts_with("/~")))?;
    let (sig, rest) = path[route.len() + 2..].split_once('/')?;
    if sig.len() != 32 || !sig.bytes().all(|b| b.is_ascii_hexdigit()) || rest.is_empty() || rest.contains("..") {
        return None;
    }
    let part = if folder { rest.split('/').next().filter(|s| !s.is_empty())? } else { rest };
    Some(SignedLink { sig: sig.to_string(), plain: format!("/{route}/{rest}"), scope: format!("{route}/{part}") })
}

/// The request with `/~<sig>` taken out of its request line, and the head's new end.
fn unsigned(buf: &[u8], end: usize, sig: &str) -> (Vec<u8>, usize) {
    let line_end = find(buf, b"\r\n").unwrap_or(end);
    let line = String::from_utf8_lossy(&buf[..line_end]).replacen(&format!("/~{sig}"), "", 1);
    let out = [line.as_bytes(), &buf[line_end..]].concat();
    let cut = buf.len() - out.len();
    (out, end - cut)
}

/// Set on a request from another Host whose remote cookie this port checked, so the Rust
/// backend answers it as a signed-in caller (`backend::api::router::REMOTE_MARK`).
pub const REMOTE_MARK: &str = "x-ducky-remote-signed-in";

/// Hop-by-hop headers a tunnelled request loses: it always asks the backend to close.
const KEEP_ALIVE_HEADERS: [&str; 3] = ["connection", "keep-alive", "proxy-connection"];

/// The request with any [`REMOTE_MARK`] the browser sent dropped, and ours added when
/// `signed_in` (with the local secret `vouch` when one is required). A tunnel pipes the whole connection, so a kept-alive one would carry the
/// browser's next request (a UI file) to the backend, which has none: every request but a
/// websocket's says `Connection: close`, and the next one comes back to this port.
fn marked(buf: &[u8], end: usize, signed_in: bool, websocket: bool, vouch: Option<&str>) -> Vec<u8> {
    let head = String::from_utf8_lossy(&buf[..end - 2]);
    let mut out: String = head
        .split_inclusive("\r\n")
        .enumerate()
        .filter(|(i, line)| {
            let name = line.split(':').next().unwrap_or_default().trim();
            *i == 0 || !(name.eq_ignore_ascii_case(REMOTE_MARK) || !websocket && KEEP_ALIVE_HEADERS.iter().any(|h| name.eq_ignore_ascii_case(h)))
        })
        .map(|(_, line)| line)
        .collect();
    if signed_in {
        out.push_str(&format!("{REMOTE_MARK}: 1\r\n"));
    }
    if let Some(secret) = vouch {
        out.push_str(&format!("{SECRET_HEADER}: {secret}\r\n"));
    }
    if !websocket {
        out.push_str("Connection: close\r\n");
    }
    out.push_str("\r\n");
    [out.as_bytes(), &buf[end..]].concat()
}

fn route(mut client: TcpStream, routes: &Routes, head: &Head, buf: &[u8], to_rust: bool) -> io::Result<()> {
    let (roots, gate, rust) = (&routes.roots, &routes.gate, &routes.rust);
    // Rust down or mid-restart: the connect fails and Python answers, as before the move.
    if let Some(upstream) = rust.now().filter(|_| to_rust).and_then(connect) {
        return tunnel(client, upstream, buf);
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

/// The remote sign-in's part of a request (`panel_httpd` `_remote_authorized`,
/// `/__remote_login`), Remote View's `/__window_stream`, and this PC's own `/__remote/*`
/// calls: the backend's `remote_status` reads `GET /__remote/state`, `remote_sign_out_all`
/// and `remote_set_enabled(false)` post `/__remote/sign_out_all`, and `rtc_signal` posts
/// `/__remote/rtc_signal`. True when it answered (or refused) the request here.
fn remote_gate(client: &mut TcpStream, auth: &Arc<remote::Auth>, routes: &Routes, head: &Head, buf: &[u8], end: usize) -> io::Result<bool> {
    let raw = &buf[..end];
    let host = header(raw, "host").unwrap_or_default().trim().to_lowercase();
    if !auth.request_is_authorized(&host, &head.path, header(raw, "cookie")) {
        refuse(client, head, raw)?;
        return Ok(true);
    }
    match head.path.as_str() {
        "/__remote_login" if head.method == "GET" => {
            let token = query_value(raw, "t").unwrap_or_default();
            let cookie = (!head.local && auth.consume_login_token(&token)).then(|| auth.issue_cookie(&host)).flatten();
            let Some(cookie) = cookie else {
                refuse(client, head, raw)?;
                return Ok(true);
            };
            let max_age = remote::COOKIE_IDLE_S;
            let name = remote::COOKIE_NAME;
            let out = format!("HTTP/1.1 302 Found\r\nLocation: /\r\nSet-Cookie: {name}={cookie}; Path=/; HttpOnly; Secure; SameSite=None; Max-Age={max_age}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            client.write_all(out.as_bytes())?;
            let _ = client.shutdown(Shutdown::Write);
            Ok(true)
        }
        "/__remote/state" if head.local => {
            let state = serde_json::json!({"sessions": auth.session_count(), "session_list": auth.session_summaries(), "viewers": auth.viewer_count()});
            respond(client, 200, "application/json", state.to_string().as_bytes(), false)?;
            Ok(true)
        }
        "/__remote/sign_out_all" if head.local && head.method == "POST" => {
            auth.sign_out_all();
            respond(client, 200, "application/json", br#"{"ok": true}"#, false)?;
            Ok(true)
        }
        // `{"session_id", "payload"}`: the window's signaling to its viewer.
        "/__remote/rtc_signal" if head.local && head.method == "POST" => {
            let body = read_body(client, raw, &buf[end..])?;
            let ask: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
            let sent = window_stream::signal(ask["session_id"].as_str().unwrap_or_default(), &ask["payload"]);
            respond(client, 200, "application/json", serde_json::json!({"ok": sent}).to_string().as_bytes(), false)?;
            Ok(true)
        }
        path if path.starts_with("/__remote/") => {
            respond(client, 403, "text/plain", b"forbidden", false)?;
            Ok(true)
        }
        "/__window_stream" if head.websocket => {
            window_stream::serve(client, raw, auth, &routes.rust)?;
            Ok(true)
        }
        "/__window_stream" => {
            respond(client, 400, "text/plain", b"bad request", false)?;
            Ok(true)
        }
        _ => Ok(false),
    }
}

/// A small request body (`Content-Length`, at most 4 MiB): `already` read with the head,
/// the rest from the socket.
fn read_body(client: &mut TcpStream, raw: &[u8], already: &[u8]) -> io::Result<Vec<u8>> {
    let want = header(raw, "content-length").and_then(|n| n.trim().parse::<usize>().ok()).unwrap_or(0).min(4 << 20);
    let mut body = already[..already.len().min(want)].to_vec();
    if body.len() < want {
        client.set_read_timeout(Some(Duration::from_secs(10)))?;
        let mut rest = vec![0u8; want - body.len()];
        client.read_exact(&mut rest)?;
        body.extend_from_slice(&rest);
    }
    Ok(body)
}

/// Ducky's data folder (`%LOCALAPPDATA%/UEFN-Ducky` and its macOS/Linux places), as the
/// Rust backend finds it (`backend::app_data_dir`): the remote sign-in's secret lives there.
pub fn app_data_dir() -> PathBuf {
    let dir = |name: &str| std::env::var_os(name).map(PathBuf::from).filter(|p| p.is_absolute());
    let home = || dir("HOME").or_else(|| dir("USERPROFILE")).unwrap_or_default();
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
    // A window showing another UEFN Ducky loads this same build under its own path (so its
    // Service Worker scope never covers this Ducky's windows: `bundle_rel`).
    let rel = if rel == "remote-ducky" { "" } else { rel.strip_prefix("remote-ducky/").unwrap_or(rel) };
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
        401 => "Unauthorized",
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
    fn a_request_with_two_host_headers_is_refused() {
        let one = parse_head(b"GET / HTTP/1.1\r\nHost: 127.0.0.1:9\r\n\r\n").unwrap();
        assert!(one.local);
        assert!(parse_head(b"GET / HTTP/1.1\r\nHost: evil.example\r\nHost: 127.0.0.1\r\n\r\n").is_none());
        assert!(parse_head(b"GET / HTTP/1.1\r\nHost: 127.0.0.1\r\nhost: evil.example\r\n\r\n").is_none());
    }

    #[test]
    fn the_question_broker_moves_to_rust_as_one() {
        assert!(QUESTION_BROKER.iter().all(|path| is_rust(path)), "every QUESTION_BROKER path is Rust's");
    }

    #[test]
    fn the_turn_and_update_calls_always_go_to_rust() {
        assert!(TURN_PATHS.iter().chain(UPDATE_PATHS).all(|p| is_rust(p)));
        assert!(is_rust("/__panel_api/list_changesets"));
        assert!(!is_rust("/__panel_api/get_settings_schema_nope"));
    }

    #[test]
    fn a_routed_entry_is_a_prefix_or_one_whole_path() {
        let paths = ["/__rs/", "/__panel_api/get_settings"];
        assert!(routed(&paths, "/__rs/health") && routed(&paths, "/__panel_api/get_settings"));
        // One method moving must not take the methods that start with its name.
        assert!(!routed(&paths, "/__panel_api/get_settings_schema"));
        assert!(!routed(&paths, "/__panel_api/") && !routed(&paths, "/__rs"));
    }

    /// A server on a free port serving `index.html`, holding no backend, wanting `secret`.
    fn guarded(name: &str) -> Server {
        let root = std::env::temp_dir().join(format!("ducky-secret-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("index.html"), "<!doctype html>").unwrap();
        let server = Server::bind(0, root, Duration::ZERO).unwrap();
        server.require_secret("s3cret");
        server
    }

    /// The status line's code for `extra` headers sent to `path` as Host 127.0.0.1.
    fn status(server: &Server, path: &str, extra: &str) -> u16 {
        let mut c = TcpStream::connect(server.addr()).unwrap();
        write!(c, "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n{extra}\r\n", server.addr().port()).unwrap();
        let mut out = String::new();
        let _ = c.read_to_string(&mut out);
        out.split(' ').nth(1).and_then(|code| code.parse().ok()).unwrap_or(0)
    }

    #[test]
    fn a_local_request_without_the_secret_is_refused() {
        let server = guarded("refused");
        assert_eq!(status(&server, "/__panel_api/sandbox_apps", ""), 401);
        assert_eq!(status(&server, "/chat-attachments/a.png", ""), 401);
        assert_eq!(status(&server, "/__panel_api/sandbox_apps", "X-Ducky-Local-Secret: s3cres\r\n"), 401);
    }

    #[test]
    fn with_the_secret_it_passes() {
        let server = guarded("passes");
        // Past the guard: no backend is up, so the hold answers.
        assert_eq!(status(&server, "/__panel_api/sandbox_apps", "X-Ducky-Local-Secret: s3cret\r\n"), 503);
    }

    #[test]
    fn static_files_need_none() {
        let server = guarded("static");
        assert_eq!(status(&server, "/", ""), 200);
        assert_eq!(status(&server, "/index.html", ""), 200);
    }

    /// `/<route>/~<sig>/<rest>`, signed for `scope` with the test server's secret.
    fn signed(route: &str, scope: &str, rest: &str) -> String {
        format!("/{route}/~{}/{rest}", media_signature("s3cret", &format!("{route}/{scope}")))
    }

    #[test]
    fn the_signature_matches_the_backends() {
        // Same vector as backend `sources::known` `the_signature_matches_the_servers`.
        assert_eq!(media_signature("s3cret", "project-media/art%2Fpic%20one.png"), "27db0706f8d542a4cc232c61565e7ec1");
    }

    #[test]
    fn a_signed_media_link_passes_without_the_header() {
        let server = guarded("signed");
        // Past the guard: no backend and no file here, so a 404.
        for (route, rest) in [("project-media", "art%2Fpic%20one.png"), ("project-thumb", "a%20b_1"), ("chat-attachments", "abc/x.png")] {
            assert_eq!(status(&server, &signed(route, rest, rest), ""), 404, "{route}");
        }
        assert_eq!(status(&server, &signed("model-files", "art", "art/tex/a.png"), ""), 404);
        let head = |m: &str, p: &str| parse_head(format!("{m} {p} HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n").as_bytes()).unwrap();
        let link = split_signed(&head("GET", &signed("project-media", "a.png", "a.png"))).unwrap();
        assert_eq!(link.plain, "/project-media/a.png");
        assert!(split_signed(&head("POST", &signed("project-media", "a.png", "a.png"))).is_none());
        let raw = format!("GET {}?v=2 HTTP/1.1\r\nHost: x\r\n\r\nbody", signed("project-media", "a.png", "a.png"));
        let (out, end) = unsigned(raw.as_bytes(), raw.len() - 4, &link.sig);
        assert_eq!(String::from_utf8(out.clone()).unwrap(), "GET /project-media/a.png?v=2 HTTP/1.1\r\nHost: x\r\n\r\nbody");
        assert_eq!(&out[end..], b"body");
    }

    #[test]
    fn an_unsigned_or_altered_link_gets_401() {
        let server = guarded("altered");
        assert_eq!(status(&server, "/project-media/a.png", ""), 401);
        let good = signed("project-media", "a.png", "a.png");
        assert_eq!(status(&server, &good, ""), 404, "the same link, untouched");
        let sig = &good["/project-media/~".len().."/project-media/~".len() + 32];
        let bad_sig: String = sig.chars().map(|c| if c == '0' { '1' } else { '0' }).collect();
        assert_eq!(status(&server, &good.replace(sig, &bad_sig), ""), 401);
        assert_eq!(status(&server, &format!("/project-media/~{}/a.png", media_signature("other", "project-media/a.png")), ""), 401);
        // A signature never opens the panel API.
        assert_eq!(status(&server, &format!("/__panel_api/~{sig}/sandbox_apps"), ""), 401);
    }

    #[test]
    fn a_signature_for_one_file_does_not_open_another() {
        let server = guarded("another");
        let for_a = media_signature("s3cret", "project-media/a.png");
        assert_eq!(status(&server, &format!("/project-media/~{for_a}/b.png"), ""), 401);
        assert_eq!(status(&server, &format!("/project-thumb/~{for_a}/a.png"), ""), 401);
        assert_eq!(status(&server, &format!("/project-media/~{for_a}/a.png/../b.png"), ""), 401);
        // A folder's signature opens that folder only.
        assert_eq!(status(&server, &signed("model-files", "art", "other/a.png"), ""), 401);
    }

    #[test]
    fn fonts_need_no_secret() {
        let server = guarded("fonts");
        assert_ne!(status(&server, "/__fonts/inter/font.css", ""), 401);
        assert_ne!(status(&server, "/plugin-ui/_kit/kit.css", ""), 401);
        assert_eq!(status(&server, "/__fonts/../__panel_api/x", ""), 401);
        assert_ne!(status(&server, &format!("/workflow-media/{}/dG9r/a.png", "ab".repeat(16)), ""), 401);
        assert_eq!(status(&server, "/workflow-media/nothex/dG9r/a.png", ""), 401);
    }

    #[test]
    fn a_plugin_token_covers_only_its_plugin() {
        let server = guarded("plugin");
        let token = media_signature("s3cret", "plugin-ui/rojo");
        assert_eq!(status(&server, &format!("/plugin-ui/~{token}/rojo/index.html"), ""), 404);
        assert_eq!(status(&server, &format!("/plugin-ui/~{token}/rojo/js/app.js"), ""), 404);
        assert_eq!(status(&server, &format!("/plugin-ui/~{token}/blender/index.html"), ""), 401);
        // The shared kit, as the signed page's `../../_kit/ducky.js` asks for it.
        assert_eq!(status(&server, &format!("/plugin-ui/~{token}/_kit/ducky.js"), ""), 404);
        assert_eq!(status(&server, &format!("/plugin-ui/~{token}/_kit/../rojo/index.html"), ""), 401);
        assert_eq!(status(&server, "/plugin-ui/rojo/index.html", ""), 401);
    }

    #[test]
    fn with_the_guard_off_a_signed_link_still_reaches_its_route() {
        let root = std::env::temp_dir().join(format!("ducky-secret-off-{}", std::process::id()));
        std::fs::create_dir_all(root.join("project-media")).unwrap();
        std::fs::write(root.join("project-media").join("a.png"), "png").unwrap();
        let server = Server::bind(0, root, Duration::ZERO).unwrap();
        assert_eq!(status(&server, &format!("/project-media/~{}/a.png", "0".repeat(32)), ""), 200);
    }

    #[test]
    fn every_os_requires_the_secret() {
        assert_eq!(secret_if_required().as_deref(), Some(local_secret()));
    }

    /// The status code for `method path` with `extra` headers, Host 127.0.0.1.
    fn status_of(server: &Server, method: &str, path: &str, extra: &str) -> u16 {
        let mut c = TcpStream::connect(server.addr()).unwrap();
        write!(c, "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nContent-Length: 0\r\n{extra}\r\n", server.addr().port()).unwrap();
        let mut out = String::new();
        let _ = c.read_to_string(&mut out);
        out.split(' ').nth(1).and_then(|code| code.parse().ok()).unwrap_or(0)
    }

    #[test]
    fn the_first_allow_switches_both_servers_on() {
        // The UI port's half; the backend's is `router` `the_first_allow_switches_both_servers_on`.
        let root = std::env::temp_dir().join(format!("ducky-switch-on-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let server = Server::bind(0, root, Duration::ZERO).unwrap();
        let header = format!("{SECRET_HEADER}: {}\r\n", local_secret());
        assert_eq!(status_of(&server, "GET", "/__panel_api/x", ""), 503, "off: no guard yet");
        assert_eq!(status_of(&server, "POST", REQUIRE_SECRET_PATH, ""), 401);
        assert_eq!(status_of(&server, "POST", REQUIRE_SECRET_PATH, "X-Ducky-Local-Secret: wrong\r\n"), 401);
        assert_eq!(status_of(&server, "GET", REQUIRE_SECRET_PATH, &header), 401);
        assert_eq!(status_of(&server, "POST", REQUIRE_SECRET_PATH, &header), 200);
        assert_eq!(status_of(&server, "GET", "/__panel_api/x", ""), 401);
        assert_eq!(status_of(&server, "GET", "/__panel_api/x", &header), 503);
        // Asking again changes nothing: still on, same secret.
        assert_eq!(status_of(&server, "POST", REQUIRE_SECRET_PATH, &header), 200);
        assert_eq!(status_of(&server, "GET", "/__panel_api/x", ""), 401);
    }

    #[test]
    fn a_websocket_carries_it_as_a_protocol() {
        let server = guarded("websocket");
        let ws = "Upgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n";
        assert_eq!(status(&server, "/__terminal_ws", ws), 401);
        assert_eq!(status(&server, "/__terminal_ws", &format!("{ws}Sec-WebSocket-Protocol: chat, ducky-secret.s3cret\r\n")), 503);
    }

    #[test]
    fn a_signed_in_remote_request_reaches_the_backend_with_the_secret() {
        let raw = b"GET /__panel_api/x HTTP/1.1\r\nHost: pc.example\r\n\r\n";
        let out = String::from_utf8(marked(raw, raw.len(), true, false, Some("s3cret"))).unwrap();
        assert!(carries_secret(out.as_bytes(), "s3cret"));
        assert!(!carries_secret(&marked(raw, raw.len(), false, false, None), "s3cret"));
    }

    /// The whole answer to `GET path` with `extra` headers, as Host 127.0.0.1.
    fn answer(server: &Server, path: &str, extra: &str) -> String {
        let mut c = TcpStream::connect(server.addr()).unwrap();
        write!(c, "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n{extra}\r\n", server.addr().port()).unwrap();
        let mut out = String::new();
        let _ = c.read_to_string(&mut out);
        out
    }

    #[test]
    fn the_page_reads_the_secret_only_with_it_and_no_other_site_may_read_it() {
        let server = guarded("give");
        assert!(answer(&server, LOCAL_SECRET_PATH, "").starts_with("HTTP/1.1 401"));
        let given = answer(&server, LOCAL_SECRET_PATH, "X-Ducky-Local-Secret: s3cret\r\n");
        assert!(given.starts_with("HTTP/1.1 200") && given.ends_with(r#"{"secret":"s3cret"}"#), "{given}");
        assert!(!given.to_lowercase().contains("access-control-allow-origin"));
    }

    #[test]
    fn a_websocket_offering_the_secret_gets_it_echoed() {
        let raw = b"GET /ws HTTP/1.1\r\nSec-WebSocket-Protocol: chat, ducky-secret.ab12\r\n\r\n";
        assert_eq!(secret_protocol_echo(raw), "Sec-WebSocket-Protocol: ducky-secret.ab12\r\n");
        assert_eq!(secret_protocol_echo(b"GET /ws HTTP/1.1\r\nSec-WebSocket-Protocol: chat\r\n\r\n"), "");
    }

    #[test]
    fn a_refusal_names_the_header() {
        let server = guarded("names");
        let refused = answer(&server, "/__panel_api/sandbox_apps", "");
        assert!(refused.starts_with("HTTP/1.1 401") && refused.contains(SECRET_HEADER) && refused.contains(SECRET_PROTOCOL), "{refused}");
    }

    #[test]
    fn the_secret_file_holds_what_was_written() {
        let dir = std::env::temp_dir().join(format!("ducky-secret-file-{}", std::process::id()));
        write_secret(&dir, "abc123").unwrap();
        assert_eq!(read_secret(&dir).as_deref(), Some("abc123"));
    }
}
