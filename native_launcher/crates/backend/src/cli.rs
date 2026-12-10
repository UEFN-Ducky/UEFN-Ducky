//! The backend's command line, shared by `Ducky-Backend` and the launcher's `--backend`
//! role (`Ducky-Launcher.exe --backend`: the backend under the window's own image name, so
//! Task Manager keeps Ducky in one row).
//!
//! `[--port N]`: bind loopback, say hello on stdout, serve until stdin closes (the launcher
//! went away) or a `bye` line arrives. A `call` line on stdin is the window's own call
//! (`serve` answers it on stdout).
//!
//! `migrate <ducky.db> [--to N]`: bring that database to this build's schema, print one
//! JSON line and end.
//!
//! `--browser-relock <pid>`: once that process and its browser have exited, lock the saved
//! browser logins again (`api::account::vault::start_watcher` starts it).
//!
//! `--update-probe <out.json>`: the update check (and on CI a Restart) the Mac install
//! check drives.
//!
//! `--verify-panel <out.json>`: the installer's gate, the packaged panel
//! (`_internal/frontend/ui_web`) matches its recovery archive.
//!
//! `--ensure-panel <dist>`: print the folder to serve that UI from: `dist` when it matches
//! its `panel-dist.zip`, else a copy rebuilt from it (the launcher asks).
//!
//! `mcp`: the MCP server on stdin/stdout, for an IDE's agent.
#![allow(clippy::disallowed_methods)] // the process's entry: blocking stdin and exits by design

use std::io::{BufRead, Write};
use std::process::ExitCode;

use tokio::net::TcpListener;
use tokio::sync::oneshot;

/// `heap-profile` builds: every allocation goes through dhat, so `serve` can report who made it.
/// Here rather than in a `main.rs`: both binaries (`Ducky-Backend`, the launcher's `--backend`) get it.
#[cfg(feature = "heap-profile")]
#[global_allocator]
static HEAP: dhat::Alloc = dhat::Alloc;

/// The first word of each command this answers, `--backend`'s own arguments aside.
pub const COMMANDS: [&str; 7] = ["mcp", "bridge", "migrate", "--browser-relock", "--update-probe", "--verify-panel", "--ensure-panel"];

pub fn port_arg(args: &[String]) -> u16 {
    let mut args = args.iter();
    while let Some(a) = args.next() {
        if a == "--port" {
            return args.next().and_then(|p| p.parse().ok()).unwrap_or(0);
        }
    }
    0
}

/// Resolves when the launcher says bye or its end of stdin closes; its `call` lines go to
/// the second half.
fn launcher_lines() -> (oneshot::Receiver<()>, crate::LauncherCalls) {
    let (tx, rx) = oneshot::channel();
    let (calls_tx, calls) = tokio::sync::mpsc::unbounded_channel();
    // A plain thread: reading stdin blocks, and it has to outlive nothing.
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines() {
            let Ok(line) = line else { break };
            let Ok(msg) = serde_json::from_str::<serde_json::Value>(&line) else { continue };
            match msg["t"].as_str() {
                Some("bye") => break,
                Some("call") => drop(calls_tx.send(msg)),
                _ => {}
            }
        }
        let _ = tx.send(());
    });
    (rx, calls)
}

/// Run the backend with `args` (argv without the program, and without `--backend`).
pub fn run(args: Vec<String>) -> ExitCode {
    let first = args.first().map(String::as_str);
    if first == Some("migrate") {
        let (ok, line) = crate::store::migrate::cli(&args[1..]);
        println!("{line}");
        return if ok { ExitCode::SUCCESS } else { ExitCode::FAILURE };
    }
    if first == Some("mcp") {
        return mcp_stdio();
    }
    if first == Some("bridge") {
        // `UEFN-Ducky.exe bridge [--port N] [--ducky-run-id R]`: IDE configs written before
        // `mcp`, now that UEFN-Ducky.exe is this binary. The flags as `launcher.py` passed them.
        for (flag, key) in [("--port", "UEFN_DUCKY_PORT"), ("--ducky-run-id", "DUCKY_RUN_ID")] {
            if let Some(value) = args.iter().position(|a| a == flag).and_then(|i| args.get(i + 1)) {
                std::env::set_var(key, value);
            }
        }
        return mcp_stdio();
    }
    if first == Some("--browser-relock") {
        let pid = args.get(1).and_then(|p| p.parse().ok()).unwrap_or(0);
        let code = crate::api::account::vault::relock_after(pid, std::time::Duration::from_secs(120));
        return ExitCode::from(u8::try_from(code).unwrap_or(1));
    }
    if first == Some("--update-probe") {
        return update_probe(args.get(1).map_or("update-probe.json", String::as_str));
    }
    if first == Some("--verify-panel") {
        let data = std::env::current_exe().ok().and_then(|exe| exe.parent().map(crate::bundle_dir)).filter(|dir| dir.is_dir());
        let output = std::path::Path::new(args.get(1).map_or("panel-check.json", String::as_str));
        let code = crate::api::app_info::panel::check_installed_panel(output, data.as_deref());
        return ExitCode::from(u8::try_from(code).unwrap_or(1));
    }
    if first == Some("--ensure-panel") {
        let dist = std::path::Path::new(args.get(1).map_or("", String::as_str));
        return match crate::api::app_info::panel::ensure_panel_dist(dist, None) {
            Ok(dir) => {
                println!("{}", dir.display());
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("--ensure-panel: {e}");
                ExitCode::FAILURE
            }
        };
    }
    serve(port_arg(&args))
}

/// `--update-probe <out.json>`: the update row's state, and with DUCKY_UPDATE_APPLY=1 on a
/// CI runner a Restart (`api::update::cli_probe`).
#[tokio::main]
async fn update_probe(output: &str) -> ExitCode {
    ExitCode::from(crate::api::update::cli_probe(std::path::Path::new(output)).await)
}

/// `mcp`: the MCP server on stdin/stdout, for an IDE's agent.
#[tokio::main]
async fn mcp_stdio() -> ExitCode {
    match crate::mcp::server::serve_stdio().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("mcp: {e}");
            ExitCode::FAILURE
        }
    }
}

#[tokio::main]
async fn serve(port: u16) -> ExitCode {
    crate::log_panics();
    // Written when this returns (a `bye` or stdin closing), not when the process is killed.
    #[cfg(feature = "heap-profile")]
    let _heap = std::env::var_os("DUCKY_HEAP_PROFILE").map(|file| dhat::Profiler::builder().file_name(file).trim_backtraces(None).build());
    let listener = match TcpListener::bind(("127.0.0.1", port)).await {
        Ok(l) => l,
        Err(e) => {
            eprintln!("bind 127.0.0.1: {e}");
            return ExitCode::FAILURE;
        }
    };
    let port = listener.local_addr().map(|a| a.port()).unwrap_or(0);
    {
        let mut out = std::io::stdout().lock();
        let _ = writeln!(out, "{}", crate::hello_line(port));
        let _ = out.flush();
    }
    let (gone, calls) = launcher_lines();
    match crate::serve(listener, async move { drop(gone.await) }, calls).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("serve: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_port_is_read_wherever_it_stands() {
        let words = |list: &[&str]| list.iter().map(|w| w.to_string()).collect::<Vec<_>>();
        assert_eq!(port_arg(&words(&["--port", "4200"])), 4200);
        assert_eq!(port_arg(&words(&["--x", "--port", "7"])), 7);
        assert_eq!((port_arg(&words(&[])), port_arg(&words(&["--port"])), port_arg(&words(&["--port", "x"]))), (0, 0, 0));
    }
}
