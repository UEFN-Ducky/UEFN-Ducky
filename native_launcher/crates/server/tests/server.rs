use server::port::{choose_listener_port, parse_saved_port, saved_port, PortChoice};
use server::{goes_to_rust, is_backend, is_rust, origin_addr, parse_head, resolve_static, Server, QUESTION_BROKER};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

fn get(addr: std::net::SocketAddr, raw: &str) -> String {
    let mut s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    s.write_all(raw.as_bytes()).unwrap();
    let mut out = String::new();
    let _ = s.read_to_string(&mut out);
    out
}

// ---- port ----

#[test]
fn port_from_fixture_file() {
    assert_eq!(saved_port(&fixtures()), 4500);
    let c = choose_listener_port(None, saved_port(&fixtures()), |_| false);
    assert_eq!(c, PortChoice { listener: 4500, moved: false });
    assert_eq!(c.ui_port(), 4499);
}

#[test]
fn port_defaults_and_bad_files() {
    assert_eq!(saved_port(Path::new("does/not/exist")), 0);
    assert_eq!(parse_saved_port("{\"port\": 80}"), 0);
    assert_eq!(parse_saved_port("not json"), 0);
    assert_eq!(parse_saved_port("{\"port\": \"4600\"}"), 4600);
    let c = choose_listener_port(None, 0, |_| false);
    assert_eq!((c.listener, c.ui_port(), c.moved), (4200, 4199, false));
}

#[test]
fn env_port_wins_when_free() {
    let c = choose_listener_port(Some("5123"), 4500, |_| false);
    assert_eq!(c, PortChoice { listener: 5123, moved: false });
}

#[test]
fn env_port_reserved_falls_through() {
    // 10013 on the pinned 4200: next free pair is 4210/4209.
    let c = choose_listener_port(Some("4200"), 4500, |p| p == 4200);
    assert_eq!((c.listener, c.ui_port(), c.moved), (4210, 4209, true));
    // In use (10048) is not reserved: the pin stays.
    let c = choose_listener_port(Some("4200"), 0, |_| false);
    assert_eq!(c, PortChoice { listener: 4200, moved: false });
}

#[test]
fn reserved_pair_moves_to_first_free_candidate() {
    // 4199 reserved, 4300 pair reserved too: lands on 4400.
    let c = choose_listener_port(None, 0, |p| p == 4199 || p == 4300);
    assert_eq!(c, PortChoice { listener: 4400, moved: true });
}

// ---- routing ----

#[test]
fn routing_rules() {
    let h = parse_head(b"GET /api/chat?x=1 HTTP/1.1\r\nHost: a\r\n\r\n").unwrap();
    assert_eq!(h.path, "/api/chat");
    assert!(is_backend(&h));
    let ws = parse_head(b"GET /live HTTP/1.1\r\nUpgrade: WebSocket\r\nConnection: Upgrade\r\n\r\n").unwrap();
    assert!(ws.websocket && is_backend(&ws));
    let ev = parse_head(b"POST /__panel_event HTTP/1.1\r\n\r\n").unwrap();
    assert!(is_backend(&ev));
    let st = parse_head(b"GET /app.js HTTP/1.1\r\n\r\n").unwrap();
    assert!(!is_backend(&st));
    assert!(resolve_static(Path::new("r"), "/../secret").is_none());
    assert!(resolve_static(Path::new("r"), "/%2e%2e/secret").is_none());
    assert_eq!(resolve_static(Path::new("r"), "/"), Some(Path::new("r").join("index.html")));
    assert_eq!(origin_addr("http://127.0.0.1:4321").unwrap().port(), 4321);
    assert!(is_rust("/__rs/health"));
    assert!(!is_rust("/api/settings") && !is_rust("/__panel_event") && !is_rust("/__rs"));
    // A panel call goes to Rust from this PC only, and only a method that moved.
    let call = |method: &str, host: &str| parse_head(format!("POST /__panel_api/{method} HTTP/1.1\r\nhost: {host}\r\n\r\n").as_bytes()).unwrap();
    for host in ["127.0.0.1:4199", "LocalHost", "[::1]:4199"] {
        assert!(goes_to_rust(&call("get_appearance", host)), "{host}");
        assert!(!goes_to_rust(&call("get_appearance_x", host)) && !goes_to_rust(&call("send_message", host)), "{host}");
    }
    for host in ["pc.uefnducky.org", "192.168.1.20:4199", "127.0.0.1.evil.org", ""] {
        assert!(!goes_to_rust(&call("get_appearance", host)), "{host}");
    }
    assert!(!goes_to_rust(&h) && goes_to_rust(&parse_head(b"GET /__rs/health HTTP/1.1\r\n\r\n").unwrap()));
}

// ---- the Rust backend's paths ----

fn first_line(seen: thread::JoinHandle<Vec<u8>>) -> String {
    String::from_utf8(seen.join().unwrap()).unwrap().lines().next().unwrap_or_default().to_string()
}

#[test]
fn rust_paths_go_to_the_rust_backend_and_the_rest_to_python() {
    let srv = Server::bind(0, fixtures().join("ui"), Duration::from_secs(30)).unwrap();
    let (python, py_seen) = fake_backend();
    let (rust, rs_seen) = fake_backend();
    srv.release_origin(&format!("http://{python}"));
    srv.rust_gate().release(rust);
    assert!(get(srv.addr(), "GET /__rs/health HTTP/1.1\r\n\r\n").ends_with("from-backend"));
    assert!(get(srv.addr(), "GET /api/settings HTTP/1.1\r\n\r\n").ends_with("from-backend"));
    assert_eq!(first_line(rs_seen), "GET /__rs/health HTTP/1.1");
    assert_eq!(first_line(py_seen), "GET /api/settings HTTP/1.1");
}

#[test]
fn without_a_rust_backend_its_paths_are_pythons() {
    // Never started (a build without Ducky-Backend), given up on, or dead mid-restart:
    // each time Python answers, as it did before the path moved.
    let dead = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
    for name in ["never started", "closed", "dead address"] {
        let srv = Server::bind(0, fixtures().join("ui"), Duration::from_secs(30)).unwrap();
        let (python, py_seen) = fake_backend();
        srv.release_origin(&format!("http://{python}"));
        match name {
            "closed" => srv.rust_gate().close(),
            "dead address" => srv.rust_gate().release(dead),
            _ => {}
        }
        let resp = get(srv.addr(), "GET /__rs/health HTTP/1.1\r\n\r\n");
        assert!(resp.starts_with("HTTP/1.1 200") && resp.ends_with("from-backend"), "{name}: {resp}");
        assert_eq!(first_line(py_seen), "GET /__rs/health HTTP/1.1", "{name}");
    }
}

#[test]
fn rust_paths_are_not_held_for_the_python_hello() {
    // Python still starting (its gate holds), Rust already up: Rust answers at once.
    let srv = Server::bind(0, fixtures().join("ui"), Duration::from_secs(30)).unwrap();
    let (rust, _seen) = fake_backend();
    srv.rust_gate().release(rust);
    let started = Instant::now();
    assert!(get(srv.addr(), "GET /__rs/health HTTP/1.1\r\n\r\n").ends_with("from-backend"));
    assert!(started.elapsed() < Duration::from_secs(5));
}

// ---- live server ----

#[test]
fn serves_static_ui_before_hello() {
    let srv = Server::bind(0, fixtures().join("ui"), Duration::from_secs(30)).unwrap();
    let resp = get(srv.addr(), "GET / HTTP/1.1\r\nHost: x\r\n\r\n");
    assert!(resp.starts_with("HTTP/1.1 200"), "{resp}");
    assert!(resp.contains("text/html") && resp.contains("fixture"));
    srv.gate().close(); // no backend: a path with no file here is a plain 404
    let miss = get(srv.addr(), "GET /nope.js HTTP/1.1\r\n\r\n");
    assert!(miss.starts_with("HTTP/1.1 404"), "{miss}");
}

#[test]
fn paths_without_a_file_here_go_to_the_backend() {
    // Plugin panels load the kit from /plugin-ui/: served from the launcher's folder it was
    // a 404 and every plugin drew as bare HTML.
    let srv = Server::bind(0, fixtures().join("ui"), Duration::from_secs(30)).unwrap();
    let (backend, seen) = fake_backend();
    srv.release_origin(&format!("http://{backend}"));
    let resp = get(srv.addr(), "GET /plugin-ui/forge/kit/ducky.css HTTP/1.1\r\nHost: x\r\n\r\n");
    assert!(resp.starts_with("HTTP/1.1 200") && resp.ends_with("from-backend"), "{resp}");
    let req = String::from_utf8(seen.join().unwrap()).unwrap();
    assert!(req.starts_with("GET /plugin-ui/forge/kit/ducky.css HTTP/1.1"), "{req}");
    // Files the launcher has are still its own.
    assert!(get(srv.addr(), "GET /index.html HTTP/1.1\r\n\r\n").contains("fixture"));
}

#[test]
fn preferred_root_serves_index_and_old_root_keeps_its_chunks() {
    // The launcher started on the install root's (older) UI; hello names the version the
    // backend runs: its build comes first, and a page already loaded keeps its chunks.
    let base = std::env::temp_dir().join(format!("ducky-roots-{}", std::process::id()));
    let (old, new) = (base.join("old"), base.join("new"));
    for (d, idx, chunk) in [(&old, "old-index", "View-Old.js"), (&new, "new-index", "View-New.js")] {
        std::fs::create_dir_all(d.join("assets")).unwrap();
        std::fs::write(d.join("index.html"), idx).unwrap();
        std::fs::write(d.join("assets").join(chunk), "export{}").unwrap();
    }
    let srv = Server::bind(0, &old, Duration::from_secs(30)).unwrap();
    srv.gate().close();
    assert!(get(srv.addr(), "GET / HTTP/1.1\r\n\r\n").ends_with("old-index"));
    srv.prefer_root(&new);
    let idx = get(srv.addr(), "GET / HTTP/1.1\r\n\r\n");
    assert!(idx.ends_with("new-index") && idx.contains("Cache-Control: no-cache"), "{idx}");
    for chunk in ["View-New.js", "View-Old.js"] {
        let r = get(srv.addr(), &format!("GET /assets/{chunk} HTTP/1.1\r\n\r\n"));
        assert!(r.starts_with("HTTP/1.1 200") && r.contains("Content-Type: text/javascript"), "{chunk}: {r}");
    }
    assert!(get(srv.addr(), "GET /assets/View-Gone.js HTTP/1.1\r\n\r\n").starts_with("HTTP/1.1 404"));
    let _ = std::fs::remove_dir_all(&base);
}

/// A fake backend that answers one request with its own path, echoing the request bytes.
fn fake_backend() -> (std::net::SocketAddr, thread::JoinHandle<Vec<u8>>) {
    fake_answering("from-backend")
}

/// A fake backend that answers one request with `body` and hands back what it was sent.
fn fake_answering(body: &'static str) -> (std::net::SocketAddr, thread::JoinHandle<Vec<u8>>) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    let h = thread::spawn(move || {
        let (mut s, _) = l.accept().unwrap();
        let mut buf = vec![0u8; 4096];
        let n = s.read(&mut buf).unwrap();
        buf.truncate(n);
        let _ = s.write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}", body.len()).as_bytes());
        buf
    });
    (addr, h)
}

// ---- the question broker on Rust ----

fn rpc(addr: std::net::SocketAddr, host: &str, body: &str) -> String {
    get(addr, &format!("POST /__panel_rpc HTTP/1.1\r\nHost: {host}\r\nContent-Length: {}\r\n\r\n{body}", body.len()))
}

/// A launcher whose broker moved, with a fake Python and a fake Rust backend.
fn broker_moved(rust_says: &'static str) -> (Server, thread::JoinHandle<Vec<u8>>, thread::JoinHandle<Vec<u8>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let srv = Server::start_with(listener, fixtures().join("ui"), Duration::from_secs(30), QUESTION_BROKER);
    let (python, py_seen) = fake_answering("from-python");
    let (rust, rs_seen) = fake_answering(rust_says);
    srv.release_origin(&format!("http://{python}"));
    srv.rust_gate().release(rust);
    (srv, py_seen, rs_seen)
}

#[test]
fn a_question_goes_to_the_rust_broker_and_its_answer_comes_back() {
    // The fake Rust backend plays the broker after a window answered through ui_rpc_respond.
    let (srv, _py, rs_seen) = broker_moved(r#"{"result": {"ok": true, "answers": {"go": {"selected": ["yes"]}}}}"#);
    let ask = r#"{"method": "ask_user", "params": {"conv_id": "c1", "questions": [{"id": "go"}]}}"#;
    let resp = rpc(srv.addr(), "127.0.0.1:4199", ask);
    assert!(resp.ends_with(r#""selected": ["yes"]}}}}"#), "{resp}");
    let seen = String::from_utf8(rs_seen.join().unwrap()).unwrap();
    assert!(seen.starts_with("POST /__panel_rpc HTTP/1.1") && seen.ends_with(ask), "the whole body reached Rust: {seen}");
    // The window's answer itself is a broker path.
    let answer = parse_head(b"POST /__panel_api/ui_rpc_respond HTTP/1.1\r\nHost: localhost\r\n\r\n").unwrap();
    assert!(QUESTION_BROKER.contains(&answer.path.as_str()));
}

#[test]
fn pythons_rpc_methods_and_other_pcs_stay_on_python() {
    for (host, body) in [
        ("127.0.0.1:4199", r#"{"method": "steer_take", "args": ["c1"]}"#),
        ("127.0.0.1:4199", r#"{"method": "window_show", "params": {}}"#),
        ("127.0.0.1:4199", "not json"),
        ("pc.uefnducky.org", r#"{"method": "ask_user", "params": {}}"#),
    ] {
        let (srv, py_seen, _rs) = broker_moved("from-rust");
        assert!(rpc(srv.addr(), host, body).ends_with("from-python"), "{host} {body}");
        assert!(String::from_utf8(py_seen.join().unwrap()).unwrap().ends_with(body), "{body}");
    }
}

#[test]
fn a_re_poll_leg_goes_to_the_broker_that_gave_its_id() {
    let (srv, _py, rs_seen) = broker_moved(r#"{"pending": true, "request_id": "r1"}"#);
    let resp = get(srv.addr(), "GET /__panel_rpc?id=r1 HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n");
    assert!(resp.starts_with("HTTP/1.1 200") && resp.ends_with(r#""request_id": "r1"}"#), "{resp}");
    assert!(String::from_utf8(rs_seen.join().unwrap()).unwrap().starts_with("GET /__panel_rpc?id=r1"));
    // Rust never gave this id (a desktop spotlight's): Python answers the leg.
    let (srv, py_seen, _rs) = broker_moved(r#"{"result": {"error": "unknown request_id"}}"#);
    assert!(get(srv.addr(), "GET /__panel_rpc?id=py1 HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n").ends_with("from-python"));
    assert!(String::from_utf8(py_seen.join().unwrap()).unwrap().starts_with("GET /__panel_rpc?id=py1"));
}

#[test]
fn until_the_broker_moves_every_rpc_is_pythons() {
    assert!(!is_rust("/__panel_rpc") || QUESTION_BROKER.iter().all(|p| is_rust(p)));
    let srv = Server::bind(0, fixtures().join("ui"), Duration::from_secs(30)).unwrap();
    let (python, py_seen) = fake_answering("from-python");
    let (rust, _rs) = fake_answering("from-rust");
    srv.release_origin(&format!("http://{python}"));
    srv.rust_gate().release(rust);
    if !is_rust("/__panel_rpc") {
        assert!(rpc(srv.addr(), "127.0.0.1", r#"{"method": "ask_user", "params": {}}"#).ends_with("from-python"));
        py_seen.join().unwrap();
    }
}

#[test]
fn api_is_held_then_released_on_hello() {
    let srv = Server::bind(0, fixtures().join("ui"), Duration::from_secs(30)).unwrap();
    let (backend, seen) = fake_backend();
    let addr = srv.addr();
    let started = Instant::now();
    let client = thread::spawn(move || get(addr, "GET /api/hello?q=1 HTTP/1.1\r\nHost: x\r\n\r\n"));
    thread::sleep(Duration::from_millis(300));
    assert!(!client.is_finished(), "request must be held until hello");
    assert!(srv.release_origin(&format!("http://{backend}")));
    let resp = client.join().unwrap();
    assert!(started.elapsed() >= Duration::from_millis(300));
    assert!(resp.starts_with("HTTP/1.1 200") && resp.ends_with("from-backend"), "{resp}");
    let req = String::from_utf8(seen.join().unwrap()).unwrap();
    assert!(req.starts_with("GET /api/hello?q=1 HTTP/1.1"), "{req}");
}

#[test]
fn websocket_bytes_are_tunnelled_both_ways() {
    let srv = Server::bind(0, fixtures().join("ui"), Duration::from_secs(30)).unwrap();
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let backend = l.local_addr().unwrap();
    let echo = thread::spawn(move || {
        let (mut s, _) = l.accept().unwrap();
        let mut buf = [0u8; 4096];
        let n = s.read(&mut buf).unwrap();
        assert!(String::from_utf8_lossy(&buf[..n]).contains("Upgrade: websocket"));
        s.write_all(b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n").unwrap();
        let n = s.read(&mut buf).unwrap();
        s.write_all(&buf[..n]).unwrap(); // echo a "frame"
    });
    srv.release_origin(&format!("http://{backend}"));
    let mut c = TcpStream::connect(srv.addr()).unwrap();
    c.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    c.write_all(b"GET /ws HTTP/1.1\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n").unwrap();
    let mut buf = [0u8; 4096];
    let n = c.read(&mut buf).unwrap();
    assert!(String::from_utf8_lossy(&buf[..n]).starts_with("HTTP/1.1 101"));
    c.write_all(b"\x81\x02hi").unwrap();
    let n = c.read(&mut buf).unwrap();
    assert_eq!(&buf[..n], b"\x81\x02hi");
    echo.join().unwrap();
}

#[test]
fn held_requests_get_503_after_the_hold_window() {
    let srv = Server::bind(0, fixtures().join("ui"), Duration::from_millis(400)).unwrap();
    let started = Instant::now();
    let resp = get(srv.addr(), "GET /api/x HTTP/1.1\r\n\r\n");
    assert!(resp.starts_with("HTTP/1.1 503"), "{resp}");
    assert!(resp.contains("Retry-After"));
    assert!(started.elapsed() >= Duration::from_millis(350));
    // Static files still work after the window.
    assert!(get(srv.addr(), "GET /index.html HTTP/1.1\r\n\r\n").starts_with("HTTP/1.1 200"));
}

#[test]
fn closed_gate_answers_503_at_once() {
    let srv = Server::bind(0, fixtures().join("ui"), Duration::from_secs(30)).unwrap();
    srv.gate().close();
    let started = Instant::now();
    assert!(get(srv.addr(), "GET /api/x HTTP/1.1\r\n\r\n").starts_with("HTTP/1.1 503"));
    assert!(started.elapsed() < Duration::from_secs(2));
}
