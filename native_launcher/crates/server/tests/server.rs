use server::port::{choose_listener_port, parse_saved_port, saved_port, PortChoice};
use server::{goes_to_rust, is_backend, is_rust, origin_addr, parse_head, resolve_static, Server, QUESTION_BROKER, RUST_METHODS};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

/// This PC's Host: the port owns the remote sign-in, so a request without it is refused (403).
const LOCAL: &str = "Host: 127.0.0.1\r\n";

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

#[test]
fn the_next_ducky_waits_for_the_closing_one_to_let_go_of_the_ui_port() {
    // After an update the last Ducky's window still holds the port for a moment.
    let old = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = old.local_addr().unwrap().port();
    let closing = thread::spawn(move || {
        thread::sleep(Duration::from_millis(400));
        drop(old);
    });
    let t0 = Instant::now();
    let srv = Server::bind_when_free(port, fixtures(), Duration::from_secs(30), Duration::from_secs(10)).expect("the port once it is free");
    closing.join().unwrap();
    assert_eq!(srv.addr().port(), port);
    assert!(t0.elapsed() >= Duration::from_millis(300), "{:?}", t0.elapsed());
    // A port that stays taken: the error once the wait is over, not before.
    let held = TcpListener::bind("127.0.0.1:0").unwrap();
    let t0 = Instant::now();
    assert!(Server::bind_when_free(held.local_addr().unwrap().port(), fixtures(), Duration::from_secs(30), Duration::from_millis(300)).is_err());
    assert!((Duration::from_millis(300)..Duration::from_secs(5)).contains(&t0.elapsed()), "{:?}", t0.elapsed());
}

#[test]
fn the_window_gets_its_page_even_when_the_ui_port_stays_taken() {
    // The last Ducky still on the port past the wait: the page on a free port, never the
    // backend's address (no page there: the 404 after the 1.2.547 update).
    let held = TcpListener::bind("127.0.0.1:0").unwrap();
    let taken = held.local_addr().unwrap().port();
    let srv = Server::bind_ui(taken, fixtures().join("ui"), Duration::from_secs(30), Duration::from_millis(300)).expect("a page on some port");
    assert_ne!(srv.addr().port(), taken);
    let resp = get(srv.addr(), &format!("GET / HTTP/1.1\r\n{LOCAL}\r\n"));
    assert!(resp.starts_with("HTTP/1.1 200") && resp.contains("fixture"), "{resp}");
    srv.gate().close();
    // Free once the last one let go: the port asked for.
    drop(held);
    let own = Server::bind_ui(taken, fixtures().join("ui"), Duration::from_secs(30), Duration::from_millis(300)).unwrap();
    assert_eq!(own.addr().port(), taken);
    own.gate().close();
}

/// `addr`'s answer once somebody serves it (a server only looking whether it is free doesn't).
fn get_when_up(addr: std::net::SocketAddr, raw: &str) -> String {
    let deadline = Instant::now() + Duration::from_secs(10);
    let ask = || -> std::io::Result<String> {
        let mut s = TcpStream::connect_timeout(&addr, Duration::from_millis(200))?;
        s.set_read_timeout(Some(Duration::from_secs(5)))?;
        s.write_all(raw.as_bytes())?;
        let mut out = String::new();
        s.read_to_string(&mut out).map(|_| out)
    };
    loop {
        match ask() {
            Ok(answer) if !answer.is_empty() => return answer,
            _ => assert!(Instant::now() < deadline, "nobody took {addr} back"),
        }
        thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn the_usual_ui_port_answers_again_once_whoever_held_it_is_gone() {
    // Dec 24 2026: a frozen last Ducky held it. The window ran on another port, and the agents'
    // tools, which call the usual one, stayed locked out even after the frozen one was ended.
    let held = TcpListener::bind("127.0.0.1:0").unwrap();
    let usual = held.local_addr().unwrap();
    let wait = Duration::from_millis(600);
    let srv = Server::bind_ui(usual.port(), fixtures().join("ui"), Duration::from_secs(30), wait).unwrap();
    srv.require_secret("s3cret");
    srv.gate().close();
    assert_ne!(srv.addr(), usual);
    drop(held);
    let freed = Instant::now();
    let page = format!("GET / HTTP/1.1\r\n{LOCAL}\r\n");
    let resp = get_when_up(usual, &page);
    assert!(resp.starts_with("HTTP/1.1 200") && resp.contains("fixture"), "{resp}");
    assert!(freed.elapsed() >= wait, "another Ducky that restarts has {wait:?} to be back on it");
    // The same server behind both: the window's port still answers, and neither lets a caller in
    // without the secret.
    for addr in [usual, srv.addr()] {
        assert!(get(addr, &page).contains("fixture"), "{addr}");
        let call = get(addr, &format!("POST /__panel_event HTTP/1.1\r\n{LOCAL}\r\n"));
        assert!(call.starts_with("HTTP/1.1 401"), "{addr}: {call}");
    }
    srv.stop();
    let deadline = Instant::now() + Duration::from_secs(5);
    while TcpListener::bind(usual).is_err() {
        assert!(Instant::now() < deadline, "a stopped server lets go of both ports");
        thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn a_stopped_server_no_longer_waits_for_the_usual_port() {
    let held = TcpListener::bind("127.0.0.1:0").unwrap();
    let usual = held.local_addr().unwrap();
    let wait = Duration::from_millis(200);
    Server::bind_ui(usual.port(), fixtures().join("ui"), Duration::from_secs(30), wait).unwrap().stop();
    drop(held);
    thread::sleep(wait * 6);
    assert!(TcpListener::bind(usual).is_ok(), "nobody took it");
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
        assert!(!goes_to_rust(&call("get_appearance_x", host)), "{host}");
        assert!(goes_to_rust(&call("send_message", host)), "a person's turn runs in Rust by default: {host}");
        assert!(goes_to_rust(&call("apply_update", host)), "Rust's updater by default: {host}");
        assert!(goes_to_rust(&call("ui_rpc_respond", host)), "the question broker: {host}");
        assert!(goes_to_rust(&call("get_settings", host)), "a ported method, by the method list: {host}");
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

// ---- live server ----

#[test]
fn serves_static_ui_before_hello() {
    let srv = Server::bind(0, fixtures().join("ui"), Duration::from_secs(30)).unwrap();
    let resp = get(srv.addr(), &format!("GET / HTTP/1.1\r\n{LOCAL}\r\n"));
    assert!(resp.starts_with("HTTP/1.1 200"), "{resp}");
    assert!(resp.contains("text/html") && resp.contains("fixture"));
    srv.gate().close(); // no backend: a path with no file here is a plain 404
    let miss = get(srv.addr(), &format!("GET /nope.js HTTP/1.1\r\n{LOCAL}\r\n"));
    assert!(miss.starts_with("HTTP/1.1 404"), "{miss}");
}

#[test]
fn paths_without_a_file_here_go_to_the_backend() {
    // Plugin panels load the kit from /plugin-ui/: served from the launcher's folder it was
    // a 404 and every plugin drew as bare HTML.
    let srv = Server::bind(0, fixtures().join("ui"), Duration::from_secs(30)).unwrap();
    let (backend, seen) = fake_backend();
    srv.release_origin(&format!("http://{backend}"));
    let resp = get(srv.addr(), &format!("GET /plugin-ui/forge/kit/ducky.css HTTP/1.1\r\n{LOCAL}\r\n"));
    assert!(resp.starts_with("HTTP/1.1 200") && resp.ends_with("from-backend"), "{resp}");
    let req = String::from_utf8(seen.join().unwrap()).unwrap();
    assert!(req.starts_with("GET /plugin-ui/forge/kit/ducky.css HTTP/1.1"), "{req}");
    // Files the launcher has are still its own.
    assert!(get(srv.addr(), &format!("GET /index.html HTTP/1.1\r\n{LOCAL}\r\n")).contains("fixture"));
}

#[test]
fn a_tunnelled_request_closes_so_the_next_ui_file_comes_back_here() {
    // 1.2.535's window: the browser kept the tunnelled connection alive and sent its next
    // requests (/assets/*.css, fonts, chunks) down it to Ducky-Backend, which 404'd them all.
    let srv = Server::bind(0, fixtures().join("ui"), Duration::from_secs(30)).unwrap();
    let (rust, seen) = fake_backend();
    srv.rust_gate().release(rust);
    let call = format!("GET /__rs/health HTTP/1.1\r\n{LOCAL}Connection: keep-alive\r\nKeep-Alive: timeout=5\r\n\r\n");
    assert!(get(srv.addr(), &call).ends_with("from-backend"));
    let sent = String::from_utf8(seen.join().unwrap()).unwrap().to_lowercase();
    assert_eq!(sent.matches("connection:").count(), 1, "{sent}");
    assert!(sent.contains("connection: close\r\n") && !sent.contains("keep-alive"), "{sent}");
    assert!(sent.starts_with("get /__rs/health http/1.1\r\nhost: 127.0.0.1\r\n") && sent.ends_with("\r\n\r\n"), "{sent}");
    // A websocket keeps its upgrade: it is one long connection by design.
    let (rust, seen) = fake_backend();
    srv.rust_gate().release(rust);
    get(srv.addr(), &format!("GET /__rs/ws HTTP/1.1\r\n{LOCAL}Connection: Upgrade\r\nUpgrade: websocket\r\n\r\n"));
    let sent = String::from_utf8(seen.join().unwrap()).unwrap();
    assert!(sent.contains("Connection: Upgrade\r\n") && !sent.contains("close"), "{sent}");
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
    assert!(get(srv.addr(), &format!("GET / HTTP/1.1\r\n{LOCAL}\r\n")).ends_with("old-index"));
    srv.prefer_root(&new);
    let idx = get(srv.addr(), &format!("GET / HTTP/1.1\r\n{LOCAL}\r\n"));
    assert!(idx.ends_with("new-index") && idx.contains("Cache-Control: no-cache"), "{idx}");
    for chunk in ["View-New.js", "View-Old.js"] {
        let r = get(srv.addr(), &format!("GET /assets/{chunk} HTTP/1.1\r\n{LOCAL}\r\n"));
        assert!(r.starts_with("HTTP/1.1 200") && r.contains("Content-Type: text/javascript"), "{chunk}: {r}");
    }
    assert!(get(srv.addr(), &format!("GET /assets/View-Gone.js HTTP/1.1\r\n{LOCAL}\r\n")).starts_with("HTTP/1.1 404"));
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn a_removed_root_falls_back_to_the_install() {
    let base = std::env::temp_dir().join(format!("ducky-fallback-{}", std::process::id()));
    let (picked, own) = (base.join("picked"), base.join("own"));
    for (d, idx) in [(&picked, "picked-index"), (&own, "own-index")] {
        std::fs::create_dir_all(d).unwrap();
        std::fs::write(d.join("index.html"), idx).unwrap();
    }
    let srv = Server::bind(0, &picked, Duration::from_secs(30)).unwrap();
    srv.gate().close();
    srv.fallback_root(&own);
    srv.fallback_root(&own);
    assert!(get(srv.addr(), &format!("GET / HTTP/1.1\r\n{LOCAL}\r\n")).ends_with("picked-index"));
    std::fs::remove_dir_all(&picked).unwrap();
    assert!(get(srv.addr(), &format!("GET / HTTP/1.1\r\n{LOCAL}\r\n")).ends_with("own-index"));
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
fn every_rpc_from_this_pc_goes_to_rust_and_other_pcs_are_refused() {
    for body in [r#"{"method": "steer_take", "args": ["c1"]}"#, r#"{"method": "window_show", "params": {}}"#, "not json"] {
        let (srv, _py, rs_seen) = broker_moved("from-rust");
        assert!(rpc(srv.addr(), "127.0.0.1:4199", body).ends_with("from-rust"), "{body}");
        assert!(String::from_utf8(rs_seen.join().unwrap()).unwrap().ends_with(body), "{body}");
    }
    // The question broker is this PC's bridge: another Host never reaches it, cookie or not.
    let (srv, _py, _rs) = broker_moved("from-rust");
    assert!(rpc(srv.addr(), "pc.uefnducky.org", r#"{"method": "ask_user", "params": {}}"#).starts_with("HTTP/1.1 403"));
}

#[test]
fn a_re_poll_leg_goes_to_the_rust_broker() {
    let (srv, _py, rs_seen) = broker_moved(r#"{"pending": true, "request_id": "r1"}"#);
    let resp = get(srv.addr(), "GET /__panel_rpc?id=r1 HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n");
    assert!(resp.starts_with("HTTP/1.1 200") && resp.ends_with(r#""request_id": "r1"}"#), "{resp}");
    assert!(String::from_utf8(rs_seen.join().unwrap()).unwrap().starts_with("GET /__panel_rpc?id=r1"));
}

#[test]
fn the_real_server_sends_a_question_to_the_rust_broker() {
    assert!(QUESTION_BROKER.iter().all(|p| is_rust(p)));
    let srv = Server::bind(0, fixtures().join("ui"), Duration::from_secs(30)).unwrap();
    let (python, _py) = fake_answering("from-python");
    let (rust, rs_seen) = fake_answering("from-rust");
    srv.release_origin(&format!("http://{python}"));
    srv.rust_gate().release(rust);
    assert!(rpc(srv.addr(), "127.0.0.1", r#"{"method": "ask_user", "params": {}}"#).ends_with("from-rust"));
    rs_seen.join().unwrap();
}

#[test]
fn every_contract_method_rust_serves_routes_to_rust() {
    let contract = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../ducky_app/frontend/ui_web/api_contract.json")).unwrap();
    let contract: serde_json::Map<String, serde_json::Value> = serde_json::from_str(&contract).unwrap();
    let served: Vec<&str> = RUST_METHODS.lines().map(str::trim).filter(|m| !m.is_empty()).collect();
    let (mut rust, mut python) = (0, Vec::new());
    for name in contract.keys() {
        let path = format!("/__panel_api/{name}");
        if served.contains(&name.as_str()) {
            assert!(is_rust(&path), "{name} is served by Rust but routed to Python");
            rust += 1;
        } else if !is_rust(&path) {
            python.push(name.as_str());
        }
    }
    // Every method Rust serves routes there, the contract's or not (the switched groups by their default).
    assert!(served.iter().all(|m| is_rust(&format!("/__panel_api/{m}"))));
    println!("contract methods routed to Rust: {rust}; still on Python: {} {python:?}", python.len());
    assert!(rust > 300, "the method list lost its names: {rust}");
}

#[test]
fn api_is_held_then_released_on_hello() {
    let srv = Server::bind(0, fixtures().join("ui"), Duration::from_secs(30)).unwrap();
    let (backend, seen) = fake_backend();
    let addr = srv.addr();
    let started = Instant::now();
    let client = thread::spawn(move || get(addr, &format!("GET /api/hello?q=1 HTTP/1.1\r\n{LOCAL}\r\n")));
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
    c.write_all(format!("GET /ws HTTP/1.1\r\n{LOCAL}Upgrade: websocket\r\nConnection: Upgrade\r\n\r\n").as_bytes()).unwrap();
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
    let resp = get(srv.addr(), &format!("GET /api/x HTTP/1.1\r\n{LOCAL}\r\n"));
    assert!(resp.starts_with("HTTP/1.1 503"), "{resp}");
    assert!(resp.contains("Retry-After"));
    assert!(started.elapsed() >= Duration::from_millis(350));
    // Static files still work after the window.
    assert!(get(srv.addr(), &format!("GET /index.html HTTP/1.1\r\n{LOCAL}\r\n")).starts_with("HTTP/1.1 200"));
}

#[test]
fn closed_gate_answers_503_at_once() {
    let srv = Server::bind(0, fixtures().join("ui"), Duration::from_secs(30)).unwrap();
    srv.gate().close();
    let started = Instant::now();
    assert!(get(srv.addr(), &format!("GET /api/x HTTP/1.1\r\n{LOCAL}\r\n")).starts_with("HTTP/1.1 503"));
    assert!(started.elapsed() < Duration::from_secs(2));
}

// ---- the remote sign-in, owned by the UI port ----

/// A UI port that owns the remote sign-in, its data folder kept apart per test.
fn remote_owned(name: &str) -> (Server, std::sync::Arc<server::remote::Auth>, PathBuf) {
    let dir = std::env::temp_dir().join(format!("ducky-server-remote-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let srv = Server::bind(0, fixtures().join("ui"), Duration::from_secs(30)).unwrap();
    let auth = std::sync::Arc::new(server::remote::Auth::new(&dir));
    srv.own_remote_auth(auth.clone());
    (srv, auth, dir)
}

fn remote(addr: std::net::SocketAddr, line: &str, extra: &str) -> String {
    get(addr, &format!("{line} HTTP/1.1\r\nHost: pc.example.test\r\n{extra}Content-Length: 0\r\n\r\n"))
}

#[test]
fn a_remote_browser_signs_in_once_and_is_refused_after_sign_out_all() {
    let (srv, auth, dir) = remote_owned("signin");
    let addr = srv.addr();
    // Not signed in: a call gets 403, a top-level page goes to the site.
    assert!(remote(addr, "POST /__panel_api/get_settings", "").starts_with("HTTP/1.1 403"));
    let page = remote(addr, "GET /", "Sec-Fetch-Dest: document\r\n");
    assert!(page.starts_with("HTTP/1.1 302") && page.contains("Location: https://uefnducky.org/profile"), "{page}");
    // A login code gives the cookie, once.
    let code = auth.mint_login_token().unwrap();
    let login = remote(addr, &format!("GET /__remote_login?t={code}"), "");
    assert!(login.starts_with("HTTP/1.1 302"), "{login}");
    let cookie = login.split("Set-Cookie: ").nth(1).unwrap().split(';').next().unwrap().to_string();
    assert!(cookie.starts_with("ducky_remote=") && login.contains("HttpOnly; Secure; SameSite=None"));
    assert!(remote(addr, &format!("GET /__remote_login?t={code}"), "").starts_with("HTTP/1.1 403"));
    // A code is no use from this PC either.
    let local_code = auth.mint_login_token().unwrap();
    assert!(get(addr, &format!("GET /__remote_login?t={local_code} HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")).starts_with("HTTP/1.1 403"));
    // Signed in: the call reaches the backend; the desktop's bridges still never do.
    let (python, seen) = fake_backend();
    srv.release_origin(&format!("http://{python}"));
    let with_cookie = format!("Cookie: {cookie}\r\n");
    assert!(remote(addr, "POST /__panel_api/get_settings", &with_cookie).contains("from-backend"));
    assert!(first_line(seen).starts_with("POST /__panel_api/get_settings"));
    assert!(remote(addr, "POST /__panel_rpc", &with_cookie).starts_with("HTTP/1.1 403"));
    // Another PC never reads or ends the sessions; this PC does.
    assert!(remote(addr, "GET /__remote/state", &with_cookie).starts_with("HTTP/1.1 403"));
    let state = get(addr, "GET /__remote/state HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n");
    assert!(state.contains(r#""sessions":1"#), "{state}");
    assert!(get(addr, "POST /__remote/sign_out_all HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 0\r\n\r\n").contains(r#"{"ok": true}"#));
    assert!(remote(addr, "POST /__panel_api/get_settings", &with_cookie).starts_with("HTTP/1.1 403"));
    assert!(get(addr, "GET /__remote/state HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n").contains(r#""sessions":0"#));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_second_remote_view_viewer_kicks_the_first() {
    let (srv, auth, dir) = remote_owned("viewers");
    let cookie = format!("Cookie: ducky_remote={}\r\n", auth.issue_cookie("pc.example.test").unwrap());
    let open = |addr| {
        let mut s = TcpStream::connect(addr).unwrap();
        let req = format!("GET /__window_stream?id=desktop HTTP/1.1\r\nHost: pc.example.test\r\nUpgrade: websocket\r\nSec-WebSocket-Key: k\r\n{cookie}\r\n");
        s.write_all(req.as_bytes()).unwrap();
        s
    };
    let mut first = open(srv.addr());
    let deadline = Instant::now() + Duration::from_secs(5);
    while auth.viewer_count() == 0 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
    let _second = open(srv.addr());
    first.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut seen = Vec::new();
    let _ = first.read_to_end(&mut seen);
    // This port answers the handshake itself, then the newer viewer's arrival kicks this one.
    let text = String::from_utf8_lossy(&seen);
    assert!(text.starts_with("HTTP/1.1 101") && text.contains("Sec-WebSocket-Accept: "), "{text}");
    assert!(seen.ends_with(&server::remote::ws_text(br#"{"type": "rtc", "kind": "kicked"}"#)), "{text}");
    // No viewer to watch, or no key: refused.
    let bad = format!("GET /__window_stream?id=0 HTTP/1.1\r\nHost: pc.example.test\r\nUpgrade: websocket\r\nSec-WebSocket-Key: k\r\n{cookie}\r\n");
    assert!(get(srv.addr(), &bad).starts_with("HTTP/1.1 400"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_port_owns_the_sign_in_from_the_start() {
    let srv = Server::bind(0, fixtures().join("ui"), Duration::from_secs(30)).unwrap();
    let (python, _seen) = fake_backend();
    srv.release_origin(&format!("http://{python}"));
    assert!(remote(srv.addr(), "POST /__panel_api/get_settings", "").starts_with("HTTP/1.1 403"));
}

#[test]
fn a_signed_in_remote_call_reaches_rust_marked_and_a_forged_mark_is_dropped() {
    let (srv, auth, dir) = remote_owned("mark");
    let cookie = format!("Cookie: ducky_remote={}\r\n", auth.issue_cookie("pc.example.test").unwrap());
    let (rust, seen) = fake_backend();
    srv.rust_gate().release(rust);
    assert!(remote(srv.addr(), "POST /__panel_api/get_settings", &cookie).ends_with("from-backend"));
    let sent = String::from_utf8(seen.join().unwrap()).unwrap();
    assert_eq!(sent.matches(server::REMOTE_MARK).count(), 1, "{sent}");
    // From this PC the browser's own mark never gets through.
    let (rust, seen) = fake_backend();
    srv.rust_gate().release(rust);
    let forged = format!("POST /__panel_api/get_settings HTTP/1.1\r\nHost: 127.0.0.1\r\n{}: 1\r\nContent-Length: 0\r\n\r\n", server::REMOTE_MARK);
    assert!(get(srv.addr(), &forged).ends_with("from-backend"));
    assert!(!String::from_utf8(seen.join().unwrap()).unwrap().contains(server::REMOTE_MARK));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_window_shows_another_ducky_from_the_same_build() {
    let root = fixtures().join("ui");
    assert_eq!(resolve_static(&root, "/remote-ducky/"), Some(root.join("index.html")));
    assert_eq!(resolve_static(&root, "/remote-ducky/assets/a.js"), Some(root.join("assets/a.js")));
    // The window's whole address: its query never reaches the file lookup.
    let head = parse_head(b"GET /remote-ducky/?direct=ducky&to=key-1&name=Zo%C3%AB%20PC&chat=c%3A1 HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n").unwrap();
    assert!(!is_backend(&head), "the page is a file of this build");
    assert_eq!(resolve_static(&root, &head.path), Some(root.join("index.html")));
    assert_eq!(resolve_static(&root, "/remote-ducky"), Some(root.join("index.html")));
    // Its worker is registered beside the page, so its scope stays under /remote-ducky/.
    assert_eq!(resolve_static(&root, "/remote-ducky/sw.js"), Some(root.join("sw.js")));
    assert!(server::is_rust("/plugin-ui/forge/index.html") && server::is_rust("/chat-attachments/c1/a.png"));
}
