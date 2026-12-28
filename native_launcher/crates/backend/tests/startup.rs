//! What the real `Ducky-Backend` starts by itself: the workflow scheduler and the `/mcp`
//! that agents' `Ducky-Backend mcp` relays to, and the plugin host.
#![allow(clippy::disallowed_methods)] // sync tests: no async runtime here

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::time::Duration;

use supervisor::{Config, Supervisor};

fn request(origin: &str, head: &str) -> String {
    let mut s = TcpStream::connect(origin.strip_prefix("http://").unwrap()).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    write!(s, "{head}\r\nHost: x\r\nConnection: close\r\nContent-Length: 2\r\nContent-Type: application/json\r\n\r\n{{}}").unwrap();
    let mut out = String::new();
    let _ = s.read_to_string(&mut out);
    out
}

/// What the app's own channel on `port` first says to a relay with `token`.
fn first_frame(port: u64, token: &str) -> String {
    let mut s = TcpStream::connect(format!("127.0.0.1:{port}")).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let hello = serde_json::json!({"op": "hello", "token": token, "identity": {}}).to_string();
    s.write_all(&(hello.len() as u32).to_be_bytes()).unwrap();
    s.write_all(hello.as_bytes()).unwrap();
    let mut head = [0u8; 4];
    if s.read_exact(&mut head).is_err() {
        return String::new();
    }
    let mut said = vec![0u8; u32::from_be_bytes(head) as usize];
    s.read_exact(&mut said).unwrap();
    String::from_utf8(said).unwrap()
}

#[test]
fn startup_runs_the_scheduler_and_publishes_the_agents_mcp() {
    let tmp = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("startup-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    let mut cfg = Config::helper(env!("CARGO_BIN_EXE_Ducky-Backend"), &tmp);
    // Its own data folder: the real app's `rust_mcp.json` is never touched.
    for name in ["LOCALAPPDATA", "XDG_DATA_HOME", "HOME"] {
        cfg.env.push((name.into(), tmp.display().to_string()));
    }
    cfg.env.push(("DUCKY_WORKFLOW_SCHEDULER".into(), String::new()));
    // Not the app's background services: no site calls, no UEFN touched from a test.
    cfg.env.push(("DUCKY_SERVICES".into(), "off".into()));
    let mut sup = Supervisor::start(cfg).unwrap();
    let hello = sup.hello().unwrap().clone();

    let resp = request(&hello.origin, "GET /__rs/health HTTP/1.1");
    let body: serde_json::Value = serde_json::from_str(resp.split("\r\n\r\n").nth(1).unwrap()).unwrap();
    assert_eq!((&body["scheduler"], &body["mcp"]), (&true.into(), &true.into()), "{body}");

    let published = ["UEFN-Ducky", "Library/Application Support/UEFN-Ducky", ".local/share/UEFN-Ducky"].iter().map(|d| tmp.join(d).join("rust_mcp.json")).find(|p| p.exists()).expect("rust_mcp.json");
    let state: serde_json::Value = serde_json::from_slice(&std::fs::read(published).unwrap()).unwrap();
    assert_eq!(state["url"], format!("{}/mcp", hello.origin), "{state}");
    assert_eq!(state["pid"], hello.pid, "{state}");
    assert!(state["token"].as_str().is_some_and(|t| !t.is_empty()), "{state}");
    // Published: `/mcp` answers only a relay that shows the token.
    assert!(!request(&hello.origin, "POST /mcp HTTP/1.1").starts_with("HTTP/1.1 200"));
    // And so does the app's own channel, the way a relay goes: length-prefixed JSON.
    let own = state["frames"].as_u64().expect("the own channel's port");
    assert_eq!(first_frame(own, state["token"].as_str().unwrap()), r#"{"op":"hello_ok"}"#);
    assert_eq!(first_frame(own, "wrong"), "", "closed, nothing said");
    // Setup's "did the app open" check reads this run's boot record (Dec 2026: never written).
    let boot = ["UEFN-Ducky", "Library/Application Support/UEFN-Ducky", ".local/share/UEFN-Ducky"].iter().map(|d| tmp.join(d).join("crash").join("boot.json"));
    let boot: Vec<_> = boot.collect();
    let record = (0..50).find_map(|_| boot.iter().find_map(|p| std::fs::read(p).ok()).or_else(|| {
        std::thread::sleep(Duration::from_millis(100));
        None
    }));
    let record: serde_json::Value = serde_json::from_slice(&record.expect("crash/boot.json")).unwrap();
    assert_eq!((&record["state"], &record["pid"]), (&"ok".into(), &hello.pid.into()), "{record}");

    let _ = sup.shutdown("test");
    let _ = std::fs::remove_dir_all(&tmp);
}

/// A Python that runs (`$PYTHON`, then `py`, `python3`, `python`), as one program.
fn python() -> String {
    let named = std::env::var("PYTHON").ok().filter(|p| !p.trim().is_empty());
    named.into_iter().chain(["py", "python3", "python"].map(String::from)).find(|p| std::process::Command::new(p).arg("--version").output().is_ok_and(|o| o.status.success())).expect("no working Python; set $PYTHON")
}

#[test]
fn startup_starts_the_plugin_host_and_its_methods_answer() {
    let tmp = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("plugin-host-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    let app = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../ducky_app");
    let mut cfg = Config::helper(env!("CARGO_BIN_EXE_Ducky-Backend"), &tmp);
    for name in ["LOCALAPPDATA", "APPDATA", "XDG_DATA_HOME", "HOME"] {
        cfg.env.push((name.into(), tmp.display().to_string()));
    }
    // The host inherits these: its own data folder, signed out, no site.
    for (name, value) in [("DUCKY_TESTS_ISOLATED_APPDATA", "1"), ("DUCKYOS_BASE_URL", "https://127.0.0.1:9"), ("DUCKY_WORKFLOW_SCHEDULER", "off"), ("DUCKY_PLUGIN_HOST", "rust")] {
        cfg.env.push((name.into(), value.into()));
    }
    cfg.env.push(("DUCKY_PLUGIN_PYTHON".into(), python()));
    cfg.env.push(("DUCKY_APP_DIR".into(), app.display().to_string()));
    let mut sup = Supervisor::start(cfg).unwrap();
    let origin = sup.hello().unwrap().origin.clone();

    // A forwarded method: the host answers it (no host would say "not running").
    let mut s = TcpStream::connect(origin.strip_prefix("http://").unwrap()).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
    let body = r#"{"args": ["missing"]}"#;
    write!(s, "POST /__panel_api/get_uefn_plugin_secret_labels HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\nContent-Length: {}\r\nContent-Type: application/json\r\n\r\n{body}", body.len()).unwrap();
    let mut resp = String::new();
    let _ = s.read_to_string(&mut resp);
    assert!(resp.starts_with("HTTP/1.1 200"), "{resp}");
    assert!(!resp.contains("not running"), "{resp}");
    assert!(resp.contains("\"labels\""), "{resp}");

    let health = request(&origin, "GET /__rs/health HTTP/1.1");
    assert!(health.contains("\"plugin_host\":true"), "{health}");
    let _ = sup.shutdown("test");
    let _ = std::fs::remove_dir_all(&tmp);
}
