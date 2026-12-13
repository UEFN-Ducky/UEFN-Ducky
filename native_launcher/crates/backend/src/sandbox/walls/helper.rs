//! The `sandbox-exec` helper (S2.3): a copy of Ducky in front of the real command, so
//! terminals (ConPTY), app pipes and Job Objects keep a normal child process. It asks MXC
//! to start `<program> <args…>` inside the rules carried in [`POLICY_ENV`], with its own
//! stdin, stdout and stderr, waits, and exits with the walled program's code.
//!
//! `Ducky-Backend sandbox-exec -- <program> <args…>`; `cli::run` hands it everything after
//! the word, before any tokio runtime or data-folder access.
//!
//! Exit codes: the walled program's own; [`EXIT_WALLS`] when MXC can't start or wait on it
//! (`sandbox walls: <why>` on stderr); [`EXIT_POLICY`] for missing or broken rules;
//! [`EXIT_USAGE`] for a bad call; [`EXIT_STOPPED`] when console close, logoff, shutdown,
//! SIGTERM or SIGHUP stopped it. Ctrl+C and Ctrl+Break are swallowed here: the walled
//! program gets them from the console itself ([`ctrl_action`]).

use super::environment::clean_env;
use super::handles::only_stdio;
use super::policy::{from_json, request, TELEMETRY_OFF};
use super::wrapper::{CWD_ENV, POLICY_ENV};
use super::{CommandSpec, Os, Policy};
use mxc_sdk::v1::{spawn_with_extended_options, SpawnExtendedOptions, SpawnStdio, WaitResult};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

pub const EXIT_WALLS: u8 = 125;
pub const EXIT_POLICY: u8 = 126;
pub const EXIT_USAGE: u8 = 127;
pub const EXIT_STOPPED: u8 = 130;

const USAGE: &str = "usage: sandbox-exec -- <program> [args…]";

/// Set by console close, logoff, shutdown, SIGTERM or SIGHUP: stop the walled program, then exit.
static STOP: AtomicBool = AtomicBool::new(false);

/// What the helper does on a console control event or signal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CtrlAction {
    /// Ctrl+C / Ctrl+Break (SIGINT): the walled program gets it from the console; the helper stays.
    Swallow,
    KillAndExit,
}

/// Windows console events: CTRL_C 0, CTRL_BREAK 1, CLOSE 2, LOGOFF 5, SHUTDOWN 6.
fn ctrl_action(event: u32) -> CtrlAction {
    match event {
        0 | 1 => CtrlAction::Swallow,
        _ => CtrlAction::KillAndExit,
    }
}

/// Unix signals: SIGINT (2) as Ctrl+C, the rest (SIGHUP 1, SIGTERM 15) stop the run.
#[cfg(unix)]
fn signal_action(sig: i32) -> CtrlAction {
    if sig == 2 {
        CtrlAction::Swallow
    } else {
        CtrlAction::KillAndExit
    }
}

/// Run one walled command; `args` is everything after `sandbox-exec`. Returns the exit code.
pub fn exec_main(args: &[String]) -> u8 {
    // First: nothing Ducky left inheritable may pass into the walls (S2.10).
    only_stdio();
    exec(args)
}

/// [`exec_main`] after the handle sweep (tests call this: the sweep would race other
/// tests' child pipes).
fn exec(args: &[String]) -> u8 {
    let (program, rest) = match parse(args) {
        Ok(found) => found,
        Err(why) => return fail(EXIT_USAGE, &why),
    };
    // Read and remove the rules, so not even MXC's own children see them.
    let policy = match take_policy(std::env::var(POLICY_ENV).ok()) {
        Ok(policy) => policy,
        Err(why) => return fail(EXIT_POLICY, &why),
    };
    std::env::remove_var(POLICY_ENV);
    let Some(os) = Os::host() else {
        return fail(EXIT_WALLS, "sandbox walls: Ducky has no sandbox walls for this operating system");
    };
    // On Windows letters the wrapper names the folder on the sandbox's letter (S1.18).
    let cwd = std::env::var_os(CWD_ENV).filter(|v| !v.is_empty()).map(PathBuf::from).or_else(|| std::env::current_dir().ok()).unwrap_or_else(|| PathBuf::from("."));
    std::env::remove_var(CWD_ENV);
    let cmd = command(program, rest, cwd, std::env::vars(), &policy);
    #[cfg(target_os = "linux")]
    bundled_bwrap_first();
    match run(os, &policy, cmd) {
        Ok(code) => code,
        Err(why) => fail(EXIT_WALLS, &format!("sandbox walls: {why}")),
    }
}

fn fail(code: u8, why: &str) -> u8 {
    eprintln!("{why}");
    code
}

/// `-- <program> [args…]` → the program and its arguments.
fn parse(args: &[String]) -> Result<(PathBuf, Vec<String>), String> {
    match args {
        [dash, program, rest @ ..] if dash == "--" && !program.is_empty() => {
            Ok((PathBuf::from(program), rest.to_vec()))
        }
        [dash, ..] if dash == "--" => Err(format!("sandbox-exec: no program to start\n{USAGE}")),
        _ => Err(format!("sandbox-exec: the program goes after `--`\n{USAGE}")),
    }
}

/// The rules from [`POLICY_ENV`]'s value: refused when missing, unreadable or of another version.
fn take_policy(value: Option<String>) -> Result<Policy, String> {
    let json = value.filter(|v| !v.is_empty()).ok_or_else(|| format!("sandbox-exec: {POLICY_ENV} is not set"))?;
    from_json(&json).map_err(|why| format!("sandbox-exec: {why}"))
}

/// What MXC starts: the inherited environment without secrets (S2.7), never the rules or the
/// helper's folder variable.
fn command(
    program: PathBuf,
    args: Vec<String>,
    cwd: PathBuf,
    env: impl IntoIterator<Item = (String, String)>,
    policy: &Policy,
) -> CommandSpec {
    let env = clean_env(env, &policy.env_keep)
        .into_iter()
        .filter(|(name, _)| !name.eq_ignore_ascii_case(POLICY_ENV) && !name.eq_ignore_ascii_case(CWD_ENV))
        .collect();
    CommandSpec { program, args, cwd, env }
}

/// Start `cmd` in the walls with this process's stdio, write the pid file, wait.
fn run(os: Os, policy: &Policy, cmd: CommandSpec) -> Result<u8, String> {
    // Windows: `request` sets `Containment::ProcessContainer` (spike-mxc-pty).
    let req = request(os, policy, &cmd)?;
    // Before the spawn: an early Ctrl+C must not end the helper.
    on_stop_signals();
    let mut child = spawn_with_extended_options(req, spawn_options()).map_err(|e| e.to_string())?;
    if let Some(path) = &policy.pidfile {
        if let Err(e) = write_pidfile(path, child.id()) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("can't write the pid file {}: {e}", path.display()));
        }
    }
    // ponytail: 25 ms polling instead of a blocking wait, so a stop signal is seen.
    loop {
        if STOP.load(Ordering::SeqCst) {
            let _ = child.kill();
            let _ = child.wait();
            return Ok(EXIT_STOPPED);
        }
        match child.try_wait() {
            Ok(Some(code)) => return Ok(exit_code(code)),
            Ok(None) => std::thread::sleep(Duration::from_millis(25)),
            Err(_) => {
                return match child.wait().map_err(|e| e.to_string())? {
                    WaitResult::Exited(code) => Ok(exit_code(code)),
                    _ => Err("the walled program timed out".into()),
                }
            }
        }
    }
}

/// The one way this helper calls MXC: its own stdio, telemetry off.
fn spawn_options() -> SpawnExtendedOptions {
    let mut options = SpawnExtendedOptions::default();
    options.telemetry = Some(TELEMETRY_OFF);
    options.stdio = SpawnStdio::Inherit;
    options
}

/// The walled program's code as this process's (low byte; a Unix signal death, -1, is 255).
fn exit_code(code: i32) -> u8 {
    (code & 0xff) as u8
}

/// `{"pid": <walled pid>}`: the stop path on macOS and Linux.
fn write_pidfile(path: &Path, pid: u32) -> std::io::Result<()> {
    std::fs::write(path, serde_json::json!({ "pid": pid }).to_string())
}

/// The AppImage's pinned `bwrap` first on the PATH MXC sees, when the PC has none (S5.3).
#[cfg(target_os = "linux")]
fn bundled_bwrap_first() {
    use super::bwrap::{bundled, bwrap_dir, on_path, path_first};
    let path = std::env::var_os("PATH");
    if let Some(dir) = bundled().and_then(|b| bwrap_dir(on_path(path.as_deref()), &b)) {
        std::env::set_var("PATH", path_first(&dir, path.as_deref()));
    }
}

#[cfg(unix)]
fn on_stop_signals() {
    use std::os::raw::c_int;
    unsafe extern "C" {
        fn signal(sig: c_int, handler: usize) -> usize;
    }
    // A real handler, never SIG_IGN: an ignored signal stays ignored in the walled program.
    extern "C" fn stop(sig: c_int) {
        if signal_action(sig) == CtrlAction::KillAndExit {
            STOP.store(true, Ordering::SeqCst);
        }
    }
    // SIGHUP, SIGINT, SIGTERM: the same numbers on Linux and macOS.
    for sig in [1, 2, 15] {
        unsafe { signal(sig, stop as extern "C" fn(c_int) as usize) };
    }
}

#[cfg(windows)]
fn on_stop_signals() {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetConsoleCtrlHandler(handler: Option<extern "system" fn(u32) -> i32>, add: i32) -> i32;
    }
    extern "system" fn stop(event: u32) -> i32 {
        if ctrl_action(event) == CtrlAction::KillAndExit {
            STOP.store(true, Ordering::SeqCst);
            // Close, logoff, shutdown end the process when this returns: hold it while the
            // main thread kills the walled program and exits (Windows allows about 5 s).
            std::thread::sleep(Duration::from_secs(5));
        }
        1
    }
    // A real handler, never the NULL form: children inherit that and would ignore Ctrl+C.
    unsafe { SetConsoleCtrlHandler(Some(stop), 1) };
}

#[cfg(test)]
mod tests {
    use super::super::fixtures::policy;
    use super::*;

    fn words(w: &[&str]) -> Vec<String> {
        w.iter().map(|s| s.to_string()).collect()
    }

    fn rules() -> Policy {
        let mut policy = policy();
        policy.env_keep = vec![POLICY_ENV.to_string(), "API_TOKEN".into()];
        policy
    }

    #[test]
    fn needs_its_double_dash() {
        assert!(parse(&words(&["cmd.exe", "/c", "dir"])).unwrap_err().contains("after `--`"));
        assert_eq!(exec(&words(&["cmd.exe"])), EXIT_USAGE);
        let (program, args) = parse(&words(&["--", "git", "--", "status"])).unwrap();
        assert_eq!((program, args), (PathBuf::from("git"), words(&["--", "status"])));
    }

    #[test]
    fn no_program_is_usage_127() {
        assert!(parse(&words(&["--"])).unwrap_err().contains("no program"));
        assert!(parse(&words(&["--", ""])).is_err());
        assert!(parse(&[]).is_err());
        assert_eq!(exec(&words(&["--"])), 127);
        assert_eq!(exec(&[]), 127);
    }

    #[test]
    fn a_broken_policy_exits_126() {
        assert!(take_policy(None).unwrap_err().contains(POLICY_ENV));
        assert!(take_policy(Some(String::new())).is_err());
        assert!(take_policy(Some("{not json".into())).is_err());
        let mut newer = serde_json::to_value(policy()).unwrap();
        newer["v"] = 99.into();
        assert!(take_policy(Some(newer.to_string())).unwrap_err().contains("not supported"));
        let mut extra = serde_json::to_value(policy()).unwrap();
        extra["surprise"] = true.into();
        assert!(take_policy(Some(extra.to_string())).is_err(), "unknown fields never half-apply");
        assert_eq!(take_policy(Some(serde_json::to_string(&policy()).unwrap())).unwrap(), policy());
        // No rules in this test process's environment: refused before anything starts.
        if std::env::var_os(POLICY_ENV).is_none() {
            assert_eq!(exec(&words(&["--", "x"])), EXIT_POLICY);
        }
    }

    #[test]
    fn the_rules_never_reach_the_walled_environment() {
        let env = vec![
            (POLICY_ENV.to_string(), "{}".to_string()),
            ("ducky_walls_policy".to_string(), "{}".to_string()),
            (CWD_ENV.to_string(), r"S:\work".to_string()),
            ("API_TOKEN".to_string(), "kept".to_string()),
            ("GITHUB_TOKEN".to_string(), "secret".to_string()),
            ("PATH".to_string(), "/bin".to_string()),
        ];
        let cmd = command("p".into(), words(&["a"]), "/w".into(), env, &rules());
        let names: Vec<&str> = cmd.env.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(names, ["API_TOKEN", "PATH"], "rules and unkept secrets are dropped, even when named in env_keep");
        assert_eq!((cmd.program, cmd.args, cmd.cwd), (PathBuf::from("p"), words(&["a"]), PathBuf::from("/w")));
    }

    #[test]
    fn the_pid_file_holds_the_walled_pid() {
        let dir = std::env::temp_dir().join(format!("ducky-pidfile-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("run.pid.json");
        write_pidfile(&path, 4242).unwrap();
        let read: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(read, serde_json::json!({ "pid": 4242 }));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn every_mxc_call_passes_telemetry_off() {
        let options = spawn_options();
        assert_eq!(options.telemetry, Some(TELEMETRY_OFF));
        assert_eq!(options.stdio, SpawnStdio::Inherit, "the terminal's stdio, never pipes");
        let cmd = command("p".into(), vec![], "/w".into(), Vec::new(), &policy());
        let req = request(Os::Windows, &policy(), &cmd).unwrap();
        assert!(matches!(req.containment, mxc_sdk::v1::Containment::ProcessContainer(_)));
    }

    #[test]
    fn ctrl_c_is_swallowed_and_close_kills() {
        assert_eq!(ctrl_action(0), CtrlAction::Swallow, "Ctrl+C");
        assert_eq!(ctrl_action(1), CtrlAction::Swallow, "Ctrl+Break");
        for event in [2, 5, 6] {
            assert_eq!(ctrl_action(event), CtrlAction::KillAndExit, "event {event}");
        }
        #[cfg(unix)]
        {
            assert_eq!(signal_action(2), CtrlAction::Swallow);
            assert_eq!(signal_action(15), CtrlAction::KillAndExit);
            assert_eq!(signal_action(1), CtrlAction::KillAndExit);
        }
    }

    #[test]
    fn the_walled_code_is_the_exit_code() {
        assert_eq!([exit_code(0), exit_code(3), exit_code(-1), exit_code(256 + 7)], [0, 3, 255, 7]);
    }
}
