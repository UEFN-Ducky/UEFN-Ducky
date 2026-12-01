//! What the real `Ducky-Backend` starts by itself: the workflow scheduler and the `/mcp`
//! that agents' `Ducky-Backend mcp` relays to.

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

    let _ = sup.shutdown("test");
    let _ = std::fs::remove_dir_all(&tmp);
}
