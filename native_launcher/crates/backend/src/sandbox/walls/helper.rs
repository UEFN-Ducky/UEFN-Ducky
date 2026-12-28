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
//!
//! macOS runs it as two processes ([`front_main`]): Seatbelt has no job object and no PID
//! namespace, so a helper that is killed outright (its terminal closing) would leave the walled
//! program running. The first process only starts the second and waits; the second does the
//! work, and ends the whole run when the first is gone.

#![allow(clippy::disallowed_methods)] // sync code only (no async fn here): async callers wrap it in spawn_blocking

use super::environment::clean_env;
use super::handles::only_stdio;
use super::policy::{from_json, request, TELEMETRY_OFF};
use super::wrapper::{CWD_ENV, HELPER, POLICY_ENV};
use super::{CommandSpec, Os, Policy, REASSERT};
use mxc_sdk::v1::{spawn_with_extended_options, SpawnExtendedOptions, SpawnStdio, WaitResult};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

pub const EXIT_WALLS: u8 = 125;
pub const EXIT_POLICY: u8 = 126;
pub const EXIT_USAGE: u8 = 127;
pub const EXIT_STOPPED: u8 = 130;

const USAGE: &str = "usage: sandbox-exec -- <program> [args…]";

/// Carries one of [`REASSERT`]'s values to the helper (`DUCKY_WALLS_SET_TEMP`, …): Windows
/// rewrites the three names themselves in a walled child, never these.
pub const SET_PREFIX: &str = "DUCKY_WALLS_SET_";
/// Never handed to the copy inside the walls: the pid file is written from outside, so a walled
/// program can't name another process for Ducky to stop. Kept out of the real command too.
pub const PIDFILE_ENV: &str = "DUCKY_WALLS_PIDFILE";
/// `sandbox-exec --reset -- <program> [args…]`: the helper's second run, inside the walls.
pub const RESET: &str = "--reset";
/// The tools folder's drive letter, so the second run starts from the copy on it.
pub const TOOLS_ENV: &str = "DUCKY_WALLS_TOOLS";

/// Set by console close, logoff, shutdown, SIGTERM or SIGHUP: stop the walled program, then exit.
static STOP: AtomicBool = AtomicBool::new(false);

/// macOS: set by the helper's first process for its second, to the first one's pid. Read and
/// removed at once: the walled program never sees it.
pub const FRONT_ENV: &str = "DUCKY_WALLS_FRONT";
/// The first process's pid in the second (0: this is no second process).
static FRONT: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);
/// How long the second process has to end the run once asked, before it is killed.
#[cfg(unix)]
const KEEPER_GRACE: Duration = Duration::from_secs(10);

/// The process that started this one is gone: its children are handed to another parent.
#[cfg_attr(windows, allow(dead_code))]
fn parent_gone(started_by: i32, parent_now: i32) -> bool {
    parent_now != started_by
}

/// [`FRONT_ENV`]'s value as a pid; anything else is 1, which is never this process's parent
/// here, so a value somebody else set stops the run instead of switching the watch off.
fn front_pid(value: &str) -> i32 {
    value.trim().parse().ok().filter(|pid| *pid > 1).unwrap_or(1)
}

/// Whether the run must end now: a stop signal, or (macOS) the helper's first process is gone.
fn stopped() -> bool {
    STOP.load(Ordering::SeqCst) || front_gone()
}

#[cfg(unix)]
fn front_gone() -> bool {
    let front = FRONT.load(Ordering::SeqCst);
    front != 0 && parent_gone(front, unsafe { getppid() })
}

#[cfg(not(unix))]
fn front_gone() -> bool {
    false
}

#[cfg(unix)]
unsafe extern "C" {
    fn getppid() -> i32;
    fn kill(pid: i32, sig: i32) -> i32;
}

/// What the helper does on a console control event or signal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CtrlAction {
    /// Ctrl+C / Ctrl+Break (SIGINT): the walled program gets it from the console; the helper stays.
    Swallow,
    KillAndExit,
}

/// Windows console events: CTRL_C 0, CTRL_BREAK 1, CLOSE 2, LOGOFF 5, SHUTDOWN 6.
#[cfg_attr(not(windows), allow(dead_code))]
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
    no_error_boxes();
    // First: nothing Ducky left inheritable may pass into the walls (S2.10).
    if sweeps_first(args) {
        only_stdio();
    }
    match args.split_first() {
        Some((first, rest)) if first == RESET => reset_main(rest),
        #[cfg(unix)]
        _ if Os::host() == Some(Os::Mac) && std::env::var_os(FRONT_ENV).is_none() => front_main(args),
        _ => exec(args),
    }
}

/// Windows: no error box on the person's screen from this process or anything it starts (a
/// child inherits the error mode). Ducky itself runs with boxes on, and the walls end some
/// programs while they load: Edge's crash reporter put "msedge.exe - Application Error
/// (0xc0000142)" over the person's work (Dec 28 2026). The agent reads the exit status
/// instead ([`status_note`]).
fn no_error_boxes() {
    #[cfg(windows)]
    {
        #[link(name = "kernel32")]
        extern "system" {
            fn GetErrorMode() -> u32;
            fn SetErrorMode(mode: u32) -> u32;
        }
        // SAFETY: both only read or set this process's own flags.
        unsafe { SetErrorMode(GetErrorMode() | NO_BOXES) };
    }
}

/// SEM_FAILCRITICALERRORS (a program that can't start) | SEM_NOGPFAULTERRORBOX (one that crashes).
#[cfg(windows)]
const NO_BOXES: u32 = 0x0001 | 0x0002;

/// The handle sweep runs out here, never in the `--reset` copy: that one already runs inside
/// the walls, which hand it only stdio (MXC's handle list), and its sweep touched every value up
/// to 65536. Where the walls check handles strictly (Windows ARM64), the first value that was
/// no handle ended it with 0xC0000008 before it wrote a word.
fn sweeps_first(args: &[String]) -> bool {
    args.first().map(String::as_str) != Some(RESET)
}

/// macOS, the helper's first process: the one the terminal or the backend holds. It starts
/// this program again with the same call and [`FRONT_ENV`], and waits for it.
#[cfg(unix)]
fn front_main(args: &[String]) -> u8 {
    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(e) => return fail(EXIT_WALLS, &format!("sandbox walls: Ducky could not find its own program ({e}), so the run was not started.")),
    };
    let mut keeper = std::process::Command::new(exe);
    keeper.arg(HELPER).args(args).env(FRONT_ENV, std::process::id().to_string());
    on_stop_signals();
    let started_by = unsafe { getppid() };
    match front(keeper, || STOP.load(Ordering::SeqCst) || parent_gone(started_by, unsafe { getppid() }), KEEPER_GRACE) {
        Ok(code) => code,
        Err(why) => fail(EXIT_WALLS, &format!("sandbox walls: {why}")),
    }
}

/// Runs `keeper` (the helper's second process) with this process's stdio until it exits: its
/// code. Once `stop()` says so (a stop signal, or the process that started this one is gone)
/// the keeper is asked to end (SIGTERM: it ends the walled run through MXC, which also finds
/// the programs that left the run's process group), given `grace`, then killed.
#[cfg(unix)]
fn front(mut keeper: std::process::Command, stop: impl Fn() -> bool, grace: Duration) -> Result<u8, String> {
    let mut child = keeper.spawn().map_err(|e| format!("can't start the sandbox helper: {e}"))?;
    loop {
        if stop() {
            // Not reaped yet, so this pid is still the keeper's own.
            unsafe { kill(child.id() as i32, 15) };
            let until = std::time::Instant::now() + grace;
            while std::time::Instant::now() < until && matches!(child.try_wait(), Ok(None)) {
                std::thread::sleep(Duration::from_millis(25));
            }
            // Does nothing once the keeper is reaped.
            let _ = child.kill();
            let _ = child.wait();
            return Ok(EXIT_STOPPED);
        }
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status.code().map_or(255, exit_code)),
            Ok(None) => std::thread::sleep(Duration::from_millis(25)),
            Err(e) => return Err(e.to_string()),
        }
    }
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
    // macOS, the second process: from here on the run ends when the first is gone.
    if let Ok(front) = std::env::var(FRONT_ENV) {
        FRONT.store(front_pid(&front), Ordering::SeqCst);
        std::env::remove_var(FRONT_ENV);
    }
    let Some(os) = Os::host() else {
        return fail(EXIT_WALLS, "sandbox walls: Ducky has no sandbox walls for this operating system");
    };
    // On Windows letters the wrapper names the folder on the sandbox's letter (S1.18).
    let cwd = std::env::var_os(CWD_ENV).filter(|v| !v.is_empty()).map(PathBuf::from).or_else(|| std::env::current_dir().ok()).unwrap_or_else(|| PathBuf::from("."));
    std::env::remove_var(CWD_ENV);
    // Windows letters: the three values Windows rewrites, set again inside by a second run.
    let values = match carried(std::env::vars()) {
        Ok(values) => values,
        Err(why) => return fail(EXIT_POLICY, &format!("sandbox-exec: {why}")),
    };
    let tools_letter = std::env::var(TOOLS_ENV).ok().and_then(|letter| letter.chars().next());
    std::env::remove_var(TOOLS_ENV);
    let cmd = command(program, rest, cwd, std::env::vars(), &policy);
    // The walls can't read Ducky's install folder: the second run starts from a copy in the
    // tools folder they do grant.
    let exe = if values.is_empty() { PathBuf::new() } else {
        match inner_exe(tools_letter) {
            Ok(exe) => exe,
            Err(why) => return fail(EXIT_WALLS, &format!("sandbox walls: {why}")),
        }
    };
    let cmd = planned(cmd, &exe, &values);
    #[cfg(target_os = "linux")]
    bundled_bwrap_first();
    // bwrap would stop on it with "Can't find source path" and nothing else: name it instead.
    if let Some(why) = (os == Os::Linux).then(|| super::linux::missing_bind(&policy, |dir| dir.exists())).flatten() {
        return fail(EXIT_WALLS, &format!("sandbox walls: {why}"));
    }
    match run(os, &policy, cmd) {
        Ok(code) => code,
        Err(why) => fail(EXIT_WALLS, &format!("sandbox walls: {why}")),
    }
}

/// The values handed over under [`SET_PREFIX`], by their own names. None (macOS, Linux, no
/// letters) is `[]`. A value a variable can't hold refuses the start: nothing is started.
fn carried(env: impl IntoIterator<Item = (String, String)>) -> Result<Vec<(String, String)>, String> {
    let env: Vec<(String, String)> = env.into_iter().collect();
    let mut out = Vec::new();
    for key in REASSERT {
        let name = format!("{SET_PREFIX}{key}");
        let Some((_, value)) = env.iter().find(|(k, _)| k.eq_ignore_ascii_case(&name)) else { continue };
        if value.is_empty() || value.contains(['\0', '\r', '\n']) {
            return Err(format!("{key} can't be set inside the sandbox walls (its value is empty or holds a line break), so the run was not started."));
        }
        out.push((key.to_string(), value.clone()));
    }
    Ok(out)
}

fn is_carrier(name: &str) -> bool {
    name.get(..SET_PREFIX.len()).is_some_and(|p| p.eq_ignore_ascii_case(SET_PREFIX))
        || name.eq_ignore_ascii_case(PIDFILE_ENV)
        || name.eq_ignore_ascii_case(TOOLS_ENV)
}

/// This program, copied to `<tools>/helper/<version>/` where the walls can run it.
fn inner_exe(letter: Option<char>) -> Result<PathBuf, String> {
    let exe = std::env::current_exe().map_err(|e| format!("Ducky could not find its own program ({e}), so the run was not started."))?;
    inner_copy(&exe, &tools_for(letter).join("helper"), env!("CARGO_PKG_VERSION"))
}

/// The tools folder as the helper reaches it: its drive letter when the walls gave one
/// (Windows letters), so the copy is written where the walls start it from. Never worked out
/// again here: the helper runs with the sandbox's environment, and where the tools folder
/// hangs off the app data folder that names another place than the letter maps.
fn tools_for(letter: Option<char>) -> PathBuf {
    letter.map_or_else(crate::sandbox::paths::tools_root, |l| PathBuf::from(format!(r"{l}:\")))
}

/// `exe` (and the DLLs beside it) in `dir/<version>/`, copied when missing or when size or
/// modified time differ (temp name, then rename); other versions' copies go once it is there.
fn inner_copy(exe: &Path, dir: &Path, version: &str) -> Result<PathBuf, String> {
    let refuse = |e: std::io::Error| format!("Ducky couldn't copy its sandbox helper into its tools folder ({e}), so the run was not started.");
    let folder = dir.join(version);
    let name = exe.file_name().ok_or_else(|| refuse(std::io::ErrorKind::InvalidInput.into()))?;
    let target = folder.join(name);
    let beside = exe.parent().map(Path::to_path_buf).unwrap_or_default();
    let dlls: Vec<PathBuf> = std::fs::read_dir(&beside)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|p| p.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("dll")))
        .collect();
    let mut copied = false;
    for source in std::iter::once(exe.to_path_buf()).chain(dlls) {
        let Some(file) = source.file_name() else { continue };
        copied |= copy_if_stale(&source, &folder.join(file)).map_err(refuse)?;
    }
    if copied {
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            if entry.file_name().as_os_str() != std::ffi::OsStr::new(version) && entry.path().is_dir() {
                // A copy still running stays until next time.
                let _ = std::fs::remove_dir_all(entry.path());
            }
        }
    }
    Ok(target)
}

/// `to` made a copy of `from` unless it already is one (same size and modified time).
fn copy_if_stale(from: &Path, to: &Path) -> std::io::Result<bool> {
    let source = std::fs::metadata(from)?;
    if let Ok(have) = std::fs::metadata(to) {
        if have.len() == source.len() && have.modified().ok() == source.modified().ok() {
            return Ok(false);
        }
    }
    std::fs::create_dir_all(to.parent().unwrap_or(Path::new(".")))?;
    let temp = to.with_extension(format!("{}.tmp", std::process::id()));
    let done = std::fs::copy(from, &temp).and_then(|_| {
        std::fs::OpenOptions::new().write(true).open(&temp)?.set_modified(source.modified()?)?;
        std::fs::rename(&temp, to)
    });
    if done.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    done.map(|_| true)
}

/// What the walls start. With values, `exe sandbox-exec --reset -- program args…` starts inside
/// first and sets them; the real command is its only child, and this (outer) run records the
/// copy's pid. Without, `cmd` as it is: no shell, nothing to quote.
fn planned(cmd: CommandSpec, exe: &Path, values: &[(String, String)]) -> CommandSpec {
    if values.is_empty() {
        return cmd;
    }
    let mut args = vec![HELPER.to_string(), RESET.to_string(), "--".to_string(), cmd.program.display().to_string()];
    args.extend(cmd.args);
    let mut env: Vec<(String, String)> = cmd.env.into_iter().filter(|(k, _)| !is_carrier(k)).collect();
    env.extend(values.iter().map(|(k, v)| (format!("{SET_PREFIX}{k}"), v.clone())));
    CommandSpec { program: exe.to_path_buf(), args, cwd: cmd.cwd, env }
}

/// The second run, inside the walls: set the handed-over values under their own names, start
/// the real command with this process's stdio, wait, exit with its code. It writes no file.
fn reset_main(args: &[String]) -> u8 {
    let (program, rest) = match parse(args) {
        Ok(found) => found,
        Err(why) => return fail(EXIT_USAGE, &why),
    };
    let values = match carried(std::env::vars()) {
        Ok(values) => values,
        Err(why) => return fail(EXIT_POLICY, &format!("sandbox-exec: {why}")),
    };
    on_stop_signals();
    match reset_run(program, rest, &values, &STOP) {
        Ok(code) => code,
        Err(why) => fail(EXIT_WALLS, &format!("sandbox walls: {why}")),
    }
}

/// The real command with the values set and the carriers gone.
fn reset_command(program: &Path, args: &[String], values: &[(String, String)]) -> std::process::Command {
    let mut cmd = std::process::Command::new(program);
    cmd.args(args).envs(values.iter().map(|(k, v)| (k, v)));
    for key in REASSERT {
        cmd.env_remove(format!("{SET_PREFIX}{key}"));
    }
    cmd.env_remove(PIDFILE_ENV);
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut cmd, child_flags(has_console()));
    cmd
}

#[cfg_attr(not(windows), allow(dead_code))]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// The real command's creation flags. An app's or MCP session's copy is the windowless backend
/// itself and has no console, so Windows gave a console program (`node.exe`) a new, visible one
/// (S9.12). A terminal's copy (the console helper) has the pseudo console: its program shares it.
#[cfg_attr(not(windows), allow(dead_code))]
fn child_flags(has_console: bool) -> u32 {
    if has_console { 0 } else { CREATE_NO_WINDOW }
}

/// This process has a console (`GetConsoleCP` answers 0 without one).
#[cfg(windows)]
fn has_console() -> bool {
    #[link(name = "kernel32")]
    extern "system" {
        fn GetConsoleCP() -> u32;
    }
    // SAFETY: no arguments; reads this process's console code page.
    unsafe { GetConsoleCP() != 0 }
}

/// Runs the real command until it exits or `stop` is set; a stop ends it before this returns.
/// A stop of the recorded pid's tree (`sandbox_stop`) ends it as that tree's only child.
fn reset_run(program: PathBuf, args: Vec<String>, values: &[(String, String)], stop: &AtomicBool) -> Result<u8, String> {
    let mut child = reset_command(&program, &args, values).spawn().map_err(|e| format!("can't start {}: {e}", program.display()))?;
    // ponytail: the same 25 ms polling as `run`, so a stop signal is seen.
    loop {
        if stop.load(Ordering::SeqCst) {
            let _ = child.kill();
            let _ = child.wait();
            return Ok(EXIT_STOPPED);
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                let code = status.code().unwrap_or(-1);
                say_status(code, &program);
                return Ok(exit_code(code));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(25)),
            Err(e) => return Err(e.to_string()),
        }
    }
}

/// Windows: a walled program that died with a status (`0xC0000008`) is named on stderr. Its
/// exit code is only the low byte (8), and a program that dies while it starts writes nothing:
/// Windows ARM64 runs ended "exit 8" with no other word.
fn say_status(code: i32, program: &Path) {
    if cfg!(windows) {
        if let Some(note) = status_note(code) {
            eprintln!("{note}");
            if super::windows::is_browser(&program.to_string_lossy()) {
                eprintln!("{}", super::windows::BROWSER_HINT);
            }
        }
    }
}

/// The sentence for a Windows error status (`0xC…`); None for an ordinary exit code.
fn status_note(code: i32) -> Option<String> {
    let status = code as u32;
    if status < 0xC000_0000 {
        return None;
    }
    let name = match status {
        0xC000_0005 => " (access violation)",
        0xC000_0008 => " (invalid handle)",
        0xC000_0022 => " (access denied)",
        0xC000_0135 => " (a DLL it needs was not found)",
        0xC000_0142 => " (a DLL failed to start: Windows could not load the program inside the walls)",
        0xC000_013A => " (stopped by Ctrl+C)",
        _ => "",
    };
    Some(format!("sandbox walls: the walled program ended with Windows status 0x{status:08X}{name}; its exit code is that status's last byte ({}).", exit_code(code)))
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
        .filter(|(name, _)| !name.eq_ignore_ascii_case(POLICY_ENV) && !name.eq_ignore_ascii_case(CWD_ENV) && !name.eq_ignore_ascii_case(FRONT_ENV))
        .filter(|(name, _)| policy.windows || !DESKTOP_ENV.iter().any(|d| name.eq_ignore_ascii_case(d)))
        .collect();
    CommandSpec { program, args, cwd, env }
}

/// Where the person's desktop is (X11, Wayland): kept only when the rules let the program
/// open windows. WSLg's `DISPLAY=:0` reached walled programs (S9 escape E14).
const DESKTOP_ENV: &[&str] = &["DISPLAY", "WAYLAND_DISPLAY", "XAUTHORITY"];

/// Start `cmd` in the walls with this process's stdio, write the pid file from out here (the
/// walled program or, on the reset path, the copy whose only child it is), wait.
fn run(os: Os, policy: &Policy, cmd: CommandSpec) -> Result<u8, String> {
    // Windows: `request` sets `Containment::ProcessContainer` (spike-mxc-pty).
    let req = request(os, policy, &cmd)?;
    let program = cmd.program;
    if policy.trace {
        trace_temp();
    }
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
        if stopped() {
            let _ = child.kill();
            let _ = child.wait();
            return Ok(EXIT_STOPPED);
        }
        match child.try_wait() {
            Ok(Some(code)) => {
                if policy.trace {
                    finish_trace(&mut child);
                }
                say_status(code, &program);
                return Ok(exit_code(code));
            }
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

/// A traced run (S3.9): MXC records into a new folder in this process's temp folder, and
/// Windows' trace service ends the recording there. A path past 260 characters, or one on a
/// sandbox's drive letter, fails it (`StopLearningModeTrace` 0x80070003, no report). This
/// helper's temp becomes the folder that holds the sandboxes (`<it>/<chat>/logs/<report>`): a
/// real, short path. The walled command's environment is already built and keeps its own.
fn trace_temp() {
    let report = std::env::var_os(crate::sandbox::rules::DENIALS_ENV).map(PathBuf::from);
    if let Some(folder) = report.as_deref().and_then(|report| report.ancestors().nth(3)).filter(|folder| folder.is_dir()) {
        std::env::set_var("TMP", folder);
        std::env::set_var("TEMP", folder);
    }
}

/// A traced run (S3.9) that has ended: MXC writes its denial report in the terminal `wait`,
/// never in `try_wait`; without it the trace is dropped and no report exists. A report MXC
/// could not write is said on stderr.
fn finish_trace(child: &mut mxc_sdk::v1::MxcProcess) {
    if let Err(error) = child.wait() {
        eprintln!("sandbox walls: the denial report was not written: {error}");
    }
    if let Some(error) = child.output_metadata().and_then(|meta| meta.capture_denials_error.as_ref()) {
        eprintln!("sandbox walls: the denial report was not written: {}", error.message);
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

/// The AppImage's pinned `bwrap` first on the PATH MXC sees, when the PC has none (S5.3),
/// and before it Ducky's namespace starter, when root installed it (S5.4): MXC runs the
/// first `unshare` on its PATH, and only Ducky's copy has an AppArmor rule.
#[cfg(target_os = "linux")]
fn bundled_bwrap_first() {
    use super::bwrap::{bundled, bwrap_dir, mxc_path, on_path};
    let path = std::env::var_os("PATH");
    let bwrap = bundled().and_then(|b| bwrap_dir(on_path(path.as_deref()), &b));
    let starter = crate::sandbox::apparmor::starter_dir();
    if let Some(path) = mxc_path(path.as_deref(), bwrap.as_deref(), starter.as_deref()) {
        std::env::set_var("PATH", path);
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

    #[test]
    fn a_copy_without_a_console_starts_its_program_windowless() {
        assert_eq!(child_flags(false), CREATE_NO_WINDOW, "an app's copy: no visible node.exe console");
        assert_eq!(child_flags(true), 0, "a terminal's copy: its program shares the pseudo console");
        // The one place the real command is made carries the flags (apps and relaunches alike).
        let source = include_str!("helper.rs");
        let made = source.split("fn reset_command(").nth(1).and_then(|rest| rest.split("\n}\n").next()).unwrap();
        assert!(made.contains("creation_flags(&mut cmd, child_flags(has_console()))"), "{made}");
    }

    fn words(w: &[&str]) -> Vec<String> {
        w.iter().map(|s| s.to_string()).collect()
    }

    fn rules() -> Policy {
        let mut policy = policy();
        policy.env_keep = vec![POLICY_ENV.to_string(), "API_TOKEN".into()];
        policy
    }

    #[test]
    fn the_copy_inside_the_walls_never_sweeps_handles() {
        assert!(!sweeps_first(&words(&["--reset", "--", "sh"])), "inside the walls: only stdio came in");
        assert!(sweeps_first(&words(&["--", "sh"])), "outside: Ducky's leftovers are swept first");
        assert!(sweeps_first(&[]));
        let source = include_str!("helper.rs");
        let body = &source[source.find("pub fn exec_main(").unwrap()..source.find("fn sweeps_first(").unwrap()];
        assert!(body.contains("if sweeps_first(args) {\n        only_stdio();"), "the sweep is behind the check");
    }

    #[test]
    fn a_windows_status_is_named_in_full() {
        let note = status_note(0xC000_0008_u32 as i32).unwrap();
        assert!(note.contains("0xC0000008 (invalid handle)") && note.contains("last byte (8)"), "{note}");
        assert!(status_note(0xC000_0142_u32 as i32).unwrap().contains("0xC0000142 (a DLL failed to start: Windows could not load the program inside the walls)"));
        assert!(status_note(0xC0FF_EE00_u32 as i32).unwrap().contains("0xC0FFEE00;"));
        // Ordinary codes, including a program's own exit 8, say nothing.
        for code in [0, 1, 8, 125, 255, 0x7FFF_FFFF] {
            assert_eq!(status_note(code), None, "{code}");
        }
        assert_eq!(exit_code(0xC000_0008_u32 as i32), 8);
    }

    /// Not a real test: the helper, then the program it starts, when
    /// `a_program_that_cant_load_shows_no_box_and_says_why` runs this test binary again.
    #[cfg(windows)]
    #[test]
    fn no_box_child() {
        extern "system" {
            fn GetErrorMode() -> u32;
            fn SetErrorMode(mode: u32) -> u32;
        }
        match std::env::var("DUCKY_TEST_NO_BOX").as_deref() {
            Ok("helper") => {
                // Boxes on, as in the program that starts the helper.
                unsafe { SetErrorMode(0) };
                no_error_boxes();
                std::env::set_var("DUCKY_TEST_NO_BOX", "program");
                // Named like the browser, so the browser's sentence is said too.
                let edge = PathBuf::from(std::env::var_os("DUCKY_TEST_NO_BOX_EXE").unwrap());
                let args = words(&["sandbox::walls::helper::tests::no_box_child", "--exact", "--nocapture", "--test-threads=1"]);
                std::process::exit(reset_run(edge, args, &[], &AtomicBool::new(false)).unwrap().into());
            }
            Ok("program") => {
                eprintln!("inherited error mode {}", unsafe { GetErrorMode() } & NO_BOXES);
                std::process::exit(0xC000_0142_u32 as i32);
            }
            _ => {}
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_program_that_cant_load_shows_no_box_and_says_why() {
        let dir = scratch("no-box");
        let edge = dir.join("msedge.exe");
        let me = std::env::current_exe().unwrap();
        if std::fs::hard_link(&me, &edge).is_err() {
            std::fs::copy(&me, &edge).unwrap();
        }
        let out = std::process::Command::new(&me)
            .args(["sandbox::walls::helper::tests::no_box_child", "--exact", "--nocapture", "--test-threads=1"])
            .env("DUCKY_TEST_NO_BOX", "helper")
            .env("DUCKY_TEST_NO_BOX_EXE", &edge)
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&out.stderr);
        assert!(said.contains(&format!("inherited error mode {NO_BOXES}")), "the program may still show a box: {said}");
        assert!(said.contains("0xC0000142 (a DLL failed to start: Windows could not load the program"), "{said}");
        assert!(said.contains(super::super::windows::BROWSER_HINT), "{said}");
        assert_eq!(out.status.code(), Some(0x42));
        let source = include_str!("helper.rs");
        let main = &source[source.find("pub fn exec_main(").unwrap()..source.find("fn no_error_boxes(").unwrap()];
        assert!(main.find("no_error_boxes();").unwrap() < main.find("sweeps_first(args)").unwrap(), "first, in both copies of the helper");
        let _ = std::fs::remove_dir_all(&dir);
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
            (FRONT_ENV.to_string(), "4242".to_string()),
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
    fn the_desktop_is_named_only_to_a_program_allowed_windows() {
        let env = || ["DISPLAY", "wayland_display", "XAUTHORITY", "PATH"].map(|k| (k.to_string(), ":0".to_string()));
        let mut policy = rules();
        policy.windows = false;
        let names: Vec<String> = command("p".into(), vec![], "/w".into(), env(), &policy).env.into_iter().map(|(k, _)| k).collect();
        assert_eq!(names, ["PATH"], "WSLg's DISPLAY=:0 reached walled programs (E14)");
        policy.windows = true;
        assert_eq!(command("p".into(), vec![], "/w".into(), env(), &policy).env.len(), 4, "a granted window keeps them");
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

    // ---- E17 on macOS: the run ends when the helper's first process is gone ----

    #[test]
    fn the_second_process_ends_the_run_once_the_first_is_gone() {
        assert!(!parent_gone(4242, 4242), "still started by it");
        assert!(parent_gone(4242, 1), "handed to another parent: the first process was killed");
        assert_eq!(front_pid("4242"), 4242);
        // A value nobody's helper wrote stops the run; it never switches the watch off (0).
        for bad in ["", "x", "0", "1", "-7"] {
            assert_eq!(front_pid(bad), 1, "{bad:?}");
        }
        // This test process is no second process: only a stop signal ends a run here.
        assert_eq!(FRONT.load(Ordering::SeqCst), 0);
        assert!(!stopped() || STOP.load(Ordering::SeqCst));
    }

    #[cfg(unix)]
    fn sh(script: &str) -> std::process::Command {
        let mut cmd = std::process::Command::new("/bin/sh");
        cmd.args(["-c", script]).stdin(std::process::Stdio::null());
        cmd
    }

    #[cfg(unix)]
    #[test]
    fn the_first_process_hands_back_the_second_ones_code() {
        assert_eq!(front(sh("exit 7"), || false, Duration::from_secs(5)), Ok(7));
        assert_eq!(front(sh("exit 0"), || false, Duration::from_secs(5)), Ok(0));
        assert_eq!(front(sh("kill -9 $$"), || false, Duration::from_secs(5)), Ok(255), "killed by a signal");
        assert!(front(std::process::Command::new("/no/such/ducky-helper"), || false, Duration::from_secs(5)).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_stop_asks_the_second_process_first_and_then_forces_it() {
        let dir = std::env::temp_dir().join(format!("ducky-front-{}-{}", std::process::id(), crate::api::uuid4()));
        std::fs::create_dir_all(&dir).unwrap();
        // Asked: it gets SIGTERM, does its own ending (the mark) and is gone well inside the grace.
        let (ready, mark) = (dir.join("ready"), dir.join("asked"));
        let script = format!("trap 'echo asked > \"{}\"; exit 0' TERM; echo up > \"{}\"; while :; do sleep 0.05; done", mark.display(), ready.display());
        let began = std::time::Instant::now();
        assert_eq!(front(sh(&script), || ready.exists(), Duration::from_secs(20)), Ok(EXIT_STOPPED));
        assert!(mark.exists(), "the second process was killed without being asked");
        assert!(began.elapsed() < Duration::from_secs(15), "it waited out the grace though the second process had ended");
        // Deaf to the ask: forced once the grace is over, and reaped before this returns.
        let (ready, pid) = (dir.join("ready2"), dir.join("pid"));
        let deaf = format!("trap '' TERM; echo $$ > \"{}\"; echo up > \"{}\"; while :; do sleep 0.05; done", pid.display(), ready.display());
        assert_eq!(front(sh(&deaf), || ready.exists(), Duration::from_millis(300)), Ok(EXIT_STOPPED));
        let pid: i32 = std::fs::read_to_string(&pid).unwrap().trim().parse().unwrap();
        assert_ne!(unsafe { kill(pid, 0) }, 0, "the second process still runs after the stop");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ---- S1.18l: TEMP, TMP and LOCALAPPDATA set again inside the walls ----

    fn handed_over(temp: &str) -> Vec<(String, String)> {
        vec![
            (format!("{SET_PREFIX}LOCALAPPDATA"), r"S:\appdata\Local".to_string()),
            (format!("{SET_PREFIX}TEMP"), temp.to_string()),
            (format!("{SET_PREFIX}TMP"), temp.to_string()),
            ("PATH".to_string(), "/bin".to_string()),
        ]
    }

    #[test]
    fn the_walled_command_sees_the_three_values_on_its_letter() {
        let env = handed_over(r"S:\temp");
        let values = carried(env.clone()).unwrap();
        assert_eq!(values.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(), REASSERT);
        let spec = command("git".into(), words(&["status"]), r"S:\work".into(), env, &rules());
        let spec = planned(spec, Path::new("ducky.exe"), &values);
        assert_eq!(spec.program, PathBuf::from("ducky.exe"));
        assert_eq!(spec.args, words(&[HELPER, RESET, "--", "git", "status"]));
        assert_eq!(spec.cwd, PathBuf::from(r"S:\work"));
        assert!(spec.env.contains(&(format!("{SET_PREFIX}TEMP"), r"S:\temp".to_string())));

        // Inside: the cli hands `--reset -- git status`; the real command gets the values by name.
        assert_eq!(spec.args[1], RESET);
        let (program, rest) = parse(&spec.args[2..]).unwrap();
        let inner = reset_command(&program, &rest, &values);
        assert_eq!(inner.get_program(), "git");
        for (key, value) in &values {
            assert!(inner.get_envs().any(|(k, v)| k == key.as_str() && v == Some(std::ffi::OsStr::new(value))), "{key}");
        }
        assert!(inner.get_envs().any(|(k, v)| k == PIDFILE_ENV && v.is_none()), "the carriers never reach the real command");
    }

    #[test]
    fn the_exit_code_passes_through_the_reset() {
        let values = carried(handed_over(r"S:\temp")).unwrap();
        // Unix proves the value is seen too; on Windows `exit 7` keeps the line free of quotes.
        let (program, args) = if cfg!(windows) { ("cmd", words(&["/C", "exit 7"])) } else { ("sh", words(&["-c", r#"test "$TEMP" = 'S:\temp' && exit 7; exit 3"#])) };
        let never = AtomicBool::new(false);
        assert_eq!(reset_run(PathBuf::from(program), args, &values, &never), Ok(7));
        let missing = reset_run(PathBuf::from("ducky-no-such-program-here"), Vec::new(), &values, &never);
        assert!(missing.unwrap_err().contains("can't start"));
    }

    #[test]
    fn without_values_the_helper_is_unchanged() {
        let env = vec![("PATH".to_string(), "/bin".to_string())];
        assert_eq!(carried(env.clone()), Ok(Vec::new()));
        let spec = command("git".into(), words(&["status"]), "/w".into(), env.clone(), &rules());
        let same = planned(command("git".into(), words(&["status"]), "/w".into(), env, &rules()), Path::new("ducky"), &[]);
        assert_eq!((same.program, same.args, same.cwd, same.env), (spec.program, spec.args, spec.cwd, spec.env));
    }

    #[test]
    fn a_value_that_cannot_be_quoted_starts_nothing() {
        for bad in ["", "S:\\te\nmp", "S:\\te\0mp"] {
            let why = carried(handed_over(bad)).unwrap_err();
            assert!(why.contains("TEMP") && why.contains("not started"), "{why:?}");
        }
        let source = include_str!("helper.rs");
        let exec_body = &source[source.find("fn exec(args").unwrap()..source.find("fn carried(").unwrap()];
        assert!(exec_body.find("carried(std::env::vars())").unwrap() < exec_body.find("run(os, &policy").unwrap(), "refused before anything starts");
    }

    // ---- S1.18v: the second run starts from a copy in the tools folder ----

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ducky-inner-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("install")).unwrap();
        dir
    }

    #[test]
    fn the_inner_helper_runs_from_the_tools_folder() {
        let dir = scratch("tools");
        let exe = dir.join("install").join("Ducky-Backend.exe");
        std::fs::write(&exe, b"helper").unwrap();
        std::fs::write(dir.join("install").join("mxc.dll"), b"dll").unwrap();
        let copy = inner_copy(&exe, &dir.join("helper"), "1.2.550").unwrap();
        assert_eq!(copy, dir.join("helper").join("1.2.550").join("Ducky-Backend.exe"));
        assert_eq!(std::fs::read(&copy).unwrap(), b"helper");
        assert!(dir.join("helper").join("1.2.550").join("mxc.dll").exists(), "its DLLs beside it");

        // With a letter the copy goes on the letter itself, whatever this process's
        // environment says the tools folder is; without one, the real folder.
        assert_eq!(tools_for(Some('T')), PathBuf::from(r"T:\"));
        assert_eq!(tools_for(None), crate::sandbox::paths::tools_root(), "no letter: the real path");
        let spelled = tools_for(Some('T')).join("helper").join("1.2.550").join("Ducky-Backend.exe");
        assert!(spelled.to_string_lossy().starts_with("T:"), "{spelled:?}");
        let values = carried(handed_over(r"S:\temp")).unwrap();
        let spec = command("git".into(), words(&["status"]), r"S:\work".into(), Vec::new(), &rules());
        let spec = planned(spec, &spelled, &values);
        assert_eq!(spec.program, spelled);
        assert_eq!(spec.args[..3], [HELPER, RESET, "--"]);
        assert!(!spec.env.iter().any(|(k, _)| k == TOOLS_ENV), "the letter never reaches the walled env");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_stale_copy_is_replaced() {
        let dir = scratch("stale");
        let exe = dir.join("install").join("Ducky-Backend.exe");
        std::fs::write(&exe, b"v1").unwrap();
        std::fs::create_dir_all(dir.join("helper").join("0.9.0")).unwrap();
        let copy = inner_copy(&exe, &dir.join("helper"), "1.0.0").unwrap();
        assert!(!dir.join("helper").join("0.9.0").exists(), "another version's copy is removed");
        assert!(!copy_if_stale(&exe, &copy).unwrap(), "an up-to-date copy is kept");
        std::fs::write(&exe, b"version two").unwrap();
        inner_copy(&exe, &dir.join("helper"), "1.0.0").unwrap();
        assert_eq!(std::fs::read(&copy).unwrap(), b"version two");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_failed_copy_starts_nothing() {
        let dir = scratch("failed");
        let why = inner_copy(&dir.join("install").join("missing.exe"), &dir.join("helper"), "1.0.0").unwrap_err();
        assert!(why.contains("not started"), "{why}");
        let source = include_str!("helper.rs");
        let exec_body = &source[source.find("fn exec(args").unwrap()..source.find("fn carried(").unwrap()];
        assert!(exec_body.find("inner_exe(tools_letter)").unwrap() < exec_body.find("run(os, &policy").unwrap(), "refused before anything starts");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ---- S1.18x: the pid file is written from outside the walls ----

    #[test]
    fn the_outer_run_writes_the_pid_file_on_the_reset_path() {
        let values = carried(handed_over(r"S:\temp")).unwrap();
        let spec = planned(command("node".into(), words(&["server.js"]), r"S:\work".into(), Vec::new(), &rules()), Path::new("ducky.exe"), &values);
        assert_eq!(spec.args[1], RESET, "the reset path");
        // `run` (outside the walls) records the pid of what it starts: here the copy, whose only
        // child is the real command. No path skips that write any more.
        let source = include_str!("helper.rs");
        let run_body = &source[source.find("fn run(os: Os").unwrap()..source.find("fn spawn_options(").unwrap()];
        assert!(run_body.contains("if let Some(path) = &policy.pidfile {") && run_body.contains("write_pidfile(path, child.id())"));
        assert!(!source.contains(&["write_", "pid: bool"].concat()), "no run is told to skip the pid file");
    }

    #[test]
    fn the_inner_run_gets_no_pid_file_name() {
        let mut env = handed_over(r"S:\temp");
        env.push((PIDFILE_ENV.to_string(), r"C:\Users\p\logs\a.pid".to_string()));
        let values = carried(env.clone()).unwrap();
        let spec = planned(command("node".into(), words(&["server.js"]), r"S:\work".into(), env, &rules()), Path::new("ducky.exe"), &values);
        assert!(!spec.env.iter().any(|(k, _)| k.eq_ignore_ascii_case(PIDFILE_ENV)), "the copy inside never learns a pid file name");
        let inner = reset_command(Path::new("node"), &words(&["server.js"]), &values);
        assert!(inner.get_envs().any(|(k, v)| k == PIDFILE_ENV && v.is_none()), "nor does the real command");
        let source = include_str!("helper.rs");
        let reset_body = &source[source.find("fn reset_main(").unwrap()..source.find("fn reset_command(").unwrap()];
        assert!(!reset_body.contains("PIDFILE_ENV") && !reset_body.contains("write_pidfile"), "the inner run writes no file");
    }

    #[test]
    fn stopping_the_recorded_pid_ends_the_real_command() {
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let flag = std::sync::Arc::clone(&stop);
        let setter = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            flag.store(true, Ordering::SeqCst);
        });
        let (program, args) = if cfg!(windows) { ("ping", words(&["-n", "60", "127.0.0.1"])) } else { ("sleep", words(&["60"])) };
        let started = std::time::Instant::now();
        assert_eq!(reset_run(PathBuf::from(program), args, &[], &stop), Ok(EXIT_STOPPED));
        assert!(started.elapsed() < Duration::from_secs(20), "the real command was ended, not waited for");
        setter.join().unwrap();
    }

    #[test]
    fn the_walled_code_is_the_exit_code() {
        assert_eq!([exit_code(0), exit_code(3), exit_code(-1), exit_code(256 + 7)], [0, 3, 255, 7]);
    }
}
