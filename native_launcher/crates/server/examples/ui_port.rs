//! The launcher's UI port on its own, for `ducky_app/tests/parity/test_routes.py`:
//! `ui_port <ui folder>` prints `{"addr": "127.0.0.1:N"}`, then reads `python <origin>` /
//! `rust <origin>` lines from stdin to release each backend's gate; stdin closed = quit.

use std::io::BufRead;
use std::time::Duration;

fn main() {
    let root = std::env::args().nth(1).unwrap_or_else(|| ".".into());
    let srv = server::Server::bind(0, root, Duration::from_secs(30)).expect("bind");
    println!("{}", serde_json::json!({"addr": srv.addr().to_string()}));
    for line in std::io::stdin().lock().lines().map_while(Result::ok) {
        match line.split_once(' ') {
            Some(("python", origin)) => _ = srv.release_origin(origin.trim()),
            Some(("rust", origin)) => {
                if let Some(addr) = server::origin_addr(origin.trim()) {
                    srv.rust_gate().release(addr);
                }
            }
            _ => {}
        }
        println!("ok");
    }
}
