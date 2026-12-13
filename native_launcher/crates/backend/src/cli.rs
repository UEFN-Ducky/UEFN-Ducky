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
//!
//! `sandbox-*` ([`SandboxRole`]): the walled sandbox's helper, relay, health check and
//! engine removal, each `<role> --flag value ...` with exact flags. Routed before any app
//! start: a bad call prints its usage and exits [`EXIT_USAGE`]; a role this build has no
//! handler for exits [`EXIT_UNAVAILABLE`]. No window, no server either way.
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

/// Every `sandbox-*` first word belongs to the backend, unknown ones too (they are refused
/// there with usage, never taken for a launch).
pub const SANDBOX_PREFIX: &str = "sandbox-";

/// Whether `word`, argv's first, is a backend command rather than a launch.
pub fn is_command(word: &str) -> bool {
    COMMANDS.contains(&word) || word.starts_with(SANDBOX_PREFIX)
}

/// A malformed sandbox call: unknown role, missing, repeated or unknown flag (`EX_USAGE`).
pub const EXIT_USAGE: u8 = 64;
/// A well-formed sandbox call this build has no handler for (`EX_UNAVAILABLE`).
pub const EXIT_UNAVAILABLE: u8 = 69;

/// The walled sandbox's backend roles.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SandboxRole {
    /// `sandbox-exec --spec <run.json>`: start one walled command from its spec.
    Exec,
    /// `sandbox-relay --spec <relay.json>`: the network relay for a walled run.
    Relay,
    /// `sandbox-check [--out <report.json>]`: which walls this PC can hold.
    Check,
    /// `sandbox-engine-remove --engine <id> --confirm <token>`: remove an installed engine.
    EngineRemove,
}

impl SandboxRole {
    pub const ALL: [SandboxRole; 4] = [SandboxRole::Exec, SandboxRole::Relay, SandboxRole::Check, SandboxRole::EngineRemove];

    pub fn name(self) -> &'static str {
        match self {
            SandboxRole::Exec => "sandbox-exec",
            SandboxRole::Relay => "sandbox-relay",
            SandboxRole::Check => "sandbox-check",
            SandboxRole::EngineRemove => "sandbox-engine-remove",
        }
    }

    pub fn from_name(word: &str) -> Option<SandboxRole> {
        SandboxRole::ALL.into_iter().find(|r| r.name() == word)
    }

    /// (required, optional) flags; each takes exactly one non-empty value.
    pub fn flags(self) -> (&'static [&'static str], &'static [&'static str]) {
        match self {
            SandboxRole::Exec | SandboxRole::Relay => (&["--spec"], &[]),
            SandboxRole::Check => (&[], &["--out"]),
            SandboxRole::EngineRemove => (&["--engine", "--confirm"], &[]),
        }
    }

    pub fn usage(self) -> String {
        let (required, optional) = self.flags();
        let mut line = format!("usage: {}", self.name());
        for flag in required {
            line.push_str(&format!(" {flag} <value>"));
        }
        for flag in optional {
            line.push_str(&format!(" [{flag} <value>]"));
        }
        line
    }
}

/// A parsed sandbox call: its role and its flags with their values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxCall {
    pub role: SandboxRole,
    pub flags: Vec<(String, String)>,
}

impl SandboxCall {
    pub fn get(&self, flag: &str) -> Option<&str> {
        self.flags.iter().find(|(f, _)| f == flag).map(|(_, v)| v.as_str())
    }
}

/// The entry `cli-link` attaches per role; its return is the process's exit code.
pub type SandboxHandler = fn(&SandboxCall) -> u8;

/// Read `args` (the role first). Err is the message to print, usage included.
pub fn parse_sandbox(args: &[String]) -> Result<SandboxCall, String> {
    let word = args.first().map_or("", String::as_str);
    let Some(role) = SandboxRole::from_name(word) else {
        let known: Vec<&str> = SandboxRole::ALL.iter().map(|r| r.name()).collect();
        return Err(format!("unknown sandbox command `{word}`; known: {}", known.join(", ")));
    };
    let (required, optional) = role.flags();
    let mut flags: Vec<(String, String)> = Vec::new();
    let mut rest = args[1..].iter();
    while let Some(flag) = rest.next() {
        if !required.contains(&flag.as_str()) && !optional.contains(&flag.as_str()) {
            return Err(format!("{}: unknown option `{flag}`\n{}", role.name(), role.usage()));
        }
        if flags.iter().any(|(f, _)| f == flag) {
            return Err(format!("{}: `{flag}` given twice\n{}", role.name(), role.usage()));
        }
        match rest.next() {
            Some(value) if !value.is_empty() && !value.starts_with("--") => flags.push((flag.clone(), value.clone())),
            _ => return Err(format!("{}: `{flag}` needs a value\n{}", role.name(), role.usage())),
        }
    }
    if let Some(missing) = required.iter().find(|r| !flags.iter().any(|(f, _)| f == *r)) {
        return Err(format!("{}: missing `{missing}`\n{}", role.name(), role.usage()));
    }
    Ok(SandboxCall { role, flags })
}

/// The handler each role runs in this build. ponytail: none attached yet; `cli-link` fills
/// these in, so every well-formed call answers [`EXIT_UNAVAILABLE`] until then.
pub fn sandbox_handler(_role: SandboxRole) -> Option<SandboxHandler> {
    None
}

/// Parse and run one sandbox call with `handler`'s table; returns the exit code.
pub fn dispatch_sandbox(args: &[String], handler: impl Fn(SandboxRole) -> Option<SandboxHandler>) -> u8 {
    let call = match parse_sandbox(args) {
        Ok(call) => call,
        Err(message) => {
            eprintln!("{message}");
            return EXIT_USAGE;
        }
    };
    match handler(call.role) {
        Some(run) => run(&call),
        None => {
            eprintln!("{}: not available in this build", call.role.name());
            EXIT_UNAVAILABLE
        }
    }
}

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
    if first.is_some_and(|w| w.starts_with(SANDBOX_PREFIX)) {
        return ExitCode::from(dispatch_sandbox(&args, sandbox_handler));
    }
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

    fn words(list: &[&str]) -> Vec<String> {
        list.iter().map(|w| w.to_string()).collect()
    }

    fn ok_handler(_: &SandboxCall) -> u8 {
        7
    }

    #[test]
    fn every_sandbox_role_is_a_backend_command() {
        for role in SandboxRole::ALL {
            assert!(is_command(role.name()));
            assert_eq!(SandboxRole::from_name(role.name()), Some(role));
        }
        assert!(is_command("sandbox-nope"), "unknown sandbox words still go to the backend, to be refused");
        assert!(is_command("mcp") && !is_command("C:/a.verse") && !is_command(""));
    }

    #[test]
    fn well_formed_calls_parse_their_flags() {
        let call = parse_sandbox(&words(&["sandbox-exec", "--spec", "C:/a b/run.json"])).unwrap();
        assert_eq!((call.role, call.get("--spec")), (SandboxRole::Exec, Some("C:/a b/run.json")));
        assert_eq!(parse_sandbox(&words(&["sandbox-check"])).unwrap().flags, vec![]);
        let remove = parse_sandbox(&words(&["sandbox-engine-remove", "--confirm", "t", "--engine", "podman"])).unwrap();
        assert_eq!((remove.get("--engine"), remove.get("--confirm")), (Some("podman"), Some("t")));
    }

    #[test]
    fn missing_arguments_answer_usage() {
        let err = parse_sandbox(&words(&["sandbox-exec"])).unwrap_err();
        assert!(err.contains("missing `--spec`") && err.contains("usage: sandbox-exec --spec <value>"), "{err}");
        assert!(parse_sandbox(&words(&["sandbox-relay", "--spec"])).unwrap_err().contains("needs a value"));
        assert!(parse_sandbox(&words(&["sandbox-relay", "--spec", ""])).unwrap_err().contains("needs a value"));
        assert!(parse_sandbox(&words(&["sandbox-engine-remove", "--engine", "x"])).unwrap_err().contains("missing `--confirm`"));
        assert_eq!(dispatch_sandbox(&words(&["sandbox-exec"]), |_| Some(ok_handler as SandboxHandler)), EXIT_USAGE, "no handler runs on a bad call");
    }

    #[test]
    fn invalid_options_and_unknown_commands_are_refused() {
        assert!(parse_sandbox(&words(&["sandbox-exec", "--spec", "a", "--net", "x"])).unwrap_err().contains("unknown option `--net`"));
        assert!(parse_sandbox(&words(&["sandbox-exec", "--spec=a"])).unwrap_err().contains("unknown option"));
        assert!(parse_sandbox(&words(&["sandbox-exec", "--spec", "a", "--spec", "b"])).unwrap_err().contains("given twice"));
        assert!(parse_sandbox(&words(&["sandbox-exec", "--spec", "--out"])).unwrap_err().contains("needs a value"));
        assert!(parse_sandbox(&words(&["sandbox-check", "stray"])).unwrap_err().contains("unknown option `stray`"));
        assert!(parse_sandbox(&words(&["sandbox-nope"])).unwrap_err().contains("unknown sandbox command `sandbox-nope`"));
        assert_eq!(dispatch_sandbox(&words(&["sandbox-nope"]), |_| Some(ok_handler as SandboxHandler)), EXIT_USAGE);
    }

    #[test]
    fn absent_handlers_answer_unavailable_and_attached_ones_run() {
        for role in SandboxRole::ALL {
            assert!(sandbox_handler(role).is_none(), "inert until cli-link");
        }
        assert_eq!(dispatch_sandbox(&words(&["sandbox-check"]), sandbox_handler), EXIT_UNAVAILABLE);
        assert_eq!(dispatch_sandbox(&words(&["sandbox-check"]), |_| Some(ok_handler as SandboxHandler)), 7);
        assert_eq!(dispatch_sandbox(&words(&["sandbox-check"]), |r| (r != SandboxRole::Check).then_some(ok_handler as SandboxHandler)), EXIT_UNAVAILABLE);
    }
}
