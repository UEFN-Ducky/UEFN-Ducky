//! Ducky's UI port, served by the launcher.
//!
//! Static UI files come straight from the version folder, so the page paints before the
//! Python backend is up. Backend paths (`/api/*`, `/__*`), websocket upgrades and every
//! path with no file here (plugin panels under `/plugin-ui/`, fonts, chat attachments,
//! generated images) are held until the backend's hello gives its origin, then tunnelled
//! to it byte for byte. Requests still held when the hold window (30 s from start) ends get
//! a 503 (a missing file a 404).
//!
//! Paths under [`RUST_PATHS`] go to the Rust backend (`Ducky-Backend`) while it is up;
//! without it they go to the Python backend like every other path.

pub mod port;

use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

pub const DEFAULT_HOLD: Duration = Duration::from_secs(30);

/// Paths the Rust backend answers: an entry ending in `/` is a prefix, any other the whole
/// path (`/__panel_api/get_settings`). A call moves to Rust by adding its path here, and
/// back to Python by removing it.
pub const RUST_PATHS: &[&str] = &["/__rs/", "/__panel_api/get_appearance"];

/// The question broker (`backend/src/panel_rest/ui_rpc.rs`) lives in one process: the
/// tools' requests (`/__panel_rpc`) and the windows' answers to them move to Rust together,
/// all of these in [`RUST_PATHS`] or none (a test checks it). An unanswered question is
/// kept by whichever backend asked it, so it survives a reload or restart on either.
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
    routed(RUST_PATHS, path)
}

/// True when the Rust backend answers this request. It answers a panel call from this PC
/// only: a phone or the website (any other Host) is signed in with the Python backend.
pub fn goes_to_rust(head: &Head) -> bool {
    to_rust(RUST_PATHS, head)
}

fn to_rust(paths: &[&str], head: &Head) -> bool {
    routed(paths, &head.path) && (head.local || !head.path.starts_with("/__panel"))
}

/// Where one `POST /__panel_rpc` goes once the broker moved: Rust, unless its method is
/// one of [`PYTHON_RPC`] (or the body is no JSON object, which Python refuses as before).
pub fn rpc_goes_to_rust(body: &[u8]) -> bool {
    let payload: serde_json::Value = serde_json::from_slice(body).unwrap_or_default();
    let method = payload["method"].as_str().map(str::trim).unwrap_or_default();
    payload.is_object() && !PYTHON_RPC.contains(&method)
}

/// The Host header names this PC (`panel_httpd.host_is_local`).
fn host_is_local(host: &str) -> bool {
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

/// A running UI server.
pub struct Server {
    addr: SocketAddr,
    gate: Arc<Gate>,
    rust: Arc<Gate>,
    stop: Arc<AtomicBool>,
    roots: Roots,
}

/// What one connection needs to route its request.
struct Routes {
    roots: Vec<PathBuf>,
    gate: Arc<Gate>,
    rust: Arc<Gate>,
    rust_paths: &'static [&'static str],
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
        let (g, rs, s, r) = (gate.clone(), rust.clone(), stop.clone(), roots.clone());
        thread::spawn(move || {
            for conn in listener.incoming() {
                if s.load(Ordering::SeqCst) {
                    break;
                }
                if let Ok(stream) = conn {
                    let routes = Routes { roots: r.lock().unwrap().clone(), gate: g.clone(), rust: rs.clone(), rust_paths };
                    thread::spawn(move || {
                        let _ = handle(stream, &routes);
                    });
                }
            }
        });
        Server { addr, gate, rust, stop, roots }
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
    let (roots, gate, rust) = (&routes.roots, &routes.gate, &routes.rust);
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
    let mut to_rust = to_rust(routes.rust_paths, &head);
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
    // Rust down or mid-restart: the connect fails and Python answers, as before the move.
    if let Some(upstream) = rust.now().filter(|_| to_rust).and_then(connect) {
        if head.path == "/__panel_rpc" && head.method == "GET" {
            // A re-poll leg of a request Python's broker gave (a desktop spotlight) is Python's.
            if let Some(answer) = rust_leg(upstream, &buf) {
                client.write_all(&answer)?;
                let _ = client.shutdown(Shutdown::Both);
                return Ok(());
            }
        } else {
            return tunnel(client, upstream, &buf);
        }
    }
    let backend = is_backend(&head);
    // The Python server answers more than /api and /__ (plugin panels' kit CSS/JS sat on 404:
    // every plugin drew as bare HTML), so anything without a file here is the backend's.
    let root = roots.iter().find(|r| resolve_static(r, &head.path).is_some_and(|f| f.is_file()));
    match root {
        Some(root) if !backend => serve_static(&mut client, root, &head),
        _ => match gate.wait() {
            Some(addr) => match connect(addr) {
                Some(upstream) => tunnel(client, upstream, &buf),
                None => respond(&mut client, 502, "text/plain", b"Ducky backend unreachable", false),
            },
            None if backend => respond(&mut client, 503, "text/plain", b"Ducky backend not ready", false),
            None => respond(&mut client, 404, "text/plain", b"not found", false),
        },
    }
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
        let moved = QUESTION_BROKER.iter().filter(|path| is_rust(path)).count();
        assert!(moved == 0 || moved == QUESTION_BROKER.len(), "move every QUESTION_BROKER path to RUST_PATHS, or none");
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
    fn a_routed_entry_is_a_prefix_or_one_whole_path() {
        let paths = ["/__rs/", "/__panel_api/get_settings"];
        assert!(routed(&paths, "/__rs/health") && routed(&paths, "/__panel_api/get_settings"));
        // One method moving must not take the methods that start with its name.
        assert!(!routed(&paths, "/__panel_api/get_settings_schema"));
        assert!(!routed(&paths, "/__panel_api/") && !routed(&paths, "/__rs"));
    }
}
