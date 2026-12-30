//! One terminal: a shell, its output kept in a capped ring, and the agent command it runs
//! (`frontend/ui_web/terminal/session.py`).
//!
//! The shell runs on a pty (ConPTY on Windows), as a person's console: a prompt, resize and
//! Ctrl+C. Its output is read as it comes by a thread and kept in the ring, so a command
//! printing 100 MB holds at most the ring's cap and no caller waits on it. An agent command
//! is typed wrapped in begin and done markers carrying the run's tag; the done marker gives
//! its exit code.

use std::collections::HashSet;
use std::io::{Read, Write};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use portable_pty::{CommandBuilder, MasterPty, PtySize};
use serde_json::{json, Value};
use tokio::sync::{oneshot, Notify};

use super::output::{agent_command_output, Decoder, Ring, DONE, RING_CHARS};
use super::plain_keys::{self, Slave, OFF as PLAIN_KEYS};
use super::resource_guard::{self, ConsoleHost, Guard};

/// Printed when a PowerShell background run ends (it runs in the shell, with no process to see).
static BG_DONE: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"__DUCKY_BGDONE_([0-9a-f]+)__").expect("bg done"));
/// A background command younger than this isn't over: its process may not have spawned yet
/// (a Git Bash fork takes a moment, longer on a busy PC).
pub const BG_START_GRACE_S: f64 = 5.0;
/// How long a background command whose end mark has not shown up counts as running with no
/// process to see: a new shell on a slow PC takes this long at most to reach what was typed.
/// After it the mark is not coming (the command replaced its shell, or was killed).
const BG_UNSEEN_S: f64 = 60.0;

/// Whether a background command typed in the shell `shell_pid` still runs (Python's
/// `background_alive`): a PowerShell run whose end mark has not shown up, or a process under
/// the shell that was not there before the first background command. `None` when the
/// process list does not show the shell, so it can't be told: the caller keeps the terminal.
/// `since_typed`: seconds since the latest background command was typed; within the start
/// grace it runs whatever the table shows (Dec 11 2026: a look before Git Bash forked ended
/// the run for good, and the turn's end closed its terminal).
pub fn background_alive_in(ran_background: bool, ps_runs_open: bool, before: &HashSet<i64>, procs: &crate::proc::Table, shell_pid: i64, since_typed: f64) -> Option<bool> {
    if !ran_background {
        return Some(false);
    }
    if ps_runs_open || since_typed < BG_START_GRACE_S {
        return Some(true);
    }
    if !procs.contains_key(&shell_pid) {
        return None;
    }
    // A console host that came up late is the console's, never the command.
    let command = |pid: &i64| !before.contains(pid) && !procs.get(pid).is_some_and(|proc| is_console_host(&proc.name));
    Some(crate::proc::tree(procs, shell_pid).iter().skip(1).any(command))
}

/// The shell itself under a terminal's first process `root`: Git Bash's `launcher` and the
/// walls helper start it a moment after the terminal opened, and it is never a command somebody
/// typed. `None` while it isn't there yet.
fn shell_under(procs: &crate::proc::Table, root: i64, launcher: bool) -> Option<i64> {
    let named = |pid: &i64, name: &str| procs.get(pid).is_some_and(|proc| proc.name == name);
    let mut cur = root;
    for _ in 0..8 {
        let parent = procs.get(&cur)?;
        let kids = non_console_children(procs, cur);
        cur = if is_walls_helper(&parent.name) {
            *kids.iter().find(|kid| named(kid, "bwrap")).or_else(|| kids.first())?
        } else if parent.name == "bwrap" || (launcher && cur == root) {
            *kids.first()?
        } else if parent.name == "sh" && named(&parent.ppid, "bwrap") && kids.len() == 1 {
            kids[0] // MXC's runner
        } else {
            return Some(cur);
        };
    }
    Some(cur)
}

/// [`background_alive_in`] for a terminal whose first process is `root`. Dec 24 2026: a command
/// typed into a Git Bash that had just opened came before the launcher's real bash, so that bash
/// was "what the command started": the terminal never closed and its chat never heard the end.
fn background_under(launcher: bool, ps_runs_open: bool, before: &HashSet<i64>, procs: &crate::proc::Table, root: i64, since_typed: f64) -> Option<bool> {
    let shell = match shell_under(procs, root, launcher) {
        Some(shell) => shell,
        // The shell isn't up yet: what was typed has yet to start.
        None if procs.contains_key(&root) => return Some(true),
        None => root,
    };
    background_alive_in(true, ps_runs_open, before, procs, shell, since_typed)
}

/// Everything under the shell, the shell left out.
fn under(procs: &crate::proc::Table, shell_pid: i64) -> HashSet<i64> {
    crate::proc::tree(procs, shell_pid).into_iter().skip(1).collect()
}

pub(crate) fn is_console_host(name: &str) -> bool {
    name.eq_ignore_ascii_case("conhost.exe") || name.eq_ignore_ascii_case("openconsole.exe")
}

/// Direct children of `pid` that started at or after it, excluding Windows console hosts.
pub(crate) fn non_console_children(procs: &crate::proc::Table, pid: i64) -> Vec<i64> {
    let Some(parent) = procs.get(&pid) else { return Vec::new() };
    procs
        .values()
        .filter(|proc| proc.ppid == pid && proc.pid != pid && proc.started >= parent.started && !is_console_host(&proc.name))
        .map(|proc| proc.pid)
        .collect()
}

/// A run whose shell ended first: the shell's exit code and last words say why (a walled
/// shell that the walls or the OS ended at once leaves nothing else to go by).
fn shell_ended(shell: &str, code: Option<i64>, said: &str) -> String {
    format!("The terminal's shell ended before the command finished ({}).", crate::agent::cli::shared::ended_why(shell, code, said))
}

/// Whether `name` is the sandbox walls' helper: the console build, or this program itself. A
/// walled terminal's pty runs helper -> helper (inside the walls) -> the shell.
fn is_walls_helper(name: &str) -> bool {
    static OWN: LazyLock<String> =
        LazyLock::new(|| std::env::current_exe().ok().and_then(|exe| exe.file_name().map(|name| name.to_string_lossy().into_owned())).unwrap_or_default());
    !name.is_empty() && (name.eq_ignore_ascii_case(crate::sandbox::walls::CONSOLE_HELPER) || name.eq_ignore_ascii_case(&OWN))
}

/// Follow a same-name launcher -> shell shim chain (e.g. Git for Windows'
/// `Git\bin\bash.exe` -> `Git\usr\bin\bash.exe`), ignoring console hosts, and step through
/// the walls helper to the shell it started: without that step a walled shell counts as a
/// command that never ends, so its terminal is never idle, never reused and never closed
/// (Dec 2026: every `sandbox_run` opened a new terminal, 1.5 threads each).
/// Bounded to 8 hops, matching Python's `shell_has_foreground_child`.
pub(crate) fn real_shell_pid(procs: &crate::proc::Table, pid: i64) -> i64 {
    let mut cur = pid;
    let named = |pid: &i64, name: &str| procs.get(pid).is_some_and(|proc| proc.name == name);
    for _ in 0..8 {
        let Some(parent) = procs.get(&cur) else { break };
        let kids = non_console_children(procs, cur);
        // Linux walls: the helper starts its network (`sh` -> `slirp4netns`) beside `bwrap`,
        // and the shell is under `bwrap`: neither is a command the person runs.
        if is_walls_helper(&parent.name) {
            if let Some(&bwrap) = kids.iter().find(|kid| named(kid, "bwrap")) {
                cur = bwrap;
                continue;
            }
        }
        // bwrap -> bwrap (its namespace's first process) -> MXC's `sh` runner -> the shell.
        let walls_runner = parent.name == "bwrap" || (parent.name == "sh" && named(&parent.ppid, "bwrap"));
        if kids.len() == 1 && procs.get(&kids[0]).is_some_and(|kid| !parent.name.is_empty() && (kid.name.eq_ignore_ascii_case(&parent.name) || is_walls_helper(&parent.name) || walls_runner)) {
            cur = kids[0];
            continue;
        }
        break;
    }
    cur
}

/// Topmost non-console processes started under `shell_pid` that a timed-out command left
/// running, never returning the launcher shim or the real interactive shell itself.
pub(crate) fn stop_left_running_roots(procs: &crate::proc::Table, shell_pid: i64, before: Option<&HashSet<i64>>) -> Vec<i64> {
    if let Some(before) = before {
        let mut roots = Vec::new();
        for pid in crate::proc::tree(procs, shell_pid).into_iter().skip(1) {
            if before.contains(&pid) {
                continue;
            }
            let Some(proc) = procs.get(&pid) else { continue };
            if is_console_host(&proc.name) {
                continue;
            }
            if proc.ppid == shell_pid || before.contains(&proc.ppid) {
                roots.push(pid);
            }
        }
        return roots;
    }
    non_console_children(procs, real_shell_pid(procs, shell_pid))
}

/// An agent's command never waits on a pager or an editor (Oct 22 2026).
pub(super) const AGENT_ENV: [(&str, &str); 4] = [("GIT_PAGER", "cat"), ("GH_PAGER", "cat"), ("GIT_EDITOR", "true"), ("GH_PROMPT_DISABLED", "1")];
/// Git for Windows runs node, python2.7 and a few others through winpty in a terminal named
/// xterm; on a ConPTY winpty outlives its program, waiting on input (Oct 31 2026: every
/// `node ...` an agent ran waited out its timeout). Only aliases to winpty go.
/// Only bash reads the loop (`eval`, behind `BASH_VERSION`): a plain POSIX sh ends on its
/// bash-only `${BASH_ALIASES[…]}` ("bad substitution").
const DROP_WINPTY: &str =
    "[ -z \"$BASH_VERSION\" ] || eval 'for __d in node ipython php php5 psql python2.7 winget; do [[ ${BASH_ALIASES[$__d]} == winpty\\ * ]] && unalias \"$__d\"; done; unset __d'";
/// The shell a terminal of one command names ([`Session::spawn_own`]).
pub const NO_SHELL: &str = "none";
/// A new terminal's size until its tab says its own.
const COLS: u16 = 120;
const ROWS: u16 = 30;

/// Enter as the shell's console reads it: a bare carriage return in a Windows PowerShell
/// ("\r\n" leaves a `>>` continuation prompt), "\r\n" for Git Bash, "\n" on a Unix pty.
fn enter(shell: &str) -> &'static str {
    match (cfg!(windows), shell) {
        (true, "powershell") => "\r",
        (true, _) => "\r\n",
        _ => "\n",
    }
}

pub fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|since| since.as_secs_f64()).unwrap_or_default()
}

/// Eight hex characters, as Python's `uuid4().hex[:8]`.
pub fn hex_id(n: usize) -> String {
    crate::api::uuid4().replace('-', "")[..n].to_string()
}

/// PowerShell's single-quoted string; the curly quotes count as quotes too.
fn ps_literal(text: &str) -> String {
    let mut out = String::from("'");
    for c in text.chars() {
        if matches!(c, '\'' | '\u{2018}' | '\u{2019}' | '\u{201a}' | '\u{201b}') {
            out.push(c);
        }
        out.push(c);
    }
    out.push('\'');
    out
}

/// `shlex.quote`.
pub fn sh_quote(text: &str) -> String {
    if !text.is_empty() && text.chars().all(|c| c.is_ascii_alphanumeric() || "@%+=:,./-_".contains(c)) {
        return text.to_string();
    }
    format!("'{}'", text.replace('\'', "'\"'\"'"))
}

/// The shell a terminal really runs: a `bash` started as `<program> sh ...` is `sh`; its reuse
/// and `terminal_list` said `bash` while its first answer said `sh` (S9.12).
pub fn shown_shell(label: &str, argv: &[String]) -> String {
    if label == "bash" && argv.get(1).is_some_and(|word| word == "sh") {
        return "sh".into();
    }
    label.to_string()
}

/// No progress bars in an agent's PowerShell: drawing one reads the console's screen, which
/// a walled process may not ("Access is denied ... reading the console output buffer").
pub const PS_QUIET: &str = "$ProgressPreference = 'SilentlyContinue';";

/// Why a line stopped, before its end mark: PowerShell prints an error that ends the line only
/// after `finally`, and the output is cut at the mark (`nosuchprogram` answered just "exit code 1").
/// A line that doesn't parse says the parser's words, without Ducky's own line around them.
const PS_WHY: &str = "catch { $(if ($_.Exception.InnerException -is [Management.Automation.ParseException]) { $_.Exception.InnerException.Message } else { $_ }) | Out-Default }";

/// A terminal mode switched on or off (`ESC[?9001h`), for [`Session::runaway_clues`].
static TERMINAL_MODE: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"\x1b\[\?[0-9;]+[hl]").expect("terminal mode"));

/// The line typed for an agent's command: its output between a begin and a done marker that
/// carry `tag`. On Windows the done marker follows [`PLAIN_KEYS`]: another terminal's raw output
/// (a log, a test's failure text) can switch win32 input mode on in this one, every key then
/// reaches the shell as a code of some 20 characters, and the next command arrives as junk.
/// The typed line only spells the markers as format strings, so its echo never
/// matches. PowerShell's line uses no cmdlet of its own (no `Write-Output`, no
/// `Invoke-Expression`): where a module fails to load (walled Windows PowerShell on ARM64 said
/// "The term 'Write-Output' is not recognized") the done marker still prints, so the command
/// ends at once with that error instead of waiting out its time limit.
pub fn wrap(shell: &str, command: &str, tag: &str, background: bool) -> String {
    wrap_to("Out-Default", shell, command, tag, background)
}

/// Where a PowerShell line's output goes. `Out-Default` leaves a program on the terminal itself.
/// Inside Windows' walls that ends git: as it exits it restores the terminal through the output
/// it has just closed, Windows stops a walled program for that, and a `git` that worked answered
/// -1073741816 (a `git pull` did nothing: the gits it starts ended the same way). `Out-Host`
/// hands git a pipe, which it leaves alone.
fn sink(walled: bool, command: &str) -> &'static str {
    static GIT: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r#"(?i)(^|[^\w.-])git(\.exe)?([\s"');|]|$)"#).expect("git"));
    if cfg!(windows) && walled && GIT.is_match(command) { "Out-Host" } else { "Out-Default" }
}

fn wrap_to(sink: &str, shell: &str, command: &str, tag: &str, background: bool) -> String {
    let cmd = command.trim_end_matches(['\r', '\n']);
    let end = enter(shell);
    if shell == "powershell" {
        let set = std::iter::once(PS_QUIET.to_string()).chain(AGENT_ENV.iter().map(|(k, v)| format!("$env:{k} = '{v}';"))).collect::<Vec<_>>().join(" ");
        if background {
            return format!("{set} try {{ . ([scriptblock]::Create({})) | {sink} }} {PS_WHY} finally {{ (\"__DUCKY_{{0}}__\" -f \"BGDONE_{tag}\") }}{end}", ps_literal(cmd));
        }
        // `Out-Default` (built in, no module) draws the output before the done marker, as
        // `Invoke-Expression` did: a table's last row no longer runs into the marker.
        let run = format!("$__duckyOk = $false; . ([scriptblock]::Create({} + \"`n`$__duckyOk = `$?\")) | {sink}", ps_literal(cmd));
        // `finally`: an error that ends the whole line (a host error) still prints the done
        // marker, so the command ends at once instead of waiting for its time limit.
        let (plain, escape) = if cfg!(windows) { (format!("{{1}}{PLAIN_KEYS}"), ", [char]27") } else { (String::new(), "") };
        return format!(
            "(\"__DUCKY_{{0}}__\" -f \"BEGIN_{tag}\"); {set} $global:LASTEXITCODE = 0; try {{ {run} }} {PS_WHY} finally {{ \
             (\"{plain}__DUCKY_DONE_{tag}__{{0}}__\" -f $(if ($LASTEXITCODE) {{ $LASTEXITCODE }} elseif ($__duckyOk) {{ 0 }} else {{ 1 }}){escape}) }}{end}"
        );
    }
    let env = AGENT_ENV.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join(" ");
    let run = format!("{env} eval {}", sh_quote(cmd));
    if background {
        // The end mark, also after an `exit` in the command: until it shows, the command runs.
        return format!("(trap 'printf \"__DUCKY_%s__\\n\" BGDONE_{tag}' EXIT; {run}) &{end}");
    }
    let plain = if cfg!(windows) { format!("\\033{PLAIN_KEYS}") } else { String::new() };
    format!("printf '__DUCKY_%s__\\n' BEGIN_{tag}; {run}; printf '{plain}__DUCKY_DONE_{tag}__%s__\\n' $?{end}")
}

#[derive(Default)]
struct State {
    ring: Ring,
    /// Characters kept since the start, the ring's dropped ones too: a reader's mark.
    written: usize,
    busy: bool,
    /// When the waited command's own time limit is over; 0 without one.
    busy_until: f64,
    alive: bool,
    exit_code: Option<i64>,
    /// Everything the pty printed is in the ring: its reader ended.
    read_all: bool,
    run_tag: String,
    /// The current run's exit code once its done marker showed up.
    done: Option<i64>,
    /// The end of the last output: a done marker can be split across two reads.
    scan: String,
    last_activity: f64,
    /// An agent's background command was typed here and may still run.
    ran_background: bool,
    /// Tags of background runs whose end mark has not shown up yet.
    bg_tags: HashSet<String>,
    /// Processes under the shell before its first background command: not that command's.
    bg_before: HashSet<i64>,
    /// When the latest background command was typed.
    bg_typed_at: f64,
    /// Processes under the shell right before the latest foreground command started.
    cmd_before: Option<HashSet<i64>>,
    /// Git Bash's winpty aliases were dropped for agent commands.
    winpty_dropped: bool,
    /// A background test or build run put the terminal at idle priority until it ends.
    bg_idle: bool,
    /// When win32 input mode was last switched off before keys.
    plain_at: Option<Instant>,
}

/// [`State::busy_until`] of a command that starts now.
fn limit_over_at(timeout_s: f64) -> f64 {
    if timeout_s > 0.0 { now() + timeout_s } else { 0.0 }
}

type Writer = Arc<Mutex<Option<Box<dyn Write + Send>>>>;
type BusyCallback = Arc<dyn Fn(bool) + Send + Sync>;

pub struct Session {
    pub id: String,
    /// The label its commands are wrapped for (`bash`, `powershell`, ...).
    pub shell: String,
    /// The shell that really runs, as answers and the terminal list name it ([`shown_shell`]).
    pub shown: String,
    pub cwd: String,
    pub title: String,
    pub hidden: bool,
    pub agent: bool,
    pub owner: String,
    pub pid: u32,
    /// No shell: the terminal's own process is the one command it runs ([`Session::run_own`]).
    pub own: bool,
    /// Started inside the sandbox walls (its program is Ducky's walls helper).
    walled: bool,
    /// The Linux box its shell runs in (`ducky-<chat>`). What runs there is no process of this PC:
    /// `pid` is the Podman client.
    boxed: Option<String>,
    /// `pid` is Git Bash's launcher, not the shell ([`super::shells::is_launcher`]).
    launcher: bool,
    /// An agent's terminal: its shell's job, in the memory budget agent terminals share
    /// (`resource_guard`). The person's own terminals have none.
    guard: Option<Arc<Guard>>,
    /// Windows' console program behind the pty, held to a cap of its own.
    console: Option<ConsoleHost>,
    state: Mutex<State>,
    changed: Notify,
    /// The pty's input; None once the shell ended. Written from `spawn_blocking`.
    writer: Writer,
    /// Keeps writes in the order they were asked for.
    write_order: tokio::sync::Mutex<()>,
    /// The pty itself, for resize; dropped once the shell ended (that closes the ConPTY).
    master: Mutex<Option<Box<dyn MasterPty + Send>>>,
    /// The pty's inner end ([`plain_keys`]), dropped with `master`.
    slave: Slave,
    stop: Mutex<Option<oneshot::Sender<()>>>,
    /// Its tab's WebSocket (`panel_misc::ws::Bridge`), once the bridge listens.
    ws_url: OnceLock<String>,
    /// Optional listener notified whenever `state.busy` flips.
    on_busy: OnceLock<BusyCallback>,
}

impl Session {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Start `argv` on a new pty in `cwd`, `env` set over this process's own. The shell ends
    /// with the backend (its watch's [`EndTree`]).
    #[allow(clippy::too_many_arguments)]
    pub fn spawn(argv: &[String], shell: &str, cwd: &str, title: &str, agent: bool, hidden: bool, env: &[(String, String)]) -> Result<Arc<Session>, String> {
        Self::spawn_with_owner(argv, shell, cwd, title, agent, hidden, "", env)
    }

    /// Start `argv` on a new pty in `cwd` with an explicit `owner` label (chat title or workflow name).
    #[allow(clippy::too_many_arguments)]
    pub fn spawn_with_owner(argv: &[String], shell: &str, cwd: &str, title: &str, agent: bool, hidden: bool, owner: &str, env: &[(String, String)]) -> Result<Arc<Session>, String> {
        Self::start(argv, shell, cwd, title, agent, hidden, owner, env, false)
    }

    /// An agent's terminal whose process is `argv` itself, one command without a shell around it
    /// ([`super::simple`]). Its [`Session::run_command`] waits for that process.
    pub fn spawn_own(argv: &[String], cwd: &str, title: &str, owner: &str, env: &[(String, String)]) -> Result<Arc<Session>, String> {
        Self::start(argv, NO_SHELL, cwd, title, true, false, owner, env, true)
    }

    #[allow(clippy::too_many_arguments)]
    fn start(argv: &[String], shell: &str, cwd: &str, title: &str, agent: bool, hidden: bool, owner: &str, env: &[(String, String)], own: bool) -> Result<Arc<Session>, String> {
        let (program, args) = argv.split_first().ok_or("no shell to start")?;
        let size = PtySize { rows: ROWS, cols: COLS, pixel_width: 0, pixel_height: 0 };
        let (pty, console) = resource_guard::with_console_host(|| portable_pty::native_pty_system().openpty(size).map_err(|error| error.to_string()))?;
        let mut command = CommandBuilder::new(program);
        command.args(args);
        command.cwd(cwd);
        for (key, value) in env {
            command.env(key, value);
        }
        let has = |name: &str| env.iter().any(|(key, _)| key == name) || std::env::var_os(name).is_some();
        if !cfg!(windows) && !has("TERM") {
            command.env("TERM", "xterm-256color"); // a desktop app often has none; the tab is an xterm.js
        }
        if cfg!(windows) && shell == "bash" && !has("PROMPT_COMMAND") {
            // Runs once, before the first prompt, after the profile scripts made the aliases.
            command.env("PROMPT_COMMAND", format!("{DROP_WINPTY}; unset PROMPT_COMMAND"));
        }
        ctrl_c_on_for_children();
        let child = pty.slave.spawn_command(command).map_err(|error| error.to_string())?;
        let slave = if cfg!(windows) {
            Some(pty.slave)
        } else {
            drop(pty.slave); // the shell holds its end: its exit ends the output
            None
        };
        let reader = pty.master.try_clone_reader().map_err(|error| error.to_string())?;
        let writer = pty.master.take_writer().map_err(|error| error.to_string())?;
        let title: String = if title.trim().is_empty() { shell.to_string() } else { title.trim().chars().take(80).collect() };
        let owner: String = owner.trim().chars().take(80).collect();
        let pid = child.process_id().unwrap_or_default();
        let guard = if agent { resource_guard::for_agent_shell(pid) } else { None };
        let (stop, stopped) = oneshot::channel();
        let session = Arc::new(Session {
            id: hex_id(12),
            shell: shell.to_string(),
            shown: shown_shell(shell, argv),
            cwd: cwd.to_string(),
            title,
            hidden,
            agent,
            owner,
            pid,
            own,
            walled: argv.get(1).is_some_and(|word| word == crate::sandbox::walls::wrapper::HELPER),
            boxed: crate::sandbox::vm::shell::box_of(argv).map(String::from),
            launcher: super::shells::is_launcher(program),
            guard,
            console,
            state: Mutex::new(State { alive: true, last_activity: now(), ..State::default() }),
            changed: Notify::new(),
            writer: Arc::new(Mutex::new(Some(writer))),
            write_order: tokio::sync::Mutex::new(()),
            master: Mutex::new(Some(pty.master)),
            slave: Arc::new(Mutex::new(slave)),
            stop: Mutex::new(Some(stop)),
            ws_url: OnceLock::new(),
            on_busy: OnceLock::new(),
        });
        let reading = Arc::clone(&session);
        std::thread::Builder::new().name(format!("pty-{}", session.id)).spawn(move || read(reading, reader)).map_err(|error| error.to_string())?;
        tokio::spawn(watch(Arc::clone(&session), child, stopped));
        Ok(session)
    }

    /// Register a callback fired whenever `state.busy` transitions.
    pub(crate) fn set_on_busy(&self, cb: BusyCallback) {
        let _ = self.on_busy.set(cb);
    }

    fn emit_busy(&self, busy: bool) {
        if let Some(cb) = self.on_busy.get() {
            cb(busy);
        }
    }

    /// The tab's size: `cols` 20..500, `rows` 5..200.
    pub fn resize(&self, cols: u16, rows: u16) -> Result<(), String> {
        let size = PtySize { cols: cols.clamp(20, 500), rows: rows.clamp(5, 200), pixel_width: 0, pixel_height: 0 };
        let master = self.master.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        master.as_ref().ok_or("the terminal's shell has ended")?.resize(size).map_err(|error| error.to_string())
    }

    /// Output arrived: kept, and a done marker for the current run noted.
    fn keep(&self, text: &str) {
        let mut state = self.state();
        state.ring.keep(text);
        state.written += text.chars().count();
        state.last_activity = now();
        let scan = format!("{}{text}", state.scan);
        if !state.bg_tags.is_empty() {
            for ended in BG_DONE.captures_iter(&scan) {
                state.bg_tags.remove(&ended[1]);
            }
        }
        if state.busy && state.done.is_none() {
            let tag = state.run_tag.clone();
            state.done = DONE.captures_iter(&scan).find(|m| m[1] == tag).and_then(|m| m[2].parse().ok());
        }
        state.scan = super::output::tail_chars(&scan, 128).to_string();
        drop(state);
        self.changed.notify_waiters();
    }

    pub fn is_alive(&self) -> bool {
        self.state().alive
    }

    pub fn is_busy(&self) -> bool {
        self.state().busy
    }

    /// A waited command runs here and its own time limit isn't over at `at`: it ends by itself,
    /// however long it prints nothing.
    pub fn in_its_time(&self, at: f64) -> bool {
        let state = self.state();
        state.busy && at < state.busy_until
    }

    /// Whether a line typed now would go to a running program instead of the shell: a waited
    /// command's, or a background one's in PowerShell, which runs it in the shell itself. In
    /// bash the prompt stays free beside one.
    pub fn is_taken(&self) -> bool {
        self.taken(&self.state())
    }

    fn taken(&self, state: &State) -> bool {
        state.busy || (state.alive && self.shell == "powershell" && !state.bg_tags.is_empty())
    }

    /// The Linux box this terminal needs up now: a command runs in it, or it is the person's own
    /// open shell.
    pub fn works_in_box(&self) -> Option<&str> {
        let boxed = self.boxed.as_deref()?;
        let state = self.state();
        (state.alive && (!self.agent || state.busy || !state.bg_tags.is_empty())).then_some(boxed)
    }

    pub fn last_activity(&self) -> f64 {
        self.state().last_activity
    }

    /// Record activity now (e.g. when an idle session is reused) so the reaper does not close it.
    pub fn touch(&self) {
        self.state().last_activity = now();
    }

    pub fn ran_background(&self) -> bool {
        self.state().ran_background
    }

    /// Whether a background command started here still runs, from one look at the processes;
    /// once none does the terminal counts as idle again. `None`: the look can't tell.
    pub fn background_alive(&self, procs: &crate::proc::Table) -> Option<bool> {
        let mut state = self.state();
        if !state.ran_background || !state.alive {
            return Some(false);
        }
        let since = now() - state.bg_typed_at;
        // A PowerShell run may have no process at all and a box's is never on this PC; elsewhere
        // one shows up soon.
        let unmarked = !state.bg_tags.is_empty() && (self.shell == "powershell" || self.boxed.is_some() || since < BG_UNSEEN_S);
        let alive = background_under(self.launcher, unmarked, &state.bg_before, procs, i64::from(self.pid), since);
        if alive == Some(false) {
            state.ran_background = false;
            state.bg_tags.clear();
            if std::mem::replace(&mut state.bg_idle, false) {
                if let Some(guard) = &self.guard {
                    guard.set_idle(false);
                }
            }
        }
        alive
    }

    /// The processes everything of this terminal hangs under: its shell and its console host.
    pub(crate) fn roots(&self) -> Vec<i64> {
        [i64::from(self.pid)].into_iter().chain(self.console.as_ref().map(|console| console.pid)).collect()
    }

    /// End the terminal's console host when it ran away ([`ConsoleHost::runaway_mb`]) and leave
    /// the reason as the terminal's last words. Whether it did: the caller closes the terminal.
    pub(crate) fn stop_runaway_console(&self, procs: &crate::proc::Table) -> bool {
        let Some((console, held)) = self.console.as_ref().and_then(|console| console.runaway_mb(procs).map(|held| (console, held))) else { return false };
        tracing::error!(session = %self.id, held_mb = held, clues = %self.runaway_clues(procs), "a terminal's console host ran away and was ended");
        self.note(&resource_guard::runaway_note(held));
        console.end();
        true
    }

    /// What this terminal was doing, for the log: [`Session::plain_keys_first`] stops the one
    /// known cause, so a runaway is a new one or a key it missed. Never its output or its
    /// commands, which can hold secrets.
    fn runaway_clues(&self, procs: &crate::proc::Table) -> String {
        let text = self.tail(RING_CHARS);
        let modes: std::collections::BTreeSet<&str> = TERMINAL_MODE.find_iter(&text).map(|code| &code.as_str()[1..]).collect();
        let shell = real_shell_pid(procs, i64::from(self.pid));
        let mut programs: Vec<String> =
            under(procs, shell).iter().chain([&shell]).filter_map(|pid| procs.get(pid)).map(|proc| format!("{} {} MB", proc.name, proc.private >> 20)).collect();
        programs.sort();
        format!(
            "shell {}, busy {}, background {}, quiet for {:.0} s, modes {modes:?}, programs {programs:?}",
            self.shell,
            self.is_busy(),
            self.ran_background(),
            now() - self.last_activity()
        )
    }

    pub fn tail(&self, max_chars: usize) -> String {
        self.state().ring.tail(max_chars)
    }

    /// A streaming reader's next piece: the output after `mark` (from [`Session::output_since`]
    /// before, 0 at first) and the new mark. What the ring already dropped is gone.
    pub(crate) fn output_since(&self, mark: usize) -> (String, usize) {
        let state = self.state();
        let new = state.written.saturating_sub(mark).min(state.ring.chars());
        (state.ring.tail(new), state.written)
    }

    /// Returns once more output was kept (or the shell ended); pair with `output_since`.
    pub(crate) async fn changed(&self) {
        self.changed.notified().await
    }

    pub fn run_tag(&self) -> String {
        self.state().run_tag.clone()
    }

    /// A line of Ducky's own in the terminal's output (not typed into the shell).
    pub fn note(&self, line: &str) {
        self.keep(&format!("\r\n{line}\r\n"));
    }

    /// End what a timed-out agent command left running under this shell (the shell stays);
    /// what that was, by name, "" when nothing was left. Call from `spawn_blocking`, right
    /// after the timeout: collapses Git Bash's launcher shim so the real shell is never killed.
    pub fn stop_left_running(&self) -> String {
        // No shell to keep: the command is the terminal.
        if self.own {
            let alive = self.is_alive();
            self.kill();
            return if alive { "the command".into() } else { String::new() };
        }
        let before = self.state().cmd_before.take();
        let procs = crate::proc::table();
        // Not up yet: nothing it could have left running.
        let Some(shell) = shell_under(&procs, i64::from(self.pid), self.launcher) else { return String::new() };
        let mut names = std::collections::BTreeSet::new();
        for root in stop_left_running_roots(&procs, shell, before.as_ref()) {
            let Some(kid) = procs.get(&root) else { continue };
            let under: Vec<String> = crate::proc::tree(&procs, kid.pid).iter().filter_map(|pid| procs.get(pid)).map(|proc| proc.name.clone()).collect();
            if crate::proc::terminate_tree(kid.pid, &kid.name) {
                names.extend(under.into_iter().filter(|name| !name.is_empty()));
            }
        }
        names.into_iter().collect::<Vec<_>>().join(", ")
    }

    /// Keys for whatever runs in the terminal: the tab's, a paste, Ctrl+C.
    pub async fn write(&self, data: &str) -> Result<(), String> {
        self.type_in(data, true).await
    }

    /// Windows: win32 input mode goes off before keys go to a command that runs in Git Bash
    /// ([`plain_keys`] says why).
    async fn plain_keys_first(&self) {
        let sure = {
            let state = self.state();
            if state.plain_at.is_some_and(|at| at.elapsed() < plain_keys::SHARED_FOR) {
                return;
            }
            state.busy || state.ran_background
        };
        let (slave, pid) = (Arc::clone(&self.slave), i64::from(self.pid));
        let done = tokio::task::spawn_blocking(move || {
            let needed = sure || plain_keys::git_bash_runs(&crate::proc::recent(), pid);
            if needed {
                plain_keys::switch_off(&slave);
            }
            needed
        });
        if done.await.unwrap_or(false) {
            self.state().plain_at = Some(Instant::now());
        }
    }

    async fn type_in(&self, data: &str, keys: bool) -> Result<(), String> {
        let _order = self.write_order.lock().await;
        if cfg!(windows) && keys {
            self.plain_keys_first().await;
        }
        let (writer, bytes) = (Arc::clone(&self.writer), data.as_bytes().to_vec());
        tokio::task::spawn_blocking(move || {
            let mut writer = writer.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let pty = writer.as_mut().ok_or_else(|| "the terminal's shell has ended".to_string())?;
            pty.write_all(&bytes).and_then(|()| pty.flush()).map_err(|error| error.to_string())
        })
        .await
        .map_err(|error| error.to_string())??;
        let mut state = self.state();
        state.last_activity = now();
        if data.contains('\x03') {
            // Ctrl+C drops the rest of the line, a background run's end mark included.
            state.bg_tags.clear();
        }
        Ok(())
    }

    /// End the shell and everything it started.
    pub fn kill(&self) {
        if let Some(stop) = self.stop.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).take() {
            let _ = stop.send(());
        }
    }

    /// The tab's WebSocket URL; "" before its bridge listens.
    pub fn ws_url(&self) -> String {
        self.ws_url.get().cloned().unwrap_or_default()
    }

    /// Set once, by the manager, when the session's bridge listens.
    pub(crate) fn set_ws_url(&self, url: String) {
        let _ = self.ws_url.set(url);
    }

    pub fn to_dict(&self) -> Value {
        let state = self.state();
        json!({
            "session_id": self.id, "shell": self.shown, "cwd": self.cwd, "title": self.title, "ws_url": self.ws_url(),
            "busy": state.busy, "alive": state.alive, "exit_code": state.exit_code, "hidden": self.hidden, "owner": self.owner,
        })
    }

    /// Type an agent command and, unless `background`, wait for its done marker.
    /// `timeout_s <= 0`: wait until the shell says done.
    pub async fn run_command(&self, command: &str, background: bool, timeout_s: f64) -> Value {
        if self.own {
            return self.run_own(command, timeout_s).await;
        }
        // Beside a background run the line is keys to it as well.
        let beside = self.ran_background();
        let wants_before = !background || !beside;
        // One look at the processes: what already runs under the shell, and, in an agent's
        // terminal, whether UEFN is open (Windows' process list, never UEFN itself).
        let (before, uefn_mb) = if wants_before || self.guard.is_some() {
            let (shell, guarded) = (i64::from(self.pid), self.guard.is_some());
            tokio::task::spawn_blocking(move || {
                let procs = crate::proc::table();
                (wants_before.then(|| under(&procs, shell)), if guarded { resource_guard::uefn_mb_now(&procs) } else { 0 })
            })
            .await
            .unwrap_or_else(|_| (wants_before.then(HashSet::new), 0))
        } else {
            (None, 0)
        };
        let peak_before = self.guard.as_ref().map_or(0, |guard| guard.peak_mb());
        let (wrapped, became_busy, idle) = {
            let mut state = self.state();
            // Background too: its text would go to whatever the running command waits on.
            if self.taken(&state) {
                return json!({"ok": false, "error": "session busy", "hint": "Wait for the current command or open another terminal."});
            }
            // A test or build run beside UEFN runs at idle priority, so UEFN keeps the CPU.
            let idle = !state.bg_idle && self.guard.as_ref().is_some_and(|guard| resource_guard::idle_beside_uefn(true, command, uefn_mb) && guard.set_idle(true));
            state.bg_idle |= idle && background;
            let mut became_busy = false;
            if !background {
                state.run_tag = hex_id(8);
                became_busy = !state.busy;
                state.busy = true;
                state.busy_until = limit_over_at(timeout_s);
                state.done = None;
                state.scan.clear();
                state.cmd_before = before.clone();
            }
            if let Some(before) = before.filter(|_| background && !state.ran_background) {
                state.bg_before = before;
            }
            state.ran_background |= background;
            if background {
                state.bg_typed_at = now();
            }
            let tag = if background { hex_id(8) } else { state.run_tag.clone() };
            if background {
                state.bg_tags.insert(tag.clone());
            }
            // eval reads the command after this, so the aliases are gone for it already.
            let first = cfg!(windows) && self.shell == "bash" && !std::mem::replace(&mut state.winpty_dropped, true);
            (format!("{}{}", if first { format!("{DROP_WINPTY}; ") } else { String::new() }, wrap_to(sink(self.walled, command), &self.shell, command, &tag, background)), became_busy, idle)
        };
        let back_to_normal = || {
            if let Some(guard) = self.guard.as_ref().filter(|_| idle) {
                guard.set_idle(false);
            }
        };
        if became_busy {
            self.emit_busy(true);
        }
        // A window the command opens while the agent waits on it never takes the person's focus.
        let _focus = (!background).then(super::focus_guard::NoFocusSteal::hold);
        if let Err(error) = self.type_in(&wrapped, beside).await {
            let cleared = {
                let mut state = self.state();
                if background && idle {
                    state.bg_idle = false;
                }
                std::mem::replace(&mut state.busy, false)
            };
            if cleared {
                self.emit_busy(false);
            }
            back_to_normal();
            // A shell that is gone says why in its exit code and its last words. (No
            // `exit_code` field: that is a finished command's.)
            let code = self.state().exit_code;
            let error = code.map_or(error.clone(), |code| format!("{error} (exit code {code})"));
            return json!({"ok": false, "error": error, "output_tail": self.tail(2000)});
        }
        if background {
            return json!({"ok": true, "status": "running"});
        }
        let limit = (timeout_s > 0.0).then(|| Duration::from_secs_f64(timeout_s.max(1.0)));
        let finished = match limit {
            Some(limit) => tokio::time::timeout(limit, self.until_done()).await.ok(),
            None => Some(self.until_done().await),
        };
        back_to_normal();
        let output = || agent_command_output(&self.tail(RING_CHARS), &self.run_tag());
        let cleared = {
            let mut state = self.state();
            let was = std::mem::replace(&mut state.busy, false);
            if finished.is_some() {
                state.cmd_before = None;
            }
            was
        };
        if cleared {
            self.emit_busy(false);
        }
        let mut ran = match finished {
            None => json!({"ok": false, "error": "command timed out", "output_tail": output()}),
            Some(None) => {
                let (out, code) = (output(), self.state().exit_code);
                json!({"ok": false, "error": shell_ended(&self.shell, code, &out), "output_tail": out})
            }
            Some(Some(code)) => json!({"ok": true, "exit_code": code, "output_tail": output()}),
        };
        // Windows refused the command more memory: the agent runs less at once instead of retrying.
        if let Some(hint) = self.guard.as_ref().and_then(|guard| resource_guard::watched_hint(guard, peak_before)) {
            ran["hint"] = json!(hint);
        }
        ran
    }

    /// [`Session::run_command`] of a terminal without a shell ([`Session::spawn_own`]): its
    /// process runs since the terminal opened, so this waits for its end. The same answer.
    async fn run_own(&self, command: &str, timeout_s: f64) -> Value {
        let peak_before = self.guard.as_ref().map_or(0, |guard| guard.peak_mb());
        let uefn_mb = if self.guard.is_some() { tokio::task::spawn_blocking(|| resource_guard::uefn_mb_now(&crate::proc::table())).await.unwrap_or(0) } else { 0 };
        if let Some(guard) = self.guard.as_ref().filter(|_| resource_guard::idle_beside_uefn(true, command, uefn_mb)) {
            guard.set_idle(true);
        }
        let became_busy = {
            let mut state = self.state();
            let alive = state.alive;
            state.busy_until = limit_over_at(timeout_s);
            !std::mem::replace(&mut state.busy, alive) && alive
        };
        if became_busy {
            self.emit_busy(true);
        }
        // A window the command opens while the agent waits on it never takes the person's focus.
        let _focus = super::focus_guard::NoFocusSteal::hold();
        let ended = self.until(|state| !state.alive);
        let in_time = if timeout_s > 0.0 {
            tokio::time::timeout(Duration::from_secs_f64(timeout_s.max(1.0)), ended).await.is_ok()
        } else {
            ended.await;
            true
        };
        if in_time {
            // Its last words can still be on their way from the pty.
            let _ = tokio::time::timeout(Duration::from_secs(2), self.until(|state| state.read_all)).await;
        }
        if std::mem::replace(&mut self.state().busy, false) {
            self.emit_busy(false);
        }
        let output = agent_command_output(&self.tail(RING_CHARS), "");
        let code = self.state().exit_code;
        let mut ran = match code {
            _ if !in_time => json!({"ok": false, "error": "command timed out", "output_tail": output}),
            Some(code) => json!({"ok": true, "exit_code": code, "output_tail": output}),
            None => json!({"ok": false, "error": "The command ended without an exit code.", "output_tail": output}),
        };
        if let Some(hint) = self.guard.as_ref().and_then(|guard| resource_guard::watched_hint(guard, peak_before)) {
            ran["hint"] = json!(hint);
        }
        ran
    }

    /// Returns once `seen` holds.
    async fn until(&self, seen: impl Fn(&State) -> bool) {
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if seen(&self.state()) {
                return;
            }
            changed.await;
        }
    }

    /// The run's exit code, or `None` when the shell ended first.
    async fn until_done(&self) -> Option<i64> {
        self.until(|state| state.done.is_some() || !state.alive).await;
        self.state().done
    }
}

/// Windows: a child starts with Ctrl+C on. Ducky's launchers start it with
/// CREATE_NEW_PROCESS_GROUP, which makes a process ignore Ctrl+C, and every shell inherited
/// that: Ctrl+C never stopped anything in a terminal (Oct 22 2026). The backend has no console
/// of its own, so it never gets a Ctrl+C itself.
fn ctrl_c_on_for_children() {
    #[cfg(windows)]
    // SAFETY: a null handler with FALSE only clears this process's ignore-Ctrl+C flag.
    unsafe {
        windows_sys::Win32::System::Console::SetConsoleCtrlHandler(None, 0);
    }
}

/// Read the pty into the ring until it closes (on its own thread: the read blocks). Each read
/// is 64 KB at most, so a fast writer is held back by the pty itself, never by memory.
///
/// A ConPTY opened to inherit the cursor first asks where it is (`ESC[6n`) and prints
/// nothing until answered: an agent's terminal has no tab to answer, so the first ask is
/// answered here and kept out of the output (a tab that answered too would type junk).
fn read(session: Arc<Session>, mut pipe: Box<dyn Read + Send>) {
    const CURSOR_QUERY: &str = "\x1b[6n";
    let (mut decoder, mut buffer, mut answered) = (Decoder::default(), vec![0u8; 64 * 1024], false);
    loop {
        match pipe.read(&mut buffer) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let mut text = decoder.push(&buffer[..n]);
                if !answered && text.contains(CURSOR_QUERY) {
                    answered = true;
                    text = text.replacen(CURSOR_QUERY, "", 1);
                    if let Some(writer) = session.writer.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).as_mut() {
                        let _ = writer.write_all(b"\x1b[1;1R").and_then(|()| writer.flush());
                    }
                }
                session.keep(&text);
            }
        }
    }
    session.state().read_all = true;
    session.changed.notify_waiters();
}

/// The shell's whole tree ends when its watch is dropped unfinished (the runtime shutting
/// down): ending only Git Bash's launcher leaves the bash under it holding the pty, and the
/// runtime's blocking wait never returns, so the process never exits. The shell itself ends
/// through its pty killer: an interactive sh ignores the plain `kill` (SIGTERM), so a Linux
/// test that failed before its own `kill()` hung forever (Dec 2026).
struct EndTree(i64, Box<dyn portable_pty::ChildKiller + Send + Sync>);

impl Drop for EndTree {
    fn drop(&mut self) {
        if self.0 == 0 {
            return;
        }
        let procs = crate::proc::table();
        if let Some(name) = procs.get(&self.0).map(|proc| proc.name.clone()) {
            crate::proc::terminate_tree(self.0, &name);
        }
        let _ = self.1.kill();
    }
}

/// Wait for the shell to end, or end it (and its tree) when asked.
async fn watch(session: Arc<Session>, child: Box<dyn portable_pty::Child + Send + Sync>, stop: oneshot::Receiver<()>) {
    let mut guard = EndTree(i64::from(session.pid), child.clone_killer());
    let mut killer = child.clone_killer();
    let mut waiting = tokio::task::spawn_blocking(move || {
        let mut child = child;
        // Windows exit codes can be negative (an NTSTATUS).
        child.wait().ok().map(|status| i64::from(status.exit_code() as i32))
    });
    let code = tokio::select! {
        code = &mut waiting => code.ok().flatten(),
        _ = stop => {
            let pid = i64::from(session.pid);
            // The shell's children first: a test run it started must not outlive it.
            let _ = tokio::task::spawn_blocking(move || {
                let procs = crate::proc::table();
                if let Some(name) = procs.get(&pid).map(|proc| proc.name.clone()) {
                    crate::proc::terminate_tree(pid, &name);
                }
            })
            .await;
            let _ = killer.kill();
            waiting.await.ok().flatten()
        }
    };
    guard.0 = 0;
    *session.writer.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
    // Closing the pty ends the reader (a ConPTY gives no end of output until it is closed).
    let master = session.master.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).take();
    let slave = session.slave.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).take();
    let _ = tokio::task::spawn_blocking(move || drop((master, slave))).await;
    let cleared = {
        let mut state = session.state();
        state.alive = false;
        let was = std::mem::replace(&mut state.busy, false);
        state.exit_code = code;
        was
    };
    if cleared {
        session.emit_busy(false);
    }
    session.changed.notify_waiters();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_typed_line_spells_its_markers_so_its_echo_never_matches() {
        let line = wrap("bash", "echo 'hi' # note", "ab12cd34", false);
        assert_eq!(
            line,
            format!(
                "printf '__DUCKY_%s__\\n' BEGIN_ab12cd34; GIT_PAGER=cat GH_PAGER=cat GIT_EDITOR=true GH_PROMPT_DISABLED=1 eval 'echo '\"'\"'hi'\"'\"' # note'; printf '{}__DUCKY_DONE_ab12cd34__%s__\\n' $?{}",
                if cfg!(windows) { "\\033[?9001l" } else { "" },
                enter("bash")
            )
        );
        assert!(!DONE.is_match(&line));
        let ps = wrap("powershell", "Write-Host ‘x’", "ab", false);
        assert!(ps.contains("'Write-Host ‘‘x’’'") && ps.contains("-f \"BEGIN_ab\"") && !ps.contains("__DUCKY_BEGIN_ab__"));
        let bg = wrap("bash", "sleep 5", "ab12", true);
        assert_eq!(bg, format!("(trap 'printf \"__DUCKY_%s__\\n\" BGDONE_ab12' EXIT; GIT_PAGER=cat GH_PAGER=cat GIT_EDITOR=true GH_PROMPT_DISABLED=1 eval 'sleep 5') &{}", enter("bash")));
        assert!(!BG_DONE.is_match(&bg), "its echo is no end mark");
        assert!(ps.ends_with(enter("powershell")));
        // No progress bar is drawn, and the done marker is printed even when the line is cut short.
        let (quiet, body, done) = (ps.find(PS_QUIET).unwrap(), ps.find("[scriptblock]::Create(").unwrap(), ps.find(if cfg!(windows) { " finally { (\"{1}[?9001l__DUCKY_DONE_ab__" } else { " finally { (\"__DUCKY_DONE_ab__" }).unwrap());
        assert!(quiet < body && body < done, "{ps}");
        let bg = wrap("powershell", "x", "t", true);
        assert!(bg.contains(PS_QUIET) && !BG_DONE.is_match(&bg));
        // Why the line stopped is written before the mark, in both forms.
        for (line, mark) in [(&ps, "DONE_ab__"), (&bg, "BGDONE_t")] {
            let (run, why) = (line.find("| Out-Default } catch {").expect("the output first"), line.find(PS_WHY).expect("the reason"));
            assert!(run < why && line[why + PS_WHY.len()..].starts_with(" finally { (") && why < line.find(mark).unwrap(), "{line}");
        }
        // No module cmdlet: a PowerShell whose Utility module won't load still prints both markers.
        for line in [&ps, &bg] {
            assert!(!line.contains("Write-Output") && !line.contains("Invoke-Expression"), "{line}");
        }
        assert_eq!(sh_quote("plain-word_1.txt"), "plain-word_1.txt");
    }

    /// Every command both ways: typed into a PowerShell, and started without one.
    #[cfg(windows)]
    #[tokio::test]
    async fn a_simple_command_answers_the_same_with_and_without_a_shell() {
        let dir = std::env::temp_dir().join(format!("ducky-both-ways-{}", crate::api::uuid4()));
        std::fs::create_dir_all(&dir).unwrap();
        // Prints each argument's characters as numbers (the console's code page can't change
        // those) and ends with the first one's number.
        std::fs::write(dir.join("say.ps1"), "foreach ($a in $args) { '[' + (($a.ToCharArray() | ForEach-Object { [int]$_ }) -join ',') + ']' }\r\nexit [int]$args[0]\r\n").unwrap();
        let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
        let say = format!(r"{root}\System32\WindowsPowerShell\v1.0\powershell.exe -NoProfile -NoLogo -NonInteractive -ExecutionPolicy Bypass -File say.ps1");
        let arguments = [
            "0", "3", "0 one", "0 one two three", "1 a-b_c", "0 'two words'", "0 \"two words\"", "0 'a  b   c'", "0 100", "0 '100%'",
            "0 '%PATH%'", "0 'a&b'", "0 'a|b'", "0 'a;b'", "0 'a>b'", "0 '$env:PATH'", "0 '(1+1)'", "0 'a,b'", "0 'a^b'", "0 '!x!'",
            "0 größe", "0 'größe ü'", "0 'żółć'", "0 sub/dir", r"0 sub\dir", r"0 'C:\Program Files\x'", "0 name=value", "0 '{a}'", "0 '@x'", "7 'last one'",
        ];
        assert_eq!(arguments.len(), 30);
        let cwd = dir.to_string_lossy().into_owned();
        let shell = super::super::shells::resolve_shell("powershell", true).unwrap();
        let typed = Session::spawn(&shell, "powershell", &cwd, "both", true, false, &[]).unwrap();
        for argument in arguments {
            let command = format!("{say} {argument}");
            let argv = super::super::simple::program(&command, &dir, std::ffi::OsStr::new("")).unwrap_or_else(|| panic!("{argument} needs no shell"));
            let own = Session::spawn_own(&argv, &cwd, "both", "", &[]).unwrap();
            let (with, without) = (typed.run_command(&command, false, 60.0).await, own.run_command(&command, false, 60.0).await);
            assert_eq!((&with["exit_code"], &with["output_tail"]), (&without["exit_code"], &without["output_tail"]), "{argument}: {with} {without}");
            assert_eq!(without["exit_code"].as_i64(), argument.split(' ').next().and_then(|code| code.parse().ok()), "{without}");
        }
        typed.kill();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn only_a_walled_line_that_calls_git_is_piped() {
        let here = if cfg!(windows) { "Out-Host" } else { "Out-Default" };
        for line in ["git status", "cd a; git pull --rebase", "if ($?) {git push}", "& 'C:\\t\\cmd\\git.exe' log", "GIT"] {
            assert_eq!((sink(true, line), sink(false, line)), (here, "Out-Default"), "{line}");
        }
        for line in ["npm ci", "cat .git/config", "cat .gitignore", "python digit.py", "cd my-git", "github"] {
            assert_eq!(sink(true, line), "Out-Default", "{line}");
        }
        for background in [false, true] {
            assert!(wrap_to("Out-Host", "powershell", "git log", "t", background).contains(")) | Out-Host }"));
            assert!(wrap("powershell", "git log", "t", background).contains(")) | Out-Default }"));
        }
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn a_failed_powershell_line_says_why_once() {
        let cwd = std::env::temp_dir().to_string_lossy().into_owned();
        let shell = super::super::shells::resolve_shell("powershell", true).unwrap();
        let typed = Session::spawn(&shell, "powershell", &cwd, "why", true, false, &[]).unwrap();
        for (line, code, why) in [
            ("nosuchprogram", 1, "'nosuchprogram' is not recognized"),
            ("a && b", 1, "is not a valid statement separator"),
            ("throw 'x-y'", 1, "FullyQualifiedErrorId : x-y"),
            ("cmd /c exit 3; throw 'late'", 3, "FullyQualifiedErrorId : late"),
            // Said before, and still said once.
            ("Get-Item C:\\nosuchfile-ducky", 1, "Cannot find path"),
            ("cmd /c exit 3", 3, ""),
            ("'fine'", 0, "fine"),
        ] {
            let ran = typed.run_command(line, false, 60.0).await;
            let said = ran["output_tail"].as_str().unwrap_or_default();
            assert_eq!(ran["exit_code"], code, "{line}: {ran}");
            assert!(why.is_empty() || said.matches(why).count() == 1, "{line}: {said}");
            assert!(!said.contains("__duckyOk") && !said.contains("scriptblock"), "Ducky's own line shows: {said}");
        }
        typed.kill();
    }

    #[tokio::test]
    async fn a_command_without_a_shell_is_stopped_at_its_time() {
        let argv: Vec<String> = if cfg!(windows) { vec!["powershell".into(), "-NoProfile".into(), "-Command".into(), "Start-Sleep 60".into()] } else { vec!["sleep".into(), "60".into()] };
        let cwd = std::env::temp_dir().to_string_lossy().into_owned();
        let session = Session::spawn_own(&argv, &cwd, "own", "", &[]).unwrap();
        assert_eq!(session.shown, NO_SHELL);
        let ran = session.run_command("sleep 60", false, 1.0).await;
        assert_eq!(ran["error"], "command timed out", "{ran}");
        assert!(!session.is_busy());
        assert_eq!(session.stop_left_running(), "the command");
        tokio::time::timeout(Duration::from_secs(20), session.until(|state| !state.alive)).await.expect("it ends whole");
    }

    #[test]
    fn a_bash_that_runs_sh_is_named_sh() {
        let words = |w: &[&str]| w.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(shown_shell("bash", &words(&["/usr/bin/env", "sh", "-i"])), "sh");
        assert_eq!(shown_shell("bash", &words(&["/bin/bash", "--noprofile", "--norc"])), "bash");
        assert_eq!(shown_shell("bash", &words(&[r"C:\Program Files\Git\bin\bash.exe", "--login"])), "bash");
        assert_eq!(shown_shell("powershell", &words(&["powershell.exe", "-NoLogo"])), "powershell");
    }

    fn procs(rows: &[(i64, i64)]) -> crate::proc::Table {
        rows.iter().map(|&(pid, ppid)| (pid, crate::proc::Proc { pid, ppid, ..Default::default() })).collect()
    }

    fn named_procs(rows: &[(i64, i64, &str, f64)]) -> crate::proc::Table {
        rows.iter()
            .map(|&(pid, ppid, name, started)| (pid, crate::proc::Proc { pid, ppid, name: name.into(), started, ..Default::default() }))
            .collect()
    }

    #[test]
    fn a_shell_that_ended_first_says_its_exit_code_and_last_words() {
        let why = shell_ended("powershell", Some(-1_073_741_502), "sandbox walls: backend_error: C:\\Users\\kim\\x failed\n");
        assert_eq!(why, "The terminal's shell ended before the command finished (powershell exited 0xC0000142; it wrote: sandbox walls: backend_error: ~\\x failed).");
        assert!(shell_ended("sh", Some(1), "").ends_with("(sh exited 1 and wrote nothing)."));
    }

    #[test]
    fn a_walled_shell_is_found_under_the_walls_helper() {
        let helper = crate::sandbox::walls::CONSOLE_HELPER;
        // Idle walled terminal: helper (10) -> helper inside the walls (20) -> powershell (30).
        let idle = named_procs(&[(10, 1, helper, 10.0), (11, 10, "conhost.exe", 10.0), (20, 10, helper, 10.1), (30, 20, "powershell.exe", 10.2)]);
        assert_eq!(real_shell_pid(&idle, 10), 30);
        assert!(stop_left_running_roots(&idle, 10, None).is_empty(), "the shell itself is never a leftover");
        // A command under it: the shell stays the shell, the command is what a timeout stops.
        let mut busy = idle.clone();
        busy.extend(named_procs(&[(40, 30, "python.exe", 12.0)]));
        assert_eq!(real_shell_pid(&busy, 10), 30);
        assert_eq!(stop_left_running_roots(&busy, 10, None), vec![40]);
        // Only the helper is stepped through: a plain shell's one command is not taken for the shell.
        let plain = named_procs(&[(50, 1, "powershell.exe", 10.0), (52, 50, "python.exe", 12.0)]);
        assert_eq!(real_shell_pid(&plain, 50), 50);
        assert!(is_walls_helper(&helper.to_lowercase()) && !is_walls_helper("") && !is_walls_helper("powershell.exe"));
    }

    #[test]
    fn a_linux_walled_shell_is_found_under_bwrap_and_its_network() {
        // As a walled terminal runs on Linux (WSL, Dec 2026): helper -> sh -> slirp4netns, and
        // helper -> bwrap -> bwrap -> sh (MXC's runner) -> bash.
        let helper = crate::sandbox::walls::CONSOLE_HELPER;
        let idle = named_procs(&[
            (594, 1, helper, 10.0),
            (632, 594, "sh", 10.1),
            (634, 594, "bwrap", 10.1),
            (635, 634, "bwrap", 10.2),
            (637, 632, "slirp4netns", 10.2),
            (643, 635, "sh", 10.3),
            (644, 643, "bash", 10.4),
        ]);
        assert_eq!(real_shell_pid(&idle, 594), 644, "the shell, not the walls around it");
        assert!(non_console_children(&idle, real_shell_pid(&idle, 594)).is_empty(), "an idle walled shell runs nothing");
        assert!(stop_left_running_roots(&idle, 594, None).is_empty(), "a timeout never stops the walls themselves");
        let mut busy = idle.clone();
        busy.extend(named_procs(&[(700, 644, "cargo", 12.0)]));
        assert_eq!(stop_left_running_roots(&busy, 594, None), vec![700]);
        // The person's own `sh` under MXC's runner is the shell.
        let own_sh = named_procs(&[(1, 0, helper, 1.0), (2, 1, "bwrap", 1.1), (3, 2, "bwrap", 1.2), (4, 3, "sh", 1.3), (5, 4, "sh", 1.4)]);
        assert_eq!(real_shell_pid(&own_sh, 1), 5);
    }

    #[test]
    fn real_shell_pid_and_stop_left_running_preserve_git_bash_shim() {
        // Idle Git Bash: Git\bin\bash.exe (10) -> Git\usr\bin\bash.exe (20) + conhost.exe (21).
        let idle = named_procs(&[(10, 1, "bash.exe", 10.0), (20, 10, "bash.exe", 10.1), (21, 10, "conhost.exe", 10.0)]);
        assert_eq!(real_shell_pid(&idle, 10), 20);
        assert!(stop_left_running_roots(&idle, 10, None).is_empty());

        // Timed-out command: bash.exe (10) -> bash.exe (20) -> cargo.exe (30) -> rustc.exe (31).
        let busy = named_procs(&[
            (10, 1, "bash.exe", 10.0),
            (20, 10, "bash.exe", 10.1),
            (21, 10, "conhost.exe", 10.0),
            (30, 20, "cargo.exe", 15.0),
            (31, 30, "rustc.exe", 16.0),
        ]);
        assert_eq!(real_shell_pid(&busy, 10), 20);
        // Without a before-snapshot, only the command root (30) is targeted — never bash (20).
        assert_eq!(stop_left_running_roots(&busy, 10, None), vec![30]);
        // With a before-snapshot containing bash (20) and conhost (21), only 30 is targeted.
        let before: HashSet<i64> = [20, 21].into();
        assert_eq!(stop_left_running_roots(&busy, 10, Some(&before)), vec![30]);
        // A subshell started by the timed-out command (bash.exe 32 under 20) is targeted when in delta.
        let subshell = named_procs(&[
            (10, 1, "bash.exe", 10.0),
            (20, 10, "bash.exe", 10.1),
            (32, 20, "bash.exe", 15.0),
        ]);
        assert_eq!(stop_left_running_roots(&subshell, 10, Some(&before)), vec![32]);
    }

    #[test]
    fn a_new_git_bash_is_not_its_own_background_command() {
        let (none, old) = (HashSet::new(), 60.0);
        let alive = |rows: &[(i64, i64, &str, f64)], since: f64| background_under(true, false, &none, &named_procs(rows), 10, since);
        // Typed before the launcher (10) started the real bash (20): nothing was there "before".
        let (launcher, bash, console) = ((10, 1, "bash.exe", 10.0), (20, 10, "bash.exe", 10.4), (21, 10, "conhost.exe", 10.1));
        assert_eq!(alive(&[launcher, console], old), Some(true), "the shell isn't up yet, so the command has yet to start");
        assert_eq!(alive(&[launcher, bash, console], old), Some(false), "the shell alone is no command");
        // The command: a subshell (30) of the real bash, busy with a program or with nothing to see.
        let subshell = (30, 20, "bash.exe", 11.0);
        assert_eq!(alive(&[launcher, bash, console, subshell], old), Some(true));
        assert_eq!(alive(&[launcher, bash, console, subshell, (31, 30, "python.exe", 12.0)], old), Some(true));
        assert_eq!(alive(&[launcher, bash, (22, 20, "conhost.exe", 12.0)], old), Some(false), "a console host that came late");
        assert_eq!(alive(&[launcher, bash], 0.5), Some(true), "just typed");
        assert_eq!(alive(&[], old), None, "a list without the shell can't tell");
        // No launcher (Linux, `usr\bin\bash.exe`): the first process is the shell, a bash under it a command.
        let plain = named_procs(&[(10, 1, "bash", 10.0), (20, 10, "bash", 10.4)]);
        assert_eq!(background_under(false, false, &none, &plain, 10, old), Some(true));
        // A timed-out command in a new terminal: its program goes, the shell stays.
        let procs = named_procs(&[launcher, bash, console, (40, 20, "cargo.exe", 12.0)]);
        let shell = shell_under(&procs, 10, true).unwrap();
        assert_eq!((shell, stop_left_running_roots(&procs, shell, Some(&none))), (20, vec![40]));
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn a_finished_background_command_in_a_new_git_bash_is_seen_as_finished() {
        let Some(bash) = super::super::shells::git_bash() else { return };
        let argv = super::super::shells::resolve_shell("bash", true).unwrap();
        assert!(super::super::shells::is_launcher(&bash.to_string_lossy()), "{bash:?}");
        let session = Session::spawn(&argv, "bash", ".", "", true, true, &[]).unwrap();
        // At once: the real bash is not up yet. The command leaves its shell with `exit`.
        let ran = session.run_command("sleep 1; echo gone-by-now; exit 3", true, 0.0).await;
        assert_eq!(ran["status"], "running", "{ran}");
        let until = now() + 90.0;
        while session.background_alive(&crate::proc::table()) != Some(false) {
            assert!(now() < until, "the command ended, yet its terminal still counts as running it");
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        // Never before its end, however long the shell took to come up.
        let said = session.tail(4000);
        // `{said:?}`: a terminal's raw codes, printed, would act on the terminal the test runs in.
        assert!(said.lines().any(|line| line.trim().ends_with("gone-by-now")) && BG_DONE.is_match(&said), "{said:?}");
        session.kill();
    }

    /// PowerShell runs a background command in the shell itself: a second one typed beside it
    /// went to its program (`wsl` took the whole line), never ran, and its agent was told
    /// "running" and waited for good (Dec 28 2026).
    #[tokio::test]
    async fn a_second_command_is_never_typed_into_a_background_one() {
        let (argv, label) = shell();
        let session = Session::spawn(&argv, label, ".", "", true, true, &[]).unwrap();
        let hold = if label == "powershell" { "Start-Sleep 4" } else { "sleep 4" };
        assert_eq!(session.run_command(hold, true, 0.0).await["status"], "running");
        for background in [true, false] {
            let beside = session.run_command("echo beside", background, 60.0).await;
            assert_eq!(beside["error"] == "session busy", label == "powershell", "background {background}: {beside}");
        }
        let until = now() + 60.0;
        while session.is_taken() {
            assert!(now() < until, "free again once it ended: {:?}", session.tail(2000));
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let after = session.run_command("echo after", false, 60.0).await;
        assert!(after["exit_code"] == 0 && after["output_tail"].as_str().unwrap_or_default().contains("after"), "{after}");
        session.kill();
    }

    /// A box's processes are not in the PC's list: after a minute its background command counted
    /// as ended, and the terminal was closed under it.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_command_in_a_box_is_work_until_its_end_mark() {
        // Read as a box's `podman exec … ducky-chat-1 bash -l`; in truth a plain bash.
        let argv = ["bash", "-c", "exec bash --norc", "exec", "ducky-chat-1", "bash", "-l"].map(String::from);
        let session = Session::spawn(&argv, "bash", ".", "", true, true, &[]).unwrap();
        assert_eq!(session.works_in_box(), None, "an agent's shell at its prompt");
        assert_eq!(session.run_command("sleep 3", true, 0.0).await["status"], "running");
        session.state().bg_typed_at -= 2.0 * BG_UNSEEN_S;
        let client = named_procs(&[(i64::from(session.pid), 1, "podman", 1.0)]);
        assert_eq!((session.background_alive(&client), session.works_in_box()), (Some(true), Some("ducky-chat-1")));
        let until = now() + 60.0;
        while session.works_in_box().is_some() {
            assert!(now() < until, "it ended: {:?}", session.tail(2000));
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(session.background_alive(&client), Some(false));
        let person = Session::spawn(&argv, "bash", ".", "", false, true, &[]).unwrap();
        assert_eq!(person.works_in_box(), Some("ducky-chat-1"), "the person's own shell is not ended under them");
        person.kill();
        session.kill();
    }

    #[test]
    fn only_what_a_background_command_started_keeps_its_terminal() {
        let before: HashSet<i64> = [20].into();
        // The shell 10, a process 20 that was there before, and 30 the dev server started later.
        let table = procs(&[(10, 1), (20, 10), (30, 20)]);
        let (old, shown) = (60.0, procs(&[(10, 1), (20, 10)]));
        assert_eq!(background_alive_in(true, false, &before, &table, 10, old), Some(true));
        assert_eq!(background_alive_in(true, false, &before, &shown, 10, old), Some(false));
        assert_eq!(background_alive_in(false, true, &before, &table, 10, old), Some(false));
        // Just typed, its first process not in the table yet: still running.
        assert_eq!(background_alive_in(true, false, &before, &shown, 10, 0.5), Some(true));
        assert_eq!(background_alive_in(true, false, &before, &shown, 10, BG_START_GRACE_S), Some(false));
        // A PowerShell run with no process to see still runs until its end mark.
        assert_eq!(background_alive_in(true, true, &before, &procs(&[(10, 1)]), 10, old), Some(true));
        // A process list that can't see the shell can't tell: never a reason to close.
        assert_eq!(background_alive_in(true, false, &before, &procs(&[]), 10, old), None);
        assert_eq!(BG_DONE.captures_iter("x __DUCKY_BGDONE_ab12__\r\n").map(|m| m[1].to_string()).collect::<Vec<_>>(), ["ab12"]);
    }

    #[tokio::test]
    async fn a_reader_gets_each_piece_of_output_once() {
        let (argv, label) = shell();
        let session = Session::spawn(&argv, label, ".", "", true, true, &[]).unwrap();
        // The shell writes its own prompt whenever it is up, in between too: that comes once as well.
        let times = |text: &str, piece: &str| text.matches(&format!("\r\n{piece}\r\n")).count();
        let (_, start) = session.output_since(0);
        session.note("piece-one");
        let (first, mark) = session.output_since(start);
        assert_eq!(times(&first, "piece-one"), 1, "{first:?}");
        let (between, mark) = session.output_since(mark);
        session.note("piece-two");
        let (last, _) = session.output_since(mark);
        assert_eq!((times(&last, "piece-one"), times(&last, "piece-two")), (0, 1), "{last:?}");
        let whole = session.output_since(start).0;
        let read = format!("{first}{between}{last}");
        assert!(whole.starts_with(&read), "read {read:?} of {whole:?}");
        session.kill();
    }

    fn shell() -> (Vec<String>, &'static str) {
        if cfg!(windows) {
            let ps = super::super::shells::resolve_shell("powershell", true).expect("PowerShell");
            (ps, "powershell")
        } else {
            (vec!["sh".into()], "bash")
        }
    }

    #[tokio::test]
    async fn a_command_reports_its_exit_code_and_its_own_output() {
        let (argv, label) = shell();
        let session = Session::spawn(&argv, label, ".", "", true, true, &[]).unwrap();
        let ran = session.run_command("echo first", false, 60.0).await;
        assert_eq!((ran["ok"].clone(), ran["exit_code"].clone()), (json!(true), json!(0)), "{ran}");
        assert_eq!(ran["output_tail"], "first");
        let failed = session.run_command(if label == "powershell" { "cmd /c exit 3" } else { "sh -c 'exit 3'" }, false, 60.0).await;
        assert_eq!(failed["exit_code"], 3, "{failed}");
        session.kill();
        for _ in 0..100 {
            if !session.is_alive() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(!session.is_alive());
        assert_eq!(session.write("x\n").await, Err("the terminal's shell has ended".into()));
    }

    #[tokio::test]
    async fn the_shell_is_interactive_on_a_pty_that_takes_the_tabs_size() {
        // 1.2.534 ran shells on pipes: no prompt, no resize, Ctrl+C did nothing.
        let (argv, label) = shell();
        let session = Session::spawn(&argv, label, ".", "", true, true, &[]).unwrap();
        session.resize(100, 40).unwrap();
        let (ask, want) = if label == "powershell" { ("$Host.UI.RawUI.WindowSize.Width", "100") } else { ("stty size", "40 100") };
        let ran = session.run_command(ask, false, 60.0).await;
        assert_eq!(ran["output_tail"], want, "{ran}");
        let prompt = if label == "powershell" { "PS " } else { "$ " };
        for _ in 0..100 {
            if session.tail(4000).contains(prompt) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(session.tail(4000).contains(prompt), "no prompt: {:?}", session.tail(4000));
        session.kill();
    }

    #[tokio::test]
    async fn git_bash_runs_an_agent_command_on_its_pty() {
        // The default agent shell on Windows: a login bash under ConPTY, Enter as "\r\n".
        if !cfg!(windows) || super::super::shells::git_bash().is_none() {
            return;
        }
        let argv = super::super::shells::resolve_shell("bash", true).unwrap();
        let session = Session::spawn(&argv, "bash", ".", "", true, true, &[]).unwrap();
        let ran = session.run_command("echo one && stty size", false, 60.0).await;
        assert_eq!((ran["exit_code"].clone(), ran["output_tail"].clone()), (json!(0), json!("one\n30 120")), "{ran}");
        let failed = session.run_command("false", false, 60.0).await;
        assert_eq!(failed["exit_code"], 1, "{failed}");
        session.kill();
    }

    #[tokio::test]
    async fn a_flood_of_output_stays_under_the_cap_and_other_work_goes_on() {
        let (argv, label) = shell();
        let session = Session::spawn(&argv, label, ".", "", true, true, &[]).unwrap();
        // ~100 MB of output.
        let flood = if label == "powershell" {
            "$l = 'x' * 1000; foreach ($i in 1..100000) { [Console]::Out.WriteLine($l) }"
        } else {
            "i=0; l=$(printf '%01000d' 0); while [ $i -lt 100000 ]; do echo $l; i=$((i+1)); done"
        };
        let run = { let session = Arc::clone(&session); tokio::spawn(async move { session.run_command(flood, false, 600.0).await }) };
        // Meanwhile a timer keeps its time: nothing here blocks the runtime.
        let started = std::time::Instant::now();
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(started.elapsed() < Duration::from_secs(2));
        let ran = run.await.unwrap();
        assert_eq!(ran["exit_code"], 0, "{}", ran["error"]);
        assert!(session.state().ring.chars() <= RING_CHARS);
        session.kill();
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn an_agents_command_that_asks_for_more_than_its_share_is_stopped_and_told_why() {
        let (argv, label) = shell();
        resource_guard::CAP_FOR_TESTS.with(|cap| cap.set(384));
        let agent = Session::spawn(&argv, label, ".", "", true, true, &[]).unwrap();
        resource_guard::CAP_FOR_TESTS.with(|cap| cap.set(0));
        assert_eq!(agent.guard.as_ref().map(|guard| guard.cap_mb()), Some(384));
        // Grows 4 MB at a time, as a compiler does, until Windows refuses it more.
        let grow = "$held = New-Object System.Collections.ArrayList; while ($true) { [void]$held.Add((New-Object byte[] (4MB))) }";
        let ran = agent.run_command(grow, false, 120.0).await;
        assert_ne!(ran["exit_code"], json!(0), "{ran}");
        let hint = ran["hint"].as_str().unwrap_or_default();
        assert!(hint.starts_with("This command reached Ducky's memory cap for an agent terminal"), "{ran}");
        assert!(hint.contains("Do not retry it as is"), "{hint}");
        agent.kill();
    }

    #[tokio::test]
    async fn the_persons_own_terminal_has_no_limit() {
        let (argv, label) = shell();
        resource_guard::CAP_FOR_TESTS.with(|cap| cap.set(384));
        let theirs = Session::spawn(&argv, label, ".", "", false, true, &[]).unwrap();
        resource_guard::CAP_FOR_TESTS.with(|cap| cap.set(0));
        assert!(theirs.guard.is_none());
        if label == "powershell" {
            // More than the agent's cap above, at once.
            let ran = theirs.run_command("$big = New-Object byte[] (512MB); $big.Length", false, 120.0).await;
            assert_eq!((ran["exit_code"].clone(), ran["output_tail"].clone()), (json!(0), json!("536870912")), "{ran}");
            assert!(ran.get("hint").is_none(), "{ran}");
        }
        theirs.kill();
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn each_terminals_console_host_has_its_own_cap_and_ending_it_ends_the_terminal() {
        let (argv, label) = shell();
        // An agent's and a person's: both are held.
        let (agent, theirs) = (Session::spawn(&argv, label, ".", "", true, true, &[]).unwrap(), Session::spawn(&argv, label, ".", "", false, true, &[]).unwrap());
        let pid = |session: &Session| session.console.as_ref().map(|console| (console.pid, console.cap_mb()));
        let ((first, cap), (second, their_cap)) = (pid(&agent).expect("a console host"), pid(&theirs).expect("a console host"));
        assert_ne!(first, second);
        assert_eq!((cap, their_cap), (resource_guard::CONSOLE_CAP_MB, resource_guard::CONSOLE_CAP_MB));
        let mut procs = crate::proc::table();
        assert!(!agent.stop_runaway_console(&procs), "a healthy one stays");
        agent.run_command("echo a-secret", false, 60.0).await;
        agent.keep("\u{1b}[?9001h");
        let clues = agent.runaway_clues(&crate::proc::table());
        assert!(clues.starts_with("shell powershell, busy false") && clues.contains("[?9001h") && clues.contains(" MB\"") && !clues.contains("a-secret"), "{clues:?}");
        procs.get_mut(&first).expect("it runs").private = 28_000 << 20;
        assert!(agent.stop_runaway_console(&procs) && !theirs.stop_runaway_console(&procs));
        assert!(agent.tail(2000).contains("had grown to 28000 MB"), "{:?}", agent.tail(2000));
        let until = now() + 20.0;
        while crate::proc::table().contains_key(&first) {
            assert!(now() < until, "its console host still runs");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        // The other terminal goes on.
        assert_eq!(theirs.run_command("echo still-here", false, 60.0).await["output_tail"], "still-here");
        agent.kill();
        theirs.kill();
    }

    /// Another terminal's start code, printed: [`PLAIN_KEYS`] takes it back before the next command.
    #[cfg(windows)]
    #[tokio::test]
    async fn raw_codes_printed_in_a_git_bash_leave_the_next_command_whole() {
        if super::super::shells::git_bash().is_none() {
            return;
        }
        let argv = super::super::shells::resolve_shell("bash", true).unwrap();
        let session = Session::spawn(&argv, "bash", ".", "", true, true, &[]).unwrap();
        let printed = session.run_command(r"printf '\033[?9001h'", false, 60.0).await;
        assert_eq!(printed["exit_code"], 0, "{printed}");
        let next = session.run_command("echo whole", false, 60.0).await;
        assert_eq!((next["exit_code"].clone(), next["output_tail"].clone()), (json!(0), json!("whole")), "{next}");
        session.kill();
    }

    /// Without the switch-off before the key this one key takes conhost to its cap within 2 s.
    #[cfg(windows)]
    #[tokio::test]
    async fn a_key_typed_after_a_windows_programs_raw_code_does_not_fill_the_memory() {
        if super::super::shells::git_bash().is_none() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("term-raw-{}", hex_id(8)));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("code.txt"), "\u{1b}[?9001h\r\n").unwrap();
        let argv = super::super::shells::resolve_shell("bash", true).unwrap();
        let session = Session::spawn(&argv, "bash", &dir.to_string_lossy(), "", true, true, &[]).unwrap();
        assert_eq!(session.run_command("true", false, 60.0).await["exit_code"], 0);
        let running = Arc::clone(&session);
        let run = tokio::spawn(async move { running.run_command("cmd.exe //c type code.txt; echo pri''nted; sleep 6", false, 60.0).await });
        let until = now() + 40.0;
        while !session.tail(4000).lines().any(|line| line.trim().ends_with("printed")) {
            assert!(now() < until, "{:?}", session.tail(4000));
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        session.write("a").await.unwrap();
        let (console, start, mut most) = (session.console.as_ref().expect("a console host").pid, now(), 0);
        while now() - start < 4.0 {
            most = most.max(crate::proc::table().get(&console).map_or(u64::MAX, |proc| proc.private >> 20));
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        session.kill();
        run.abort();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(most < 100, "its console host grew to {most} MB");
    }

    /// With `cmd /c` as the helper its keys turned into whole lines with echo.
    #[cfg(windows)]
    #[tokio::test]
    async fn a_program_that_reads_its_own_keys_goes_on_reading_them() {
        if super::super::shells::git_bash().is_none() {
            return;
        }
        let argv = super::super::shells::resolve_shell("bash", true).unwrap();
        let session = Session::spawn(&argv, "bash", ".", "", true, true, &[]).unwrap();
        let own = sh_quote(&std::env::current_exe().unwrap().to_string_lossy());
        let command = format!("{}=1 {own} --exact terminals::plain_keys::tests::as_a_program_that_reads_its_own_keys --nocapture", plain_keys::tests::READS_KEYS);
        let running = Arc::clone(&session);
        let run = tokio::spawn(async move { running.run_command(&command, false, 60.0).await });
        let until = now() + 40.0;
        while !session.tail(4000).contains("reads keys") {
            assert!(now() < until, "{:?}", session.tail(4000));
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        session.write("a").await.unwrap();
        let ran = run.await.unwrap();
        session.kill();
        assert_eq!(ran["exit_code"], 0, "{ran}");
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn cargo_test_runs_at_low_priority_only_while_uefn_is_open() {
        use std::sync::atomic::Ordering;
        let (argv, label) = shell();
        let agent = Session::spawn(&argv, label, ".", "", true, true, &[]).unwrap();
        let guard = agent.guard.clone().expect("an agent's terminal has a guard");
        // Its words make it a test run; it prints the shell's own priority while it runs.
        let ask = "$null = 'cargo test'; [System.Diagnostics.Process]::GetCurrentProcess().PriorityClass";
        resource_guard::UEFN_FOR_TESTS.store(8192, Ordering::SeqCst);
        let beside = agent.run_command(ask, false, 60.0).await;
        resource_guard::UEFN_FOR_TESTS.store(0, Ordering::SeqCst);
        let alone = agent.run_command(ask, false, 60.0).await;
        resource_guard::UEFN_FOR_TESTS.store(-1, Ordering::SeqCst);
        assert_eq!(beside["output_tail"], "Idle", "{beside}");
        assert_eq!(alone["output_tail"], "BelowNormal", "{alone}");
        assert!(!guard.is_idle(), "back to below normal once the run ended");
        agent.kill();
    }
}
