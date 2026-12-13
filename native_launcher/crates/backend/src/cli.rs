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
//! The walled sandbox's own commands ([`SandboxRole`]), routed before any app start, tokio
//! runtime or data-folder access:
//! - `sandbox-exec -- <program> [args…]`: the helper that starts one walled command
//!   (`sandbox::walls::helper`); the words after `--` pass through untouched.
//! - `sandbox-relay --spec <relay.json>`: a walled run's network relay.
//! - `sandbox-check [--full] [--cluster] [--mode quick|full|cluster] [--out <report.json>]`:
//!   this PC's sandbox, line by line (`sandbox::check`).
//! - `--remove-sandbox-vm`: the uninstallers remove Ducky's sandbox VM (`sandbox::vm::uninstall`,
//!   which refuses while work runs or saved data has no recovery copy).
//!
//! A bad call prints its usage and exits [`EXIT_USAGE`]; a role this build has no handler
//! for exits [`EXIT_UNAVAILABLE`]. No window, no server either way.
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
pub const COMMANDS: [&str; 8] = ["mcp", "bridge", "migrate", "--browser-relock", "--update-probe", "--verify-panel", "--ensure-panel", REMOVE_SANDBOX_VM];

/// Every `sandbox-*` first word belongs to the backend, unknown ones too (they are refused
/// there with usage, never taken for a launch).
pub const SANDBOX_PREFIX: &str = "sandbox-";

/// The uninstallers' word (AppRun, the Windows uninstaller).
pub const REMOVE_SANDBOX_VM: &str = "--remove-sandbox-vm";

/// Whether `word`, argv's first, is a backend command rather than a launch.
pub fn is_command(word: &str) -> bool {
    COMMANDS.contains(&word) || word.starts_with(SANDBOX_PREFIX)
}

/// Whether `word` goes to [`dispatch_sandbox`].
fn is_sandbox_word(word: &str) -> bool {
    word.starts_with(SANDBOX_PREFIX) || word == REMOVE_SANDBOX_VM
}

/// A malformed sandbox call: unknown role, missing, repeated or unknown flag (`EX_USAGE`).
pub const EXIT_USAGE: u8 = 64;
/// A well-formed sandbox call this build has no handler for (`EX_UNAVAILABLE`).
pub const EXIT_UNAVAILABLE: u8 = 69;

/// The walled sandbox's backend roles.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SandboxRole {
    /// `sandbox-exec -- <program> [args…]`: start one walled command.
    Exec,
    /// `sandbox-relay --spec <relay.json>`: the network relay for a walled run.
    Relay,
    /// `sandbox-check [--full] [--cluster] [--mode …] [--out <report.json>]`.
    Check,
    /// `--remove-sandbox-vm`: remove Ducky's sandbox VM.
    RemoveVm,
}

/// What a role accepts after its word.
pub struct Shape {
    /// Flags that must be there, each with one value.
    pub required: &'static [&'static str],
    /// Flags that may be there, each with one value.
    pub optional: &'static [&'static str],
    /// Flags with no value.
    pub switches: &'static [&'static str],
    /// `-- <program> [args…]` instead of flags.
    pub program: bool,
}

impl SandboxRole {
    pub const ALL: [SandboxRole; 4] = [SandboxRole::Exec, SandboxRole::Relay, SandboxRole::Check, SandboxRole::RemoveVm];

    pub fn name(self) -> &'static str {
        match self {
            SandboxRole::Exec => "sandbox-exec",
            SandboxRole::Relay => "sandbox-relay",
            SandboxRole::Check => "sandbox-check",
            SandboxRole::RemoveVm => REMOVE_SANDBOX_VM,
        }
    }

    pub fn from_name(word: &str) -> Option<SandboxRole> {
        SandboxRole::ALL.into_iter().find(|r| r.name() == word)
    }

    pub fn shape(self) -> Shape {
        let none: &'static [&'static str] = &[];
        match self {
            SandboxRole::Exec => Shape { required: none, optional: none, switches: none, program: true },
            SandboxRole::Relay => Shape { required: &["--spec"], optional: none, switches: none, program: false },
            SandboxRole::Check => Shape { required: none, optional: &["--mode", "--out"], switches: &["--full", "--cluster"], program: false },
            SandboxRole::RemoveVm => Shape { required: none, optional: none, switches: none, program: false },
        }
    }

    pub fn usage(self) -> String {
        let shape = self.shape();
        let mut line = format!("usage: {}", self.name());
        if shape.program {
            line.push_str(" -- <program> [args…]");
        }
        for flag in shape.required {
            line.push_str(&format!(" {flag} <value>"));
        }
        for flag in shape.switches {
            line.push_str(&format!(" [{flag}]"));
        }
        for flag in shape.optional {
            line.push_str(&format!(" [{flag} <value>]"));
        }
        line
    }
}

/// `--mode`'s words (`sandbox::check::Mode`).
const CHECK_MODES: [&str; 3] = ["quick", "full", "cluster"];

/// A parsed sandbox call: its role, its flags (a switch's value is empty) and, for
/// `sandbox-exec`, the program and its arguments exactly as given.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxCall {
    pub role: SandboxRole,
    pub flags: Vec<(String, String)>,
    pub program: Vec<String>,
}

impl SandboxCall {
    pub fn get(&self, flag: &str) -> Option<&str> {
        self.flags.iter().find(|(f, _)| f == flag).map(|(_, v)| v.as_str())
    }
}

/// One role's entry; its return is the process's exit code.
pub type SandboxHandler = fn(&SandboxCall) -> u8;

/// Read `args` (the role first). Err is the message to print, usage included.
pub fn parse_sandbox(args: &[String]) -> Result<SandboxCall, String> {
    let word = args.first().map_or("", String::as_str);
    let Some(role) = SandboxRole::from_name(word) else {
        let known: Vec<&str> = SandboxRole::ALL.iter().map(|r| r.name()).collect();
        return Err(format!("unknown sandbox command `{word}`; known: {}", known.join(", ")));
    };
    let bad = |why: String| -> Result<SandboxCall, String> { Err(format!("{}: {why}\n{}", role.name(), role.usage())) };
    let shape = role.shape();
    if shape.program {
        return match &args[1..] {
            [dash, program @ ..] if dash == "--" && !program.is_empty() && !program[0].is_empty() => {
                Ok(SandboxCall { role, flags: Vec::new(), program: program.to_vec() })
            }
            [dash, ..] if dash == "--" => bad("no program to start".into()),
            _ => bad("the program goes after `--`".into()),
        };
    }
    let mut flags: Vec<(String, String)> = Vec::new();
    let mut rest = args[1..].iter();
    while let Some(flag) = rest.next() {
        let switch = shape.switches.contains(&flag.as_str());
        if !switch && !shape.required.contains(&flag.as_str()) && !shape.optional.contains(&flag.as_str()) {
            return bad(format!("unknown option `{flag}`"));
        }
        if flags.iter().any(|(f, _)| f == flag) {
            return bad(format!("`{flag}` given twice"));
        }
        if switch {
            flags.push((flag.clone(), String::new()));
            continue;
        }
        match rest.next() {
            Some(value) if !value.is_empty() && !value.starts_with("--") => flags.push((flag.clone(), value.clone())),
            _ => return bad(format!("`{flag}` needs a value")),
        }
    }
    if let Some(missing) = shape.required.iter().find(|r| !flags.iter().any(|(f, _)| f == *r)) {
        return bad(format!("missing `{missing}`"));
    }
    let call = SandboxCall { role, flags, program: Vec::new() };
    if let Some(mode) = call.get("--mode").filter(|m| !CHECK_MODES.contains(m)) {
        return bad(format!("`--mode {mode}` is not one of {}", CHECK_MODES.join(", ")));
    }
    Ok(call)
}

/// `sandbox-exec`: the helper's own argv, `--` and the program's words untouched.
pub fn helper_args(call: &SandboxCall) -> Vec<String> {
    let mut args = vec!["--".to_string()];
    args.extend(call.program.iter().cloned());
    args
}

fn exec(call: &SandboxCall) -> u8 {
    crate::sandbox::walls::helper::exec_main(&helper_args(call))
}

/// The handler each role runs in this build.
/// ponytail: three roles answer [`EXIT_UNAVAILABLE`] until their owners land an entry:
/// - `Check`: `sandbox::check::handle`, once `sandbox/mod.rs` declares `pub mod check;`.
/// - `RemoveVm`: a `sandbox::vm::uninstall` entry that reads this PC's `Where` and `Blockers`
///   (its refusal is the authorization check), once `vm.rs` declares `pub mod uninstall;`.
/// - `Relay`: `sandbox::relay` keeps its forwards inside the app and picks the way from the
///   recorded network outcome (`relay::way`); no process entry exists for this word.
pub fn sandbox_handler(role: SandboxRole) -> Option<SandboxHandler> {
    match role {
        SandboxRole::Exec => Some(exec),
        SandboxRole::Relay | SandboxRole::Check | SandboxRole::RemoveVm => None,
    }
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
    if first.is_some_and(is_sandbox_word) {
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
    fn the_remove_word_is_a_command() {
        assert!(is_command(REMOVE_SANDBOX_VM) && is_sandbox_word(REMOVE_SANDBOX_VM));
        assert_eq!(parse_sandbox(&words(&[REMOVE_SANDBOX_VM])).unwrap().role, SandboxRole::RemoveVm);
        assert!(!is_sandbox_word("mcp") && !is_sandbox_word("--browser-relock"), "other commands keep their own routes");
    }

    #[test]
    fn exec_passes_the_program_through_untouched() {
        let call = parse_sandbox(&words(&["sandbox-exec", "--", "C:/a b/py.exe", "-c", "print(\"x y\")", "", "--spec", "--"])).unwrap();
        assert_eq!(call.role, SandboxRole::Exec);
        assert_eq!(call.program, words(&["C:/a b/py.exe", "-c", "print(\"x y\")", "", "--spec", "--"]), "quotes, spaces, empty words and dashes kept");
        assert_eq!(helper_args(&call), words(&["--", "C:/a b/py.exe", "-c", "print(\"x y\")", "", "--spec", "--"]));
        // The walls' wrapper starts `sandbox-exec -- <argv>`: what it built comes back as is.
        assert_eq!(helper_args(&parse_sandbox(&words(&["sandbox-exec", "--", "git", "status"])).unwrap()), words(&["--", "git", "status"]));
    }

    #[test]
    fn check_takes_its_switches_mode_and_report() {
        let call = parse_sandbox(&words(&["sandbox-check", "--full", "--out", "C:/r.json", "--cluster"])).unwrap();
        assert_eq!(call.flags, vec![(String::from("--full"), String::new()), (String::from("--out"), String::from("C:/r.json")), (String::from("--cluster"), String::new())]);
        assert_eq!(parse_sandbox(&words(&["sandbox-check", "--mode", "cluster"])).unwrap().get("--mode"), Some("cluster"));
        assert_eq!(parse_sandbox(&words(&["sandbox-check"])).unwrap().flags, vec![]);
        assert_eq!(parse_sandbox(&words(&["sandbox-relay", "--spec", "r.json"])).unwrap().get("--spec"), Some("r.json"));
    }

    #[test]
    fn missing_arguments_answer_usage() {
        let err = parse_sandbox(&words(&["sandbox-exec"])).unwrap_err();
        assert!(err.contains("the program goes after `--`") && err.contains("usage: sandbox-exec -- <program> [args…]"), "{err}");
        assert!(parse_sandbox(&words(&["sandbox-exec", "--"])).unwrap_err().contains("no program to start"));
        assert!(parse_sandbox(&words(&["sandbox-exec", "--", ""])).unwrap_err().contains("no program to start"));
        assert!(parse_sandbox(&words(&["sandbox-relay"])).unwrap_err().contains("missing `--spec`"));
        assert!(parse_sandbox(&words(&["sandbox-relay", "--spec"])).unwrap_err().contains("needs a value"));
        assert!(parse_sandbox(&words(&["sandbox-relay", "--spec", ""])).unwrap_err().contains("needs a value"));
        assert!(parse_sandbox(&words(&["sandbox-check", "--out"])).unwrap_err().contains("needs a value"));
        assert_eq!(dispatch_sandbox(&words(&["sandbox-exec"]), |_| Some(ok_handler as SandboxHandler)), EXIT_USAGE, "no handler runs on a bad call");
    }

    #[test]
    fn malformed_argv_and_unknown_commands_are_refused() {
        assert!(parse_sandbox(&words(&["sandbox-exec", "git", "status"])).unwrap_err().contains("the program goes after `--`"));
        assert!(parse_sandbox(&words(&["sandbox-exec", "--spec", "run.json"])).unwrap_err().contains("the program goes after `--`"), "the old --spec shape");
        assert!(parse_sandbox(&words(&["sandbox-relay", "--spec", "a", "--net", "x"])).unwrap_err().contains("unknown option `--net`"));
        assert!(parse_sandbox(&words(&["sandbox-relay", "--spec=a"])).unwrap_err().contains("unknown option"));
        assert!(parse_sandbox(&words(&["sandbox-relay", "--spec", "a", "--spec", "b"])).unwrap_err().contains("given twice"));
        assert!(parse_sandbox(&words(&["sandbox-check", "--full", "--full"])).unwrap_err().contains("given twice"));
        assert!(parse_sandbox(&words(&["sandbox-check", "--out", "--full"])).unwrap_err().contains("needs a value"));
        assert!(parse_sandbox(&words(&["sandbox-check", "--mode", "deep"])).unwrap_err().contains("`--mode deep` is not one of quick, full, cluster"));
        assert!(parse_sandbox(&words(&["sandbox-check", "stray"])).unwrap_err().contains("unknown option `stray`"));
        assert!(parse_sandbox(&words(&[REMOVE_SANDBOX_VM, "--yes"])).unwrap_err().contains("unknown option `--yes`"));
        assert!(parse_sandbox(&words(&["sandbox-nope"])).unwrap_err().contains("unknown sandbox command `sandbox-nope`"));
        assert!(parse_sandbox(&words(&["sandbox-engine-remove"])).unwrap_err().contains("unknown sandbox command"));
        assert_eq!(dispatch_sandbox(&words(&["sandbox-nope"]), |_| Some(ok_handler as SandboxHandler)), EXIT_USAGE);
    }

    #[test]
    fn each_role_dispatches_to_its_handler_or_answers_unavailable() {
        assert!(sandbox_handler(SandboxRole::Exec).is_some(), "the helper is attached");
        // Unsupported relay and the roles whose entries aren't compiled yet: no handler, exit 69.
        for role in [SandboxRole::Relay, SandboxRole::Check, SandboxRole::RemoveVm] {
            assert!(sandbox_handler(role).is_none(), "{role:?}");
        }
        assert_eq!(dispatch_sandbox(&words(&["sandbox-relay", "--spec", "r.json"]), sandbox_handler), EXIT_UNAVAILABLE);
        assert_eq!(dispatch_sandbox(&words(&["sandbox-check"]), sandbox_handler), EXIT_UNAVAILABLE);
        assert_eq!(dispatch_sandbox(&words(&[REMOVE_SANDBOX_VM]), sandbox_handler), EXIT_UNAVAILABLE, "denied: nothing removed without its owner's checks");
        // The table picks per role.
        fn exec_seen(call: &SandboxCall) -> u8 {
            if call.role == SandboxRole::Exec && call.program == ["git"] { 3 } else { 99 }
        }
        let table = |r: SandboxRole| (r == SandboxRole::Exec).then_some(exec_seen as SandboxHandler);
        assert_eq!(dispatch_sandbox(&words(&["sandbox-exec", "--", "git"]), table), 3);
        assert_eq!(dispatch_sandbox(&words(&["sandbox-check"]), table), EXIT_UNAVAILABLE);
        assert_eq!(dispatch_sandbox(&words(&["sandbox-check"]), |_| Some(ok_handler as SandboxHandler)), 7);
    }
}
