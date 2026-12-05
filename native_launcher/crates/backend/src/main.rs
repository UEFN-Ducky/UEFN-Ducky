//! `Ducky-Backend [--port N]`: bind loopback, say hello on stdout, serve until stdin closes
//! (the launcher went away) or a `bye` line arrives. A `call` line on stdin is the window's
//! own call (`backend::serve` answers it on stdout).
//!
//! `Ducky-Backend migrate <ducky.db> [--to N]`: bring that database to this build's schema,
//! print one JSON line and end.
//!
//! `Ducky-Backend --browser-relock <pid>`: once that process and its browser have exited,
//! lock the saved browser logins again (`api::account::vault::start_watcher` starts it).
//!
//! `Ducky-Backend --update-probe <out.json>`: the update check (and on CI a Restart) the
//! Mac install check drives.
//!
//! `Ducky-Backend --verify-panel <out.json>`: the installer's gate, the packaged panel
//! (`_internal/frontend/ui_web`) matches its recovery archive.
//!
//! `Ducky-Backend --ensure-panel <dist>`: print the folder to serve that UI from: `dist`
//! when it matches its `panel-dist.zip`, else a copy rebuilt from it (the launcher asks).
//!
//! No console on Windows: agent CLIs start `Ducky-Backend mcp` without hiding it, and a
//! console EXE opens a window for every chat. Its pipes still carry stdin/stdout; the
//! console programs it starts pass CREATE_NO_WINDOW themselves.
#![cfg_attr(not(test), windows_subsystem = "windows")]

use std::io::{BufRead, Write};
use std::process::ExitCode;

use tokio::net::TcpListener;
use tokio::sync::oneshot;

fn port_arg() -> u16 {
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        if a == "--port" {
            return args.next().and_then(|p| p.parse().ok()).unwrap_or(0);
        }
    }
    0
}

/// Resolves when the launcher says bye or its end of stdin closes; its `call` lines go to
/// the second half.
fn launcher_lines() -> (oneshot::Receiver<()>, backend::LauncherCalls) {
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

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().is_some_and(|a| a == "migrate") {
        let (ok, line) = backend::store::migrate::cli(&args[1..]);
        println!("{line}");
        return if ok { ExitCode::SUCCESS } else { ExitCode::FAILURE };
    }
    if args.first().is_some_and(|a| a == "mcp") {
        return mcp_stdio();
    }
    if args.first().is_some_and(|a| a == "--browser-relock") {
        let pid = args.get(1).and_then(|p| p.parse().ok()).unwrap_or(0);
        let code = backend::api::account::vault::relock_after(pid, std::time::Duration::from_secs(120));
        return ExitCode::from(u8::try_from(code).unwrap_or(1));
    }
    if args.first().is_some_and(|a| a == "--update-probe") {
        return update_probe(args.get(1).map_or("update-probe.json", String::as_str));
    }
    if args.first().is_some_and(|a| a == "--verify-panel") {
        let data = std::env::current_exe().ok().and_then(|exe| exe.parent().map(|dir| dir.join("_internal"))).filter(|dir| dir.is_dir());
        let output = std::path::Path::new(args.get(1).map_or("panel-check.json", String::as_str));
        let code = backend::api::app_info::panel::check_installed_panel(output, data.as_deref());
        return ExitCode::from(u8::try_from(code).unwrap_or(1));
    }
    if args.first().is_some_and(|a| a == "--ensure-panel") {
        let dist = std::path::Path::new(args.get(1).map_or("", String::as_str));
        return match backend::api::app_info::panel::ensure_panel_dist(dist, None) {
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
    serve()
}

/// `Ducky-Backend --update-probe <out.json>`: the update row's state, and with
/// DUCKY_UPDATE_APPLY=1 on a CI runner a Restart (`backend::api::update::cli_probe`).
#[tokio::main]
async fn update_probe(output: &str) -> ExitCode {
    ExitCode::from(backend::api::update::cli_probe(std::path::Path::new(output)).await)
}

/// `Ducky-Backend mcp`: the MCP server on stdin/stdout, for an IDE's agent.
#[tokio::main]
async fn mcp_stdio() -> ExitCode {
    match backend::mcp::server::serve_stdio().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("mcp: {e}");
            ExitCode::FAILURE
        }
    }
}

#[tokio::main]
async fn serve() -> ExitCode {
    backend::log_panics();
    let listener = match TcpListener::bind(("127.0.0.1", port_arg())).await {
        Ok(l) => l,
        Err(e) => {
            eprintln!("bind 127.0.0.1: {e}");
            return ExitCode::FAILURE;
        }
    };
    let port = listener.local_addr().map(|a| a.port()).unwrap_or(0);
    {
        let mut out = std::io::stdout().lock();
        let _ = writeln!(out, "{}", backend::hello_line(port));
        let _ = out.flush();
    }
    let (gone, calls) = launcher_lines();
    match backend::serve(listener, async move { drop(gone.await) }, calls).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("serve: {e}");
            ExitCode::FAILURE
        }
    }
}
