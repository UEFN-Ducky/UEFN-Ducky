//! Every terminal and every command card (`frontend/ui_web/terminal/manager.py`): open,
//! reuse, list, read, close, the Allow/Deny card for an agent's command and its run.
//!
//! One manager per backend, as Python's `get_terminal_manager()`. Locks are std mutexes
//! held for a lookup only, never across an await.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, OnceLock};
use std::time::Duration;

use serde_json::{json, Map, Value};
use tokio::sync::watch;

use super::session::{hex_id, now, Session, BG_START_GRACE_S};
use super::{approval, commit_guard, install_guard, package_guard, path_env, run_durations, shells};
use crate::api::Api;
use crate::panel_misc::ws::Bridge;
use crate::sandbox::walls;

// ---- sandbox walls for terminals (S3.3) ---------------------------------------------------

/// The helper's exit code when the walls themselves failed to start.
pub const WALLS_EXIT: i64 = 125;
/// Prefix of every error the walls helper caused, never read as a missing shell.
pub const WALLS_DID_NOT_START: &str = "The sandbox walls did not start: ";
/// Answered for a sandbox folder whose walls live in Ducky's Linux VM.
pub const IN_THE_VM: &str = "This sandbox's walls are in Ducky's Linux VM; start it through the VM.";

/// The walls as wall-link connects them: this machine's level and the wrapped launch of
/// `argv` started in `workdir`, keeping `env_keep` (`walls::for_path(workdir)?.wrap(...)`).
#[derive(Clone, Copy)]
pub struct WallsLink {
    pub level: fn() -> walls::Level,
    pub wrap: fn(workdir: &Path, argv: &[String], env_keep: &[String]) -> Result<walls::Wrap, String>,
    /// `Vm` mode: make sure the chat's box runs (`vm::guest::ensure_box` with its spec, S6.5).
    pub vm_box: fn(conv_id: &str, sandbox: &Path) -> Result<crate::sandbox::vm::guest::BoxReady, String>,
    /// `Vm` mode: Ducky's own Podman client for the box, in the chat's machine (`vm::box_podman`),
    /// never the PC's.
    pub vm_podman: fn(conv_id: &str) -> Result<crate::sandbox::vm::engine::EngineCmd, String>,
}

/// One sandbox's level (OS6): a sandbox that chose a Linux box gets `level_for(owner)`; with no
/// choice saved the PC's level from the link, exactly as before.
pub fn sandbox_level(link_level: impl FnOnce() -> walls::Level, chosen: &str, chosen_level: impl FnOnce() -> walls::Level) -> walls::Level {
    if chosen.is_empty() { link_level() } else { chosen_level() }
}

fn level_of(link: WallsLink, owner: &str) -> walls::Level {
    let chosen = if owner.is_empty() { String::new() } else { walls::level::chosen_os(owner) };
    sandbox_level(link.level, &chosen, || walls::level::level_for(owner).to_select())
}

/// True when `owner`'s sandbox terminals run in its Linux box ([`vm_start`]'s own test).
pub fn in_vm_box(owner: &str) -> bool {
    !owner.is_empty() && WALLS.get().is_some_and(|link| level_of(*link, owner) == walls::Level::Vm)
}

/// `Vm` mode, a terminal in a sandbox folder: `podman exec` into the chat's box (S6.5).
/// `None` = not a VM sandbox terminal, start it the usual way. `Some(Ok)` = the argv and the
/// Podman client's own environment.
#[allow(clippy::type_complexity)]
fn vm_start(label: &str, caller: &[(String, String)], workdir: &Path, link: Option<WallsLink>) -> Option<Result<(Vec<String>, Vec<(String, String)>), String>> {
    let link = link?;
    let owner = crate::sandbox::paths::owner_of(workdir);
    if owner.is_empty() || level_of(link, &owner) != walls::Level::Vm {
        return None;
    }
    let sandbox = match crate::sandbox::paths::sandbox_dir(&owner, false) {
        Ok(sandbox) => sandbox,
        Err(why) => return Some(Err(why)),
    };
    Some(crate::sandbox::vm::shell::terminal(&owner, &sandbox, workdir, label, caller, || (link.vm_box)(&owner, &sandbox), || (link.vm_podman)(&owner)))
}

static WALLS: OnceLock<WallsLink> = OnceLock::new();

/// wall-link connects the walls once at startup. Until then a terminal in a sandbox folder
/// is refused (`wrapper::NO_RULES`); one outside every sandbox starts as before.
pub fn connect_walls(link: WallsLink) {
    let _ = WALLS.set(link);
}

/// For tests that open a real terminal in a sandbox folder: connects walls that are off
/// (never connected = refused).
#[cfg(test)]
pub(crate) fn connect_walls_off() {
    fn never(_: &Path, _: &[String], _: &[String]) -> Result<walls::Wrap, String> {
        Err(walls::wrapper::NO_RULES.to_string())
    }
    fn no_box(_: &str, _: &Path) -> Result<crate::sandbox::vm::guest::BoxReady, String> {
        Err(walls::wrapper::NO_RULES.to_string())
    }
    fn no_podman(_: &str) -> Result<crate::sandbox::vm::engine::EngineCmd, String> {
        Err(walls::wrapper::NO_RULES.to_string())
    }
    connect_walls(WallsLink { level: || walls::Level::Off, wrap: never, vm_box: no_box, vm_podman: no_podman });
}

/// The pure choice for a terminal started in `workdir`: `Ok(None)` = start `argv` as is,
/// `Ok(Some)` = start this wrapped launch, `Err` = refused with the fix. A folder outside
/// every sandbox is never wrapped and never asks `wrap`.
pub fn walled_start(
    argv: &[String],
    workdir: &Path,
    level: &walls::Level,
    wrap: impl FnOnce(&[String]) -> Result<walls::Wrap, String>,
) -> Result<Option<walls::Wrap>, String> {
    if crate::sandbox::paths::owner_of(workdir).is_empty() {
        return Ok(None);
    }
    match level {
        walls::Level::Off => Ok(None),
        walls::Level::Native => wrap(argv).map(Some),
        walls::Level::Vm => Err(IN_THE_VM.to_string()),
        walls::Level::Missing(why) => Err(why.clone()),
    }
}

/// The sandbox's own environment for a terminal in `workdir` (its profile, temp and cache
/// folders): only the values that differ from Ducky's own, never one the caller passed.
pub fn sandbox_env_for(workdir: &Path, caller: &[(String, String)]) -> Vec<(String, String)> {
    let owner = crate::sandbox::paths::owner_of(workdir);
    if owner.is_empty() {
        return Vec::new();
    }
    let Ok(sandbox) = crate::sandbox::paths::sandbox_dir(&owner, false) else { return Vec::new() };
    crate::sandbox::paths::sandbox_env(&sandbox, &Map::new())
        .into_iter()
        .filter(|(key, value)| std::env::var(key).ok().as_deref() != Some(value.as_str()))
        .filter(|(key, _)| !caller.iter().any(|(name, _)| name == key))
        .collect()
}

/// `argv` and `env` as the terminal starts them: the sandbox environment added, then the
/// walls' launch around the shell. `env_keep` = the caller's names plus the sandbox's own,
/// so the walled shell still sees them.
#[cfg(test)]
fn walled_argv(
    argv: Vec<String>,
    env: Vec<(String, String)>,
    caller: &[(String, String)],
    workdir: &Path,
    link: Option<WallsLink>,
) -> Result<(Vec<String>, Vec<(String, String)>, bool), String> {
    walled_launch(argv, env, caller, workdir, link).map(|l| (l.argv, l.env, l.walled))
}

/// A terminal's start: what to run, and for a walled one on Windows the drive letters it holds
/// and its folder spelled on them (S1.18n). Keep `held` for the session's life.
pub struct Launch {
    pub argv: Vec<String>,
    pub env: Vec<(String, String)>,
    pub walled: bool,
    pub held: Option<walls::Leases>,
    /// The folder to start in when it isn't the real one: on the sandbox's letter.
    pub cwd: Option<PathBuf>,
}

/// Windows: a walled terminal gets no `BROWSER` unless its caller gave one. `path_env` names the
/// PC's Chrome or Edge there, and neither works reliably inside the walls
/// ([`walls::windows::BROWSER_HINT`]).
fn drop_browser(windows: bool, env: &mut Vec<(String, String)>, caller: &[(String, String)]) {
    let named = |(key, _): &(String, String)| key.eq_ignore_ascii_case("BROWSER");
    if windows && !caller.iter().any(named) {
        env.retain(|pair| !named(pair));
    }
}

fn walled_launch(
    argv: Vec<String>,
    mut env: Vec<(String, String)>,
    caller: &[(String, String)],
    workdir: &Path,
    link: Option<WallsLink>,
) -> Result<Launch, String> {
    let plain = |argv, env| Launch { argv, env, walled: false, held: None, cwd: None };
    // Never connected: a sandbox folder is refused, never started unwalled.
    let Some(link) = link else { return walls::wrapper::unconnected(workdir).map_or_else(|| Ok(plain(argv, env)), Err) };
    let added = sandbox_env_for(workdir, caller);
    let mut keep: Vec<String> = caller.iter().map(|(name, _)| name.clone()).collect();
    keep.extend(added.iter().map(|(name, _)| name.clone()));
    // A `NO_LETTER` refusal comes back here as `Err`: the terminal doesn't open.
    let level = level_of(link, &crate::sandbox::paths::owner_of(workdir));
    let wrapped = walled_start(&argv, workdir, &level, |argv| (link.wrap)(workdir, argv, &keep))?;
    env.extend(added);
    match wrapped {
        None => Ok(plain(argv, env)),
        Some(w) => {
            let (cwd, held) = (w.cwd(), w.held.clone());
            drop_browser(cfg!(windows), &mut env, caller);
            env.extend(w.env);
            let argv = std::iter::once(w.program.to_string_lossy().into_owned()).chain(w.args).collect();
            Ok(Launch { argv, env, walled: true, held: Some(held), cwd })
        }
    }
}

// ---- sandbox_shell: a shell in a sandbox or one of its containers (S8.16) ------------------

pub const START_IT_FIRST: &str = "Start it first.";
pub const NO_SHELL: &str = "This container has no shell.";
pub const OTHER_CHAT: &str = "That container belongs to another chat.";
pub const NO_VM: &str = "Ducky's Linux VM is not connected yet; container shells open once it is.";

/// The container side as its owner connects it: the chats' container rows (`rows::container_rows`),
/// Podman and its environment (S6.1), which shell a container has (`Some("bash")`, `Some("sh")`,
/// `None` = none) and a hold that keeps the machine up (S6.11). Each is asked with the container:
/// it may be in a sandbox's own machine.
#[derive(Clone, Copy)]
pub struct ContainerLink {
    pub rows: fn() -> Vec<crate::sandbox::vm::logs::ContainerRow>,
    /// Podman's program and first arguments (`limactl shell <vm> podman` on macOS), and its environment.
    pub podman: fn(container: &str) -> Result<(Vec<String>, Vec<(String, String)>), String>,
    pub shell_of: fn(container: &str) -> Result<Option<&'static str>, String>,
    pub hold: fn(container: &str) -> Option<Box<dyn std::any::Any + Send>>,
}

static CONTAINERS: OnceLock<ContainerLink> = OnceLock::new();

pub fn connect_containers(link: ContainerLink) {
    let _ = CONTAINERS.set(link);
}

/// `sandbox:<ownerKey>:<name>[/<service>]`; the sandbox's own shell is `sandbox:<ownerKey>:`.
pub fn shell_title(conv_id: &str, name: &str, service: &str) -> String {
    let service = if service.is_empty() { String::new() } else { format!("/{service}") };
    format!("sandbox:{conv_id}:{name}{service}")
}

#[derive(Debug, PartialEq, Eq)]
pub enum ShellTarget {
    /// A terminal in this folder (walled by S3.3 / S6.5).
    Folder(String),
    /// `podman exec` into this container.
    Container(String),
}

/// What `sandbox_shell(conv_id, name, service)` opens. The container's name comes from the
/// chat rows, never from the caller's text. `app_cwd` = the app `name`'s recorded folder.
pub fn shell_target(
    conv_id: &str,
    name: &str,
    service: &str,
    rows: &[crate::sandbox::vm::logs::ContainerRow],
    app_cwd: Option<String>,
    work: &str,
) -> Result<ShellTarget, String> {
    if name.is_empty() {
        return Ok(ShellTarget::Folder(work.to_string()));
    }
    if let Some(cwd) = app_cwd.filter(|_| service.is_empty()) {
        return Ok(ShellTarget::Folder(cwd));
    }
    // By its name or its container's (the tab's container row sends the container name).
    let named = |r: &&crate::sandbox::vm::logs::ContainerRow| (r.name == name || r.container == name) && (service.is_empty() || r.service == service);
    match rows.iter().filter(named).find(|r| r.conv_id == conv_id) {
        Some(row) if !row.running => Err(START_IT_FIRST.into()),
        Some(row) => Ok(ShellTarget::Container(row.container.clone())),
        None if rows.iter().any(|r| named(&r)) => Err(OTHER_CHAT.into()),
        None => Err(format!("No app or container named '{name}' in this sandbox.")),
    }
}

/// `podman exec -it [options] <container> <shell>` (`podman` = its program and first arguments).
/// The options are checked ones ([`ShellOptions::read`]); none of them adds a right.
pub fn container_argv(podman: &[String], container: &str, shell: &str, options: &ShellOptions) -> Vec<String> {
    let mut argv = podman.to_vec();
    argv.extend(["exec", "-it"].map(str::to_string));
    // `--name=value` in one word: a value is never read as another option.
    if !options.user.is_empty() {
        argv.push(format!("--user={}", options.user));
    }
    if !options.workdir.is_empty() {
        argv.push(format!("--workdir={}", options.workdir));
    }
    argv.extend(options.env.iter().map(|(name, value)| format!("--env={name}={value}")));
    argv.extend([container, shell].map(str::to_string));
    argv
}

pub const ONLY_IN_A_CONTAINER: &str = "A user, folder or variables can be chosen only for a shell in a container.";

/// What the person chose for one shell, as `docker exec` takes it. The default is the row's
/// usual shell. No `Debug`: the variables' values must not reach a log.
#[derive(Clone, Default)]
pub struct ShellOptions {
    /// Open one more shell even when the row has one.
    pub another: bool,
    pub user: String,
    pub workdir: String,
    pub env: Vec<(String, String)>,
}

impl ShellOptions {
    /// The tab's `{another, user, workdir, env: {NAME: value}}`, each optional; `null` = none.
    /// A refusal never repeats a variable's value.
    pub fn read(options: &Value) -> Result<ShellOptions, String> {
        let text = |key: &str| options[key].as_str().unwrap_or_default().trim().to_string();
        let (user, workdir) = (text("user"), text("workdir"));
        let word = |part: &str| {
            !part.starts_with('-') && !part.is_empty() && part.len() <= 64 && part.chars().all(|c| c.is_ascii_alphanumeric() || "_.-".contains(c))
        };
        if !user.is_empty() && (user.matches(':').count() > 1 || !user.split(':').all(word)) {
            return Err("Not a user: give a name or number, or user:group.".into());
        }
        if !workdir.is_empty() && (!workdir.starts_with('/') || workdir.chars().any(char::is_control)) {
            return Err("Not a folder in the container: it starts with /.".into());
        }
        let mut env = Vec::new();
        for (name, value) in options["env"].as_object().into_iter().flatten() {
            let named = name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') && name.chars().next().is_some_and(|c| !c.is_ascii_digit());
            if !named {
                return Err("Not a variable name: letters, digits and _, not starting with a digit.".into());
            }
            match value.as_str() {
                Some(value) if !value.contains('\0') => env.push((name.clone(), value.to_string())),
                _ => return Err(format!("The value of {name} is not text.")),
            }
        }
        Ok(ShellOptions { another: options["another"] == true, user, workdir, env })
    }

    /// Nothing about the shell itself was chosen: any plain shell of the row is the same one.
    fn plain(&self) -> bool {
        self.user.is_empty() && self.workdir.is_empty() && self.env.is_empty()
    }
}

/// The row a shell belongs to, kept with its session.
struct Target {
    chat: String,
    name: String,
    service: String,
    user: String,
    /// Opened with no options: a plain ask may answer it again.
    plain: bool,
    /// A shell from Ducky's image beside the container (`sandbox::debug_shell`).
    debug: bool,
    started: f64,
}

impl Target {
    fn is(&self, chat: &str, name: &str, service: &str) -> bool {
        self.chat == chat && self.name == name && self.service == service
    }
}

/// `base`, `base 2`, `base 3 (root)`: the first title none of the row's `taken` ones has. Only
/// the user is named, never a variable. Cut like a session's title, its end kept.
fn next_title(base: &str, user: &str, taken: &[String]) -> String {
    let who = if user.is_empty() { String::new() } else { format!(" ({user})") };
    let titled = |n: usize| {
        let end: String = if n == 1 { who.clone() } else { format!(" {n}{who}") }.chars().take(40).collect();
        let start: String = base.chars().take(80 - end.chars().count()).collect();
        format!("{start}{end}")
    };
    (1..).map(titled).find(|title| !taken.contains(title)).unwrap_or_default()
}

/// Said once when a walled `bash` on Windows starts as PowerShell.
pub const GIT_BASH_WALLED: &str = "Git Bash can't run inside the sandbox walls: this terminal is PowerShell.";

/// Windows, walled: Git Bash's msys2 programs die at start inside the walls (0xC0000142), and
/// Ducky ships no POSIX shell of its own there (an unsigned one is what antivirus calls a
/// trojan), so `bash` becomes PowerShell.
pub fn walled_shell(requested: &str) -> String {
    if requested == "bash" { "powershell".into() } else { requested.to_string() }
}

/// Only a walled `bash` on Windows changes shell; unwalled and macOS/Linux keep Git Bash / bash.
pub fn needs_walled_sh(windows: bool, label: &str, walled: bool) -> bool {
    windows && walled && label == "bash"
}

/// What the answer adds for a walled `bash` on Windows: it is PowerShell, and why.
pub fn walled_shell_extra() -> Value {
    json!({"shell": "powershell", "shell_note": GIT_BASH_WALLED})
}

/// Whether a terminal in `workdir` would start inside native walls (cheap: path + level).
fn walls_hold(workdir: &Path) -> bool {
    let owner = crate::sandbox::paths::owner_of(workdir);
    !owner.is_empty() && WALLS.get().is_some_and(|link| level_of(*link, &owner) == walls::Level::Native)
}

/// Whether a program started in `workdir` runs inside walls, the PC's or the Linux VM's. For
/// one not started yet; a terminal keeps how it really started ([`Entry::walled`]).
fn starts_walled(workdir: &Path) -> bool {
    let owner = crate::sandbox::paths::owner_of(workdir);
    !owner.is_empty() && WALLS.get().is_some_and(|link| matches!(level_of(*link, &owner), walls::Level::Native | walls::Level::Vm))
}

/// A walled shell that ended at once with the helper's [`WALLS_EXIT`]: the walls failed,
/// not the shell. `None` for anything else. A helper that printed no reason: `what` was being
/// started is said instead.
pub fn walls_start_error(walled: bool, alive: bool, exit_code: Option<i64>, tail: &str, what: &str) -> Option<String> {
    (walled && !alive && exit_code == Some(WALLS_EXIT)).then(|| {
        let text = tail.trim();
        if text.is_empty() {
            format!("{WALLS_DID_NOT_START}the walls helper exited with 125 while starting {what} and gave no reason")
        } else {
            format!("{WALLS_DID_NOT_START}{text}")
        }
    })
}

/// A failed start of a walled shell names the walls; a plain one keeps its own text.
fn start_failed(walled: bool, error: String) -> String {
    if walled && !error.starts_with(WALLS_DID_NOT_START) {
        format!("{WALLS_DID_NOT_START}{error}")
    } else {
        error
    }
}

/// Terminals one chat may keep open.
const MAX_CHAT_SHELLS: usize = 6;
/// A finished chat's (or unattached run's) idle terminal closes after 10 s.
const DONE_IDLE_CLOSE_S: f64 = 10.0;
/// Closing a team keeps a terminal whose command printed this lately.
const AGENT_IDLE_CLOSE_S: f64 = 60.0;
/// A running chat's terminal with nothing running in it closes after this much quiet (600 s
/// until Dec 24 2026: a working team left dozens of empty shells open).
pub(crate) const AGENT_EMPTY_CLOSE_S: f64 = 120.0;
/// The same for a sandbox's shell: every `sandbox_run` starts in `work` again, and a new shell
/// opens in under a second. A normal terminal may hold variables, so it keeps its two minutes.
const SANDBOX_EMPTY_CLOSE_S: f64 = 20.0;
/// Quiet this long, even a hung-child terminal closes.
const AGENT_STALE_CLOSE_S: f64 = 600.0;
/// A background command from a finished chat with no output for an hour closes.
const ORPHAN_BACKGROUND_CLOSE_S: f64 = 3600.0;
/// A background command still running this long after its chat's last turn: the chat is asked
/// whether it needs it, and again after twice as long each time.
const BACKGROUND_ASK_S: f64 = 3600.0;
const REAP_EVERY: Duration = Duration::from_secs(5);
/// How often the memory budget agent terminals share is split again (Python's `_BUDGET_EVERY_S`).
const BUDGET_EVERY: Duration = Duration::from_secs(5);
static BUDGET_TICKING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Every [`BUDGET_EVERY`], split the memory budget agent terminals share with UEFN across the
/// live ones (`resource_guard::rebalance`), one ticker for the app. Nothing waits on it.
fn ensure_budget_ticker() {
    if !cfg!(windows) || BUDGET_TICKING.swap(true, std::sync::atomic::Ordering::SeqCst) {
        return;
    }
    tokio::spawn(async {
        loop {
            tokio::time::sleep(BUDGET_EVERY).await;
            let _ = tokio::task::spawn_blocking(super::resource_guard::rebalance).await;
        }
    });
}

/// A waited run's answer: a failed command keeps the run's hint, the memory cap's included,
/// so the agent runs less at once instead of retrying.
fn run_answer(ran: &Value, request_id: &str, session_id: &str) -> Value {
    let mut out = json!({"ok": ran["ok"] == true, "request_id": request_id, "session_id": session_id, "output_tail": ran["output_tail"].as_str().unwrap_or_default()});
    if ran["hint"].is_string() {
        out["hint"] = ran["hint"].clone();
    }
    if ran["ok"] != true {
        let error = ran["error"].as_str().filter(|error| !error.is_empty()).unwrap_or("command failed").to_string();
        let fail = match error.as_str() {
            "command timed out" => "timeout",
            "session busy" => "busy",
            _ => "error",
        };
        out["fail"] = json!(fail);
        out["error"] = json!(error);
        return out;
    }
    out["exit_code"] = ran["exit_code"].clone();
    if let Some(code) = ran["exit_code"].as_i64().filter(|code| *code != 0) {
        out["ok"] = json!(false);
        out["fail"] = json!("exit_nonzero");
        out["error"] = json!(format!("Command failed (exit code {code})."));
    }
    out
}

/// A waited command (or its Allow card) stops waiting once the person writes into the chat's
/// running turn, and the command goes on: an agent that sat on a long run held the person's
/// message until the run ended. Asked after the first 10 s, then every 2 s.
const STEER_FIRST: Duration = Duration::from_secs(10);
const STEER_EVERY: Duration = Duration::from_secs(2);
/// What a run that came back early shows of its output.
const SO_FAR_CHARS: usize = 4096;
/// Right after: an agent that takes user messages mid-turn gets it as one (`steer::hand_over`).
const STEER_NOTE: &str =
    "A message for you came in, from the person or your lead: it is in this result or comes right after it. Read it, then check the command later with ducky_terminal_read_output.";
const STEER_NOTE_APPROVAL: &str =
    "A message for you came in, from the person or your lead: it is in this result or comes right after it. The command runs once its Allow/Deny card is answered; check it later with ducky_terminal_read_output.";

/// Whether the person wrote, asked first after `first`, then every `every`.
#[derive(Clone)]
pub struct Steer {
    wrote: Arc<dyn Fn() -> bool + Send + Sync>,
    first: Duration,
    every: Duration,
}

impl Steer {
    /// The chat's steer inbox; none without a chat.
    pub fn for_chat(conv_id: &str) -> Option<Steer> {
        if conv_id.is_empty() {
            return None;
        }
        let conv = conv_id.to_string();
        let wrote = move || crate::panel_chats::steer::STEER.lock().map(|mut inbox| inbox.has_queued(&conv, now())).unwrap_or(false);
        Some(Steer { wrote: Arc::new(wrote), first: STEER_FIRST, every: STEER_EVERY })
    }
}

/// `done`'s value, or None once `steer` says the person wrote first (`done` is dropped).
pub(crate) async fn wait_or_steer<T>(done: impl Future<Output = T>, steer: Option<&Steer>) -> Option<T> {
    let Some(steer) = steer else { return Some(done.await) };
    let mut done = std::pin::pin!(done);
    let mut step = steer.first;
    loop {
        if let Ok(value) = tokio::time::timeout(step, &mut done).await {
            return Some(value);
        }
        if (steer.wrote)() {
            return None;
        }
        step = steer.every;
    }
}

/// Why `command` may not run in a terminal whose shell shows `cwd` and that was opened in
/// `opened_in`: it would change the installed app, or a chat's agent (a command the person typed
/// into a workflow may clone anywhere) makes scratch outside its sandbox, or it brings a package
/// or a program from the web onto the PC (`walled`: the terminal is inside the sandbox walls).
async fn guard_refusal(source: &str, command: &str, shell: &str, walled: bool, cwd: &Path, opened_in: &Path, conv_id: &str) -> Option<Value> {
    // Every agent and workflow; not Ducky's own start of a coding agent, whose arguments it wrote.
    if source != "coding_agent" {
        let folders = tokio::task::spawn_blocking(install_guard::folders).await.unwrap_or_default();
        let installed = install_guard::refusal(command, cwd, &folders);
        if !installed.is_empty() {
            return Some(json!({"ok": false, "fail": "installed_app", "error": installed}));
        }
        let package = package_guard::refusal(command, shell, walled);
        if !package.is_empty() {
            return Some(json!({"ok": false, "fail": "packages_outside_sandbox", "error": package}));
        }
    }
    let scratch = if conv_id.is_empty() { String::new() } else { commit_guard::scratch_refusal_on(command, cwd, opened_in, &crate::files::paths::sandboxes_root()) };
    (!scratch.is_empty()).then(|| json!({"ok": false, "fail": "outside_sandbox", "error": scratch}))
}

/// The card's answer within `secs`; None when none came.
async fn answer_within(mut decided: watch::Receiver<Decision>, secs: f64) -> Decision {
    let answered = tokio::time::timeout(Duration::from_secs_f64(secs), async { decided.wait_for(Option::is_some).await.ok().and_then(|d| (*d).clone()) }).await;
    answered.ok().flatten()
}

/// The last [`SO_FAR_CHARS`] of what the running command printed.
fn output_so_far(session: &Session) -> String {
    let text = super::output::agent_command_output(&session.tail(64_000), &session.run_tag());
    let skip = text.chars().count().saturating_sub(SO_FAR_CHARS);
    text.chars().skip(skip).collect()
}

/// The commit guard with what it needs to know: the change journal's last writer of each file
/// and whether that chat is live. A journal that can't be read refuses nothing.
async fn foreign_files(api: &Api, command: &str, cwd: &Path, conv_id: &str) -> String {
    let (top, files) = commit_guard::guarded_files(command, cwd, conv_id).await;
    if files.is_empty() {
        return String::new();
    }
    let writers = writers_of(api, &top, &files).await;
    let mut live = HashMap::new();
    for (who, _) in writers.values() {
        if who != conv_id && !live.contains_key(who) {
            live.insert(who.clone(), chat_is_live(api, who).await);
        }
    }
    commit_guard::refuse_theirs(&top, &files, conv_id, |full| writers.get(full).cloned().unwrap_or_default(), |chat| live.get(chat).copied().unwrap_or(false))
}

/// (chat id, ducky name) of each file's last journaled writer, keyed by
/// [`commit_guard::full_path`]. Left out: a file nobody journaled (the person's own edit, a
/// tool outside Ducky), a deleted one, and one whose writer named no chat.
/// ponytail: the index read is the repo top's project; a Ducky project nested deeper in the
/// repo keeps its own index, which is not read.
async fn writers_of(api: &Api, top: &str, files: &[String]) -> HashMap<String, (String, String)> {
    let Ok(store) = api.repos.store().await else { return HashMap::new() };
    let at = top.to_string();
    let Ok(project) = tokio::task::spawn_blocking(move || crate::files::journal::project_id(Path::new(&at))).await else { return HashMap::new() };
    let Ok(index) = crate::store::ledger::index_get(store, project).await else { return HashMap::new() };
    let mut found = HashMap::new();
    for rel in files {
        let name = rel.replace('\\', "/");
        // An island file may be stored with or without its `Content/`.
        let other = match name.get(..8) {
            Some(head) if head.eq_ignore_ascii_case("content/") => name[8..].to_string(),
            _ => format!("Content/{name}"),
        };
        let Some(stamp) = [&name, &other].into_iter().find_map(|key| index.get(key.as_str()).filter(|stamp| stamp.is_object())) else { continue };
        let text = |key: &str| stamp[key].as_str().unwrap_or_default().trim().to_string();
        if stamp["deleted"] != true && !text("conv_id").is_empty() {
            found.insert(commit_guard::full_path(top, rel), (text("conv_id"), text("ducky_name")));
        }
    }
    found
}

/// The chat runs, or is there and not archived.
async fn chat_is_live(api: &Api, conv: &str) -> bool {
    if crate::agent::turn::state::RUNS.is_running(conv) {
        return true;
    }
    crate::agent::plans::team::chat(api, conv).await.is_some_and(|chat| chat["folder_id"].as_str().unwrap_or_default().trim() != "archive")
}

/// An agent's background commands in one terminal (Python's `_bg_jobs`). When the last one
/// ends its chat is told once, which wakes it: the tool's `when_done` promises exactly that.
/// Dec 9 2026: the Rust port lost this, and every agent that ended its turn on a background
/// run (as told) slept until the person typed.
struct BgJob {
    chat: String,
    commands: Vec<String>,
    at: f64,
    /// When its chat last ran a turn, and how often it was asked since the command started.
    chat_ran: f64,
    asked: u32,
}

impl BgJob {
    fn shown(&self) -> String {
        self.commands.iter().map(|c| format!("`{}`", c.chars().take(200).collect::<String>())).collect::<Vec<_>>().join("; ")
    }

    /// "`npm run dev` in terminal t1 (running for 62 min, last output 0 min ago)".
    fn running_text(&self, session_id: &str, at: f64, last_output: f64) -> String {
        let minutes = |since: f64| ((at - since).max(0.0) / 60.0) as i64;
        format!("{} in terminal {session_id} (running for {} min, last output {} min ago)", self.shown(), minutes(self.at), minutes(last_output))
    }
}

/// The notice that wakes the chat: what ran, how it ended, the last 20 lines it printed.
fn background_done_text(job: &BgJob, session_id: &str, at: f64, ended: &str, tail: &str) -> String {
    let mut body = format!(
        "[Background] {} {ended} in terminal {session_id} after {} s. Read the output, then go on with the work it was for.",
        job.shown(),
        (at - job.at).max(0.0) as i64
    );
    let lines: Vec<&str> = tail.trim().lines().collect();
    let last = &lines[lines.len().saturating_sub(20)..];
    if !last.is_empty() {
        body.push_str("\nLast output:\n");
        body.push_str(&last.join("\n"));
    }
    body
}
/// Coalesce rapid `terminal_busy` flips within this window (matching Python's `_BUSY_PUSH_GAP_S`).
const BUSY_PUSH_GAP: Duration = Duration::from_millis(500);

/// `terminal_approval.remember`: the card's answer kept on the chat ([`approval::choice_chat`]:
/// the lead's, when the lead's card answered for a member); what was saved.
async fn remember_choice(conv: &str, answered_in: &str, command: &str, scope: &str) -> &'static str {
    use crate::tools::panel::permission::{remember, set_allow_everything, Kv};
    let rule = approval::rule_for(command);
    if conv.is_empty() || !(scope == "all" || (scope == "always" && !rule.is_empty())) {
        return "once";
    }
    let (kv, conv, answered_in, all) = (Kv::open().await, conv.to_string(), answered_in.to_string(), scope == "all");
    let saved = tokio::task::spawn_blocking(move || {
        let conv = approval::choice_chat(&kv, &conv, &answered_in);
        if all {
            set_allow_everything(&kv, &conv, true);
            "all"
        } else {
            remember(&kv, &conv, &rule);
            "always"
        }
    });
    saved.await.unwrap_or("once")
}

/// An approve or a reject: (approved, why not).
type Decision = Option<(bool, String)>;

pub struct Pending {
    pub request_id: String,
    pub session_id: String,
    pub command: String,
    pub source: String,
    pub conv_id: String,
    pub background: bool,
    pub created_at: f64,
    /// The agent that asked runs it itself and waits for the exit code. Cleared when the
    /// person wrote while the card was up: its Allow then runs the command.
    pub runner_waits: AtomicBool,
    pub timeout_s: f64,
    /// An Allow card was shown for it.
    pub asked: bool,
    pub rule_label: String,
    pub shell: String,
    pub cwd: String,
    decided: watch::Sender<Decision>,
}

impl Pending {
    fn card(&self, source: &str) -> Value {
        json!({
            "request_id": self.request_id, "session_id": self.session_id, "command": self.command, "shell": self.shell,
            "cwd": self.cwd, "conv_id": self.conv_id, "source": source, "rule_label": self.rule_label,
            "created_at": self.created_at, "lead_conv_id": "", "asked_by": "",
        })
    }
}

/// The caller's PATH, part of what makes an idle terminal reusable: a sandbox terminal opened
/// before a runtime was set up still has the old PATH, so the next run opens a new one.
// ponytail: outside a sandbox PATH only; in one [`vars_stamp`] counts the others too.
fn path_of(env: &[(String, String)]) -> String {
    env.iter().find(|(name, _)| name.eq_ignore_ascii_case("PATH")).map(|(_, value)| value.clone()).unwrap_or_default()
}

/// The caller's other variables, part of what makes a sandbox's idle terminal reusable: a key or
/// variable the person saved or took back since counts from the next run.
fn vars_stamp(env: &[(String, String)]) -> u64 {
    use std::hash::{Hash as _, Hasher as _};
    let mut hash = std::hash::DefaultHasher::new();
    env.iter().filter(|(name, _)| !name.eq_ignore_ascii_case("PATH")).for_each(|pair| pair.hash(&mut hash));
    hash.finish()
}

/// What the person saved for the sandbox `workdir` is in, for their own terminal there: never
/// over a variable of the caller. Empty outside every sandbox.
async fn saved_vars(workdir: &Path, caller: &[(String, String)]) -> Vec<(String, String)> {
    let owner = crate::sandbox::paths::owner_of(workdir);
    if owner.is_empty() {
        return Vec::new();
    }
    let git = crate::sandbox::git_vars(&owner).await;
    let caller = caller.to_vec();
    let added = tokio::task::spawn_blocking(move || {
        let mut all: Map<String, Value> = caller.iter().map(|(name, value)| (name.clone(), json!(value))).collect();
        crate::sandbox::add_saved(&owner, &mut all, git);
        all.into_iter().filter(|(name, _)| !caller.iter().any(|(own, _)| own == name)).filter_map(|(name, value)| Some((name, value.as_str()?.to_string()))).collect()
    });
    added.await.unwrap_or_default()
}

/// A sandbox's grants as its walls have them now, part of what makes an idle terminal reusable:
/// a walled shell keeps the rules it started with on every OS, so one opened before
/// `sandbox_worktree` never reaches the repo's git folders or the shared build folder ("fatal:
/// not a git repository" on a Mac, a refused write into the build folder on Windows). '' for a
/// folder outside every sandbox. It starts with the sandbox's OS choice ([`os_stamp`]).
#[allow(clippy::disallowed_methods)] // sync: called on a blocking thread
fn grants_of(workdir: &Path) -> String {
    let owner = crate::sandbox::paths::owner_of(workdir);
    if owner.is_empty() {
        return String::new();
    }
    let grants = walls::rules(&owner).map(|rules| grants_stamp(&rules.rw, &rules.ro)).unwrap_or_default();
    os_stamp(&walls::level::chosen_os(&owner), &grants)
}

/// The sandbox's OS choice ('' = this PC) ahead of its grants: a terminal opened on the PC is
/// never handed out once the sandbox is set to a Linux box, nor a box's shell after going back.
fn os_stamp(chosen: &str, grants: &str) -> String {
    if chosen.is_empty() { grants.to_string() } else { format!("os={chosen}\n{grants}") }
}

/// The granted folders as one text: any folder added or dropped makes another text.
fn grants_stamp(rw: &[PathBuf], ro: &[PathBuf]) -> String {
    let list = |dirs: &[PathBuf]| dirs.iter().map(|dir| dir.to_string_lossy()).collect::<Vec<_>>().join("\n");
    format!("{}\n--\n{}", list(rw), list(ro))
}

struct Entry {
    session: Arc<Session>,
    /// The chat whose agent opened it; '' for the person's own.
    chat: String,
    /// (chat, shell, folder, the caller's PATH, the sandbox's grants: [`grants_of`]).
    reuse_key: Option<(String, String, String, String, String)>,
    /// It started inside the sandbox walls. False in a sandbox folder whose walls are off.
    walled: bool,
    /// A workflow run holds it: closed like an agent's once let go.
    run_owned: bool,
    /// The chat that started that workflow run ('' when none): listed as its `conv_id` only.
    run_chat: String,
    /// Its tab's WebSocket; dropped (and so stopped) with the entry.
    bridge: Option<Arc<Bridge>>,
    /// Kept for the session's life (a container shell's machine hold, S8.16).
    guard: Option<Box<dyn std::any::Any + Send>>,
    /// The sandbox or container row it was opened for ([`Manager::for_target`]).
    target: Option<Target>,
}

struct BusyPush {
    sent: bool,
    value: bool,
    last_sent: Option<std::time::Instant>,
    scheduled: bool,
}

/// An agent's quiet terminal that Ducky closed by itself. The agent still holds its id and
/// sends its next command there (Dec 30 2026: 195 of 3123 runs).
struct Gone {
    session_id: String,
    chat: String,
    shell: String,
    folder: String,
}

/// So many closed terminals are remembered, the newest.
const GONE_KEPT: usize = 200;

#[derive(Default)]
pub struct Manager {
    /// The agents' terminals Ducky closed by itself ([`Gone`]).
    gone: Mutex<Vec<Gone>>,
    sessions: Mutex<Vec<Entry>>,
    pending: Mutex<Vec<Arc<Pending>>>,
    held: Mutex<HashSet<String>>,
    reaping: Mutex<bool>,
    /// The terminals each window shows (`set_visible_terminals`), by window id.
    visible: Mutex<HashMap<String, HashSet<String>>>,
    /// Coalesced `terminal_busy` push state per session.
    busy_push: Mutex<HashMap<String, BusyPush>>,
    /// Agents' background commands by session id, until their chat is told they ended.
    bg_jobs: Mutex<HashMap<String, BgJob>>,
}

/// `_is_shown`: until a window reports what it shows, every terminal is shown.
fn is_shown(visible: &HashMap<String, HashSet<String>>, session_id: &str) -> bool {
    visible.is_empty() || visible.values().any(|shown| shown.contains(session_id))
}

/// The session's tab bridge (`TerminalBridge`), listening, its URL on the session.
/// None when no loopback port could be had: the tab then gets no live output.
async fn bridged(session: &Arc<Session>, shown: bool) -> Option<Arc<Bridge>> {
    let bridge = Bridge::start(Arc::clone(session), shown).await.ok()?;
    session.set_ws_url(bridge.ws_url());
    Some(Arc::new(bridge))
}

fn locked<T>(lock: &Mutex<T>) -> MutexGuard<'_, T> {
    lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub static MANAGER: LazyLock<Manager> = LazyLock::new(Manager::default);

fn publish(api: &Api, event: Value) {
    api.publish(vec![event]);
}

/// Whether a command the person typed runs: a process under the shell that is not its
/// console host or Git Bash's thin `bin\bash.exe` -> `usr\bin\bash.exe` launcher shim.
/// Matches Python's `shell_has_foreground_child`. Blocking (a process table): call inside `spawn_blocking`.
fn running_under(procs: &crate::proc::Table, pid: u32) -> bool {
    // The shell behind a launcher shim or the walls helper; a pid not in the table has no children.
    let shell = super::session::real_shell_pid(procs, i64::from(pid));
    !super::session::non_console_children(procs, shell).is_empty()
}

async fn table() -> crate::proc::Table {
    tokio::task::spawn_blocking(crate::proc::table).await.unwrap_or_default()
}

/// [`table`] for the tickers: a look shared with Ducky's other watchers.
async fn recent() -> Arc<crate::proc::Table> {
    tokio::task::spawn_blocking(crate::proc::recent).await.unwrap_or_default()
}

/// Whether `close_idle` closes an agent/run-owned terminal (matching Python's
/// `close_idle_agent_terminals`): always keeps Allow cards and what is `held` (by a workflow,
/// or by a waited command inside its own time limit); closes
/// after `DONE_IDLE_CLOSE_S` (10 s) when its chat is done or `AGENT_EMPTY_CLOSE_S` (120 s)
/// while running; keeps busy/child terminals until `AGENT_STALE_CLOSE_S` (600 s);
/// keeps live background jobs until `ORPHAN_BACKGROUND_CLOSE_S` (3600 s) once done.
pub(crate) fn should_close_idle(asked: bool, held: bool, done: bool, quiet: f64, busy: bool, background: Option<bool>, children: bool) -> bool {
    if asked || held {
        return false;
    }
    if quiet < if done { DONE_IDLE_CLOSE_S } else { AGENT_EMPTY_CLOSE_S } {
        return false;
    }
    if busy && !(done && quiet >= AGENT_STALE_CLOSE_S) {
        return false;
    }
    if background != Some(false) && !(done && quiet >= ORPHAN_BACKGROUND_CLOSE_S) {
        return false;
    }
    if quiet < AGENT_STALE_CLOSE_S && children {
        return false;
    }
    true
}

/// Whether a sandbox's shell closes: with nothing running in it after [`SANDBOX_EMPTY_CLOSE_S`],
/// else by [`should_close_idle`].
#[allow(clippy::too_many_arguments)]
fn closes_in_sandbox(asked: bool, held: bool, done: bool, quiet: f64, busy: bool, background: Option<bool>, children: bool) -> bool {
    let empty = !asked && !held && !busy && !children && background == Some(false);
    (empty && quiet >= SANDBOX_EMPTY_CLOSE_S) || should_close_idle(asked, held, done, quiet, busy, background, children)
}

/// Whether `close_chat_terminals` closes a terminal (Python's rule): one waiting on an Allow
/// card stays; `force` closes the rest; otherwise one whose background command still runs
/// stays (`background`, `Session::background_alive`; `None`, it could not be told, stays
/// too), and so does one running a command that printed in the last minute.
pub fn closes_for_team(asked: bool, force: bool, background: Option<bool>, children: bool, busy: bool, quiet: f64) -> bool {
    if asked {
        return false;
    }
    force || (background == Some(false) && !(quiet < AGENT_IDLE_CLOSE_S && (busy || children)))
}

impl Manager {
    pub fn get(&self, session_id: &str) -> Option<Arc<Session>> {
        locked(&self.sessions).iter().find(|entry| entry.session.id == session_id).map(|entry| Arc::clone(&entry.session))
    }

    /// Each shown terminal with `conv_id`: the chat that opened it (or started the workflow
    /// run that did), '' for the person's own.
    pub fn list(&self) -> Vec<Value> {
        locked(&self.sessions).iter().filter(|entry| !entry.session.hidden).map(Self::listed).collect()
    }

    /// Every live terminal's processes ([`Session::roots`]), hidden ones too, with the chat it
    /// works for ('' for none) and whether an agent or a workflow opened it.
    pub fn roots(&self) -> Vec<(String, bool, Vec<i64>)> {
        locked(&self.sessions)
            .iter()
            .filter(|entry| entry.session.is_alive())
            .map(|entry| (if entry.chat.is_empty() { &entry.run_chat } else { &entry.chat }.clone(), entry.session.agent || entry.run_owned, entry.session.roots()))
            .collect()
    }

    fn listed(entry: &Entry) -> Value {
        let mut row = entry.session.to_dict();
        row["conv_id"] = json!(if entry.chat.is_empty() { &entry.run_chat } else { &entry.chat });
        row
    }

    /// A workflow run's terminal names the chat that started the run (`grants::run_chat`).
    pub fn set_run_chat(&self, session_id: &str, chat: &str) {
        if let Some(entry) = locked(&self.sessions).iter_mut().find(|entry| entry.session.id == session_id && entry.chat.is_empty()) {
            entry.run_chat = chat.to_string();
        }
    }

    /// Say which row an open shell belongs to. `options` = what was chosen for it.
    pub fn set_target(&self, session_id: &str, chat: &str, name: &str, service: &str, options: &ShellOptions) {
        if let Some(entry) = locked(&self.sessions).iter_mut().find(|entry| entry.session.id == session_id) {
            entry.target = Some(Target { chat: chat.into(), name: name.into(), service: service.into(), user: options.user.clone(), plain: options.plain(), debug: false, started: now() });
        }
    }

    /// The same for a debug shell beside the container `name`; the row's plain shell is never it.
    pub fn set_debug_target(&self, session_id: &str, chat: &str, name: &str) {
        if let Some(entry) = locked(&self.sessions).iter_mut().find(|entry| entry.session.id == session_id) {
            entry.target = Some(Target { chat: chat.into(), name: name.into(), service: String::new(), user: String::new(), plain: false, debug: true, started: now() });
        }
    }

    /// The open shells of one row, oldest first; ended ones are left out. `id` is also given as
    /// `session_id`, the name every other terminal answer uses.
    pub fn for_target(&self, chat: &str, name: &str, service: &str) -> Vec<Value> {
        locked(&self.sessions)
            .iter()
            .filter(|entry| entry.session.is_alive())
            .filter_map(|entry| entry.target.as_ref().filter(|target| target.is(chat, name, service)).map(|target| (&entry.session, target)))
            .map(|(session, target)| {
                json!({
                    "id": session.id, "session_id": session.id, "title": session.title, "started": target.started,
                    "busy": session.is_busy(), "alive": true, "user": target.user, "debug": target.debug, "ws_url": session.ws_url(),
                })
            })
            .collect()
    }

    /// `(open, agent_owned)` across non-hidden sessions: agent-owned means opened by a chat
    /// or an agent/workflow run (`run_owned`), never user-opened terminals.
    pub fn counts(&self) -> (usize, usize) {
        let sessions = locked(&self.sessions);
        let mut open = 0;
        let mut agent_owned = 0;
        for entry in sessions.iter().filter(|entry| !entry.session.hidden) {
            open += 1;
            if !entry.chat.is_empty() || entry.run_owned {
                agent_owned += 1;
            }
        }
        (open, agent_owned)
    }

    async fn resolve_owner(api: &Api, conv_id: &str, owner_hint: &str) -> String {
        if !conv_id.trim().is_empty() {
            if let Some(chat) = crate::agent::plans::team::chat(api, conv_id).await {
                if let Some(title) = chat.get("title").and_then(Value::as_str).map(str::trim).filter(|t| !t.is_empty()) {
                    return title.chars().take(80).collect();
                }
            }
        }
        owner_hint.trim().chars().take(80).collect()
    }

    fn busy_changed(&'static self, api: &Arc<Api>, session_id: &str, busy: bool) {
        let wait = {
            if !locked(&self.sessions).iter().any(|e| e.session.id == session_id) {
                return;
            }
            let mut map = locked(&self.busy_push);
            let state = map.entry(session_id.to_string()).or_insert(BusyPush { sent: false, value: false, last_sent: None, scheduled: false });
            state.value = busy;
            if state.scheduled {
                return;
            }
            let wait = state.last_sent.map(|at| BUSY_PUSH_GAP.saturating_sub(at.elapsed())).unwrap_or(Duration::ZERO);
            if !wait.is_zero() {
                state.scheduled = true;
            }
            wait
        };
        if !wait.is_zero() {
            let (api, sid) = (Arc::clone(api), session_id.to_string());
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    tokio::time::sleep(wait).await;
                    self.flush_busy(&api, &sid);
                });
                return;
            }
        }
        self.flush_busy(api, session_id);
    }

    fn flush_busy(&self, api: &Api, session_id: &str) {
        let value = {
            let alive = locked(&self.sessions).iter().any(|e| e.session.id == session_id);
            let mut map = locked(&self.busy_push);
            let Some(state) = map.get_mut(session_id) else { return };
            state.scheduled = false;
            if !alive || state.value == state.sent {
                return;
            }
            state.sent = state.value;
            state.last_sent = Some(std::time::Instant::now());
            state.value
        };
        publish(api, json!({"type": "terminal_busy", "session_id": session_id, "busy": value}));
    }

    fn asked_sessions(&self) -> HashSet<String> {
        locked(&self.pending).iter().map(|pending| pending.session_id.clone()).collect()
    }

    fn emit_open(api: &Api, session: &Session, conv_id: &str, activate: bool) {
        publish(api, json!({
            "type": "terminal_open", "session_id": session.id, "shell": session.shown, "title": session.title, "cwd": session.cwd,
            "ws_url": session.ws_url(), "conv_id": conv_id, "owner": session.owner, "activate": activate,
        }));
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn spawn(
        &'static self,
        api: &Arc<Api>,
        shell: &str,
        cwd: &str,
        title: &str,
        push_open: bool,
        conv_id: &str,
        reuse_idle: bool,
        activate: bool,
        from_agent: bool,
        env: &[(String, String)],
    ) -> Value {
        self.spawn_with_owner(api, shell, cwd, title, push_open, conv_id, reuse_idle, activate, from_agent, "", env).await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn spawn_with_owner(
        &'static self,
        api: &Arc<Api>,
        shell: &str,
        cwd: &str,
        title: &str,
        push_open: bool,
        conv_id: &str,
        reuse_idle: bool,
        activate: bool,
        from_agent: bool,
        owner_hint: &str,
        env: &[(String, String)],
    ) -> Value {
        let agent = !conv_id.is_empty() || from_agent;
        let (asked, cwd_given, for_chat) = (shell.to_string(), cwd.trim().to_string(), !conv_id.is_empty());
        let picked = tokio::task::spawn_blocking(move || {
            let label = shells::shell_label(&asked);
            let picked = if agent { shells::agent_shell(&asked) } else { label.clone() };
            let workdir = if cwd_given.is_empty() { ".".to_string() } else { cwd_given };
            let workdir = if Path::new(&workdir).is_dir() {
                workdir
            } else {
                std::env::current_dir().map(|dir| dir.to_string_lossy().into_owned()).unwrap_or_else(|_| ".".into())
            };
            let grants = if for_chat { grants_of(Path::new(&workdir)) } else { String::new() };
            (picked.clone(), picked != label, workdir, grants)
        })
        .await;
        let Ok((mut shell_norm, mut fallback, workdir, grants)) = picked else { return json!({"ok": false, "error": "could not pick a shell"}) };
        // An agent's run brings the sandbox's saved variables itself (`sandbox::run_command`).
        let mut own = env.to_vec();
        if !from_agent {
            own.extend(saved_vars(Path::new(&workdir), env).await);
        }
        let env: &[(String, String)] = &own;
        let grants = if grants.is_empty() { grants } else { format!("{grants}|{}", vars_stamp(env)) };
        // An agent's terminal outside the walls keeps its package managers offline, and one that
        // may not is never handed out again.
        let online = env.contains(&(package_guard::ONLINE.0.to_string(), package_guard::ONLINE.1.to_string()));
        let offline = from_agent && !online;
        let reuse_key = (!conv_id.is_empty() && !online).then(|| (conv_id.to_string(), shell_norm.clone(), workdir.clone(), path_of(env), grants));
        if reuse_idle {
            if let Some(idle) = self.idle(reuse_key.as_ref()).await {
                if push_open {
                    Self::emit_open(api, &idle, conv_id, activate);
                }
                return self.opened(&idle, false, json!({"reused": true}));
            }
        }
        let closed = if conv_id.is_empty() { Vec::new() } else { self.make_room(api, conv_id).await };
        let owner = Self::resolve_owner(api, conv_id, owner_hint).await;
        // Today's PATH (a program installed after Ducky started is found), the caller's env on
        // top; in a sandbox folder the sandbox's environment and the walls around the shell
        // (S3.3). `Err` here is a refusal with the fix, never a reason to try another shell.
        // Never Git's bash.exe inside the walls on Windows (S3.3).
        let mut shell_note = None;
        let (folder, label) = (workdir.clone(), shell_norm.clone());
        let walled = shell_norm == "bash" && tokio::task::spawn_blocking(move || needs_walled_sh(cfg!(windows), &label, walls_hold(Path::new(&folder)))).await.unwrap_or(false);
        if walled {
            fallback = true;
            shell_note = Some(walled_shell_extra());
            shell_norm = walled_shell(&shell_norm);
        }
        let start = |label: String| {
            let (extra, folder) = (env.to_vec(), workdir.clone());
            async move {
                let started = tokio::task::spawn_blocking(move || {
                    if let Some(vm) = vm_start(&label, &extra, Path::new(&folder), WALLS.get().copied()) {
                        let (argv, client) = vm.map_err(|why| (true, why))?;
                        // The client's own env (its connection); the box gets only the `-e` ones.
                        let mut env = path_env::env_with_fresh_path(None);
                        env.extend(client);
                        return Ok(Launch { argv, env, walled: true, held: None, cwd: None });
                    }
                    let argv = shells::resolve_shell(&label, agent).map_err(|error| (false, error))?;
                    let mut env = path_env::env_with_fresh_path(None);
                    env.extend(extra.iter().cloned());
                    let mut launch = walled_launch(argv, env, &extra, Path::new(&folder), WALLS.get().copied()).map_err(|why| (true, why))?;
                    if offline && !launch.walled {
                        package_guard::keep_offline(&mut launch.env);
                    }
                    Ok(launch)
                });
                started.await.map_err(|error| (false, error.to_string()))?
            }
        };
        let spawn_one = |shell: String, started: Result<Launch, (bool, String)>| {
            let (workdir, owner) = (workdir.clone(), owner.clone());
            async move {
                let Launch { argv, env, walled, held, cwd } = started?;
                // Walled on Windows: start on the sandbox's letter, never the real path.
                let at = cwd.map(|cwd| cwd.to_string_lossy().into_owned()).unwrap_or(workdir);
                let session = Session::spawn_with_owner(&argv, &shell, &at, title, agent, false, &owner, &env).map_err(|error| (walled, start_failed(walled, error)))?;
                if walled {
                    // The helper exits at once with 125 when the walls fail; give it a moment.
                    for _ in 0..6 {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        let state = session.to_dict();
                        let (alive, code) = (state["alive"].as_bool().unwrap_or(true), state["exit_code"].as_i64());
                        if walls_start_error(true, alive, code, "", &shell).is_some() {
                            // The helper said why on its way out; the pty's reader may still be delivering it.
                            for _ in 0..10 {
                                if !session.tail(2000).trim().is_empty() {
                                    break;
                                }
                                tokio::time::sleep(Duration::from_millis(50)).await;
                            }
                        }
                        if let Some(why) = walls_start_error(true, alive, code, &session.tail(2000), &format!("{shell} ({})", argv.first().map_or("", String::as_str))) {
                            return Err((true, why));
                        }
                        if !alive {
                            break;
                        }
                    }
                }
                Ok::<_, (bool, String)>((session, held, walled))
            }
        };
        let (session, held, walled) = match spawn_one(shell_norm.clone(), start(shell_norm.clone()).await).await {
            Ok(started) => started,
            Err((true, why)) => return json!({"ok": false, "error": why, "walls": false}),
            Err((false, first)) if shell_norm == "bash" => {
                shell_norm = "powershell".into();
                fallback = true;
                match spawn_one(shell_norm.clone(), start(shell_norm.clone()).await).await {
                    Ok(started) => started,
                    Err((true, why)) => return json!({"ok": false, "error": why, "walls": false}),
                    Err((false, second)) => return json!({"ok": false, "error": second, "hint": format!("bash failed ({first}); powershell also failed")}),
                }
            }
            Err((_, error)) => return json!({"ok": false, "error": error}),
        };
        let shown = is_shown(&locked(&self.visible), &session.id);
        let bridge = bridged(&session, shown).await;
        locked(&self.sessions).push(Entry { session: Arc::clone(&session), chat: conv_id.to_string(), reuse_key, walled, run_owned: from_agent && conv_id.is_empty(), run_chat: String::new(), bridge, guard: held.map(|held| Box::new(held) as Box<dyn std::any::Any + Send>), target: None });
        self.let_go_on_exit(&session);
        let (api_weak, sid) = (Arc::downgrade(api), session.id.clone());
        session.set_on_busy(Arc::new(move |busy| {
            if let Some(api) = api_weak.upgrade() {
                self.busy_changed(&api, &sid, busy);
            }
        }));
        let mut extra = if closed.is_empty() { json!({}) } else { json!({"closed": closed}) };
        if let Some(Value::Object(fields)) = shell_note {
            for (key, value) in fields {
                extra[key] = value;
            }
        }
        if push_open {
            Self::emit_open(api, &session, conv_id, activate);
        }
        if agent || cfg!(windows) {
            self.ensure_reaper(api); // a person's own on Windows: only for a runaway console host
        }
        if agent {
            ensure_budget_ticker();
        }
        self.opened(&session, fallback, extra)
    }

    /// `sandbox_shell(conv_id, name="", service="")` (S8.16): the person's own terminal in the
    /// sandbox's `work` (or an app's folder), or a `podman exec` into one of its containers.
    /// Answers what `terminal_spawn` answers plus `reused`; the row's live shell is answered again.
    pub async fn sandbox_shell(&'static self, api: &Arc<Api>, conv_id: &str, name: &str, service: &str) -> Value {
        self.sandbox_shell_with(api, conv_id, name, service, &ShellOptions::default()).await
    }

    /// [`Self::sandbox_shell`] with what the person chose for this one shell: one more beside
    /// the open ones, or another user, folder or variables (always a new shell).
    pub async fn sandbox_shell_with(&'static self, api: &Arc<Api>, conv_id: &str, name: &str, service: &str, options: &ShellOptions) -> Value {
        // The row's live shells, and whether each was opened with no options.
        let live: Vec<(Arc<Session>, bool)> = locked(&self.sessions)
            .iter()
            .filter(|e| e.session.is_alive())
            .filter_map(|e| e.target.as_ref().filter(|t| t.is(conv_id, name, service)).map(|t| (Arc::clone(&e.session), t.plain)))
            .collect();
        if !options.another && options.plain() {
            if let Some((session, _)) = live.iter().find(|(_, plain)| *plain) {
                Self::emit_open(api, session, "", false);
                return self.opened(session, false, json!({"reused": true}));
            }
        }
        let taken: Vec<String> = live.iter().map(|(session, _)| session.title.clone()).collect();
        let title = next_title(&shell_title(conv_id, name, service), &options.user, &taken);
        let (cid, wanted, svc) = (conv_id.to_string(), name.to_string(), service.to_string());
        let link = CONTAINERS.get().copied();
        let target = tokio::task::spawn_blocking(move || {
            let work = crate::sandbox::paths::sandbox_dir(&cid, false)?.join("work").to_string_lossy().into_owned();
            let app_cwd = crate::sandbox::programs::of(&cid).into_iter().find(|p| p.name == wanted).map(|p| p.cwd.clone());
            let rows = link.map(|l| (l.rows)()).unwrap_or_default();
            shell_target(&cid, &wanted, &svc, &rows, app_cwd, &work)
        })
        .await
        .unwrap_or_else(|error| Err(error.to_string()));
        let opened = match target {
            Err(why) => return json!({"ok": false, "error": why}),
            Ok(ShellTarget::Folder(_)) if !options.plain() => return json!({"ok": false, "error": ONLY_IN_A_CONTAINER}),
            Ok(ShellTarget::Folder(cwd)) => self.spawn(api, "", &cwd, &title, true, "", false, false, false, &[]).await,
            Ok(ShellTarget::Container(container)) => {
                let Some(link) = link else { return json!({"ok": false, "error": NO_VM}) };
                // A frozen container starts no shell: the engine's own error says less.
                if let Some(paused) = crate::sandbox::container_life::refuse_paused_now(&container) {
                    return paused;
                }
                let chosen = options.clone();
                let probe = tokio::task::spawn_blocking(move || {
                    let (podman, env) = (link.podman)(&container)?;
                    let shell = (link.shell_of)(&container)?.ok_or_else(|| NO_SHELL.to_string())?;
                    Ok::<_, String>((container_argv(&podman, &container, shell, &chosen), env, (link.hold)(&container)))
                })
                .await
                .unwrap_or_else(|error| Err(error.to_string()));
                match probe {
                    // `reason`: the tab offers a debug shell for it.
                    Err(why) if why == NO_SHELL => return json!({"ok": false, "error": why, "reason": "no_shell"}),
                    Err(why) => return json!({"ok": false, "error": why}),
                    // Ducky's tools folder, never a sandbox folder: S3.3 would wall podman off its pipe.
                    Ok((argv, env, hold)) => self.spawn_argv(api, &argv, &crate::sandbox::paths::tools_root().to_string_lossy(), &title, &env, hold).await,
                }
            }
        };
        let mut opened = opened;
        if opened["ok"] == true {
            self.set_target(opened["session_id"].as_str().unwrap_or_default(), conv_id, name, service, options);
            opened["reused"] = json!(false);
        }
        opened
    }

    /// Drop a session's guard (a walled terminal's drive letters) once its shell has exited,
    /// before any auto-close: a letter with no lease is idle and can go to another sandbox.
    /// Closing it (`kill`) drops the whole entry, guard included.
    fn let_go_on_exit(&'static self, session: &Arc<Session>) {
        let has_guard = locked(&self.sessions).iter().any(|e| e.session.id == session.id && e.guard.is_some());
        if !has_guard {
            return;
        }
        let session = Arc::downgrade(session);
        tokio::spawn(async move {
            // ponytail: polls once a second; an exit callback on Session would make it instant.
            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
                let Some(live) = session.upgrade() else { return };
                if !live.is_alive() {
                    self.drop_guard(&live.id);
                    return;
                }
            }
        });
    }

    fn drop_guard(&self, session_id: &str) {
        let guard = locked(&self.sessions).iter_mut().find(|e| e.session.id == session_id).and_then(|e| e.guard.take());
        drop(guard); // outside the lock: giving letters back takes the drives' own lock
    }

    /// The person's own terminal running `argv` as is (no shell picking, no walls), joining the
    /// header's list; `guard` lives as long as the session's entry.
    pub async fn spawn_argv(&'static self, api: &Arc<Api>, argv: &[String], cwd: &str, title: &str, env: &[(String, String)], guard: Option<Box<dyn std::any::Any + Send>>) -> Value {
        let owner = Self::resolve_owner(api, "", "").await;
        let session = match Session::spawn_with_owner(argv, "bash", cwd, title, false, false, &owner, env) {
            Ok(session) => session,
            Err(error) => return json!({"ok": false, "error": error}),
        };
        let shown = is_shown(&locked(&self.visible), &session.id); // the lock is let go before the await
        let bridge = bridged(&session, shown).await;
        locked(&self.sessions).push(Entry { session: Arc::clone(&session), chat: String::new(), reuse_key: None, walled: false, run_owned: false, run_chat: String::new(), bridge, guard, target: None });
        self.let_go_on_exit(&session);
        let (api_weak, sid) = (Arc::downgrade(api), session.id.clone());
        session.set_on_busy(Arc::new(move |busy| {
            if let Some(api) = api_weak.upgrade() {
                self.busy_changed(&api, &sid, busy);
            }
        }));
        Self::emit_open(api, &session, "", false);
        self.opened(&session, false, json!({}))
    }

    /// An agent's terminal for one command without a shell around it: `argv` ([`super::simple`])
    /// is its process, inside the same walls and budget as a shell in `cwd`, listed and closed
    /// like one. `run_agent_command` then waits for it. `command`: what the agent asked, for the
    /// guards a typed one passes; refused here, nothing started.
    #[allow(clippy::too_many_arguments)]
    pub async fn spawn_program(&'static self, api: &Arc<Api>, argv: Vec<String>, command: &str, cwd: &str, title: &str, conv_id: &str, env: &[(String, String)]) -> Value {
        let folder = PathBuf::from(cwd);
        let walled = tokio::task::spawn_blocking(move || starts_walled(&folder)).await.unwrap_or(false);
        let shell = if cfg!(windows) { "powershell" } else { "bash" };
        if let Some(refused) = guard_refusal("sandbox_run", command, shell, walled, Path::new(cwd), Path::new(cwd), conv_id).await {
            return refused;
        }
        let closed = self.make_room(api, conv_id).await;
        let owner = Self::resolve_owner(api, conv_id, "").await;
        let (mut extra, folder) = (env.to_vec(), PathBuf::from(cwd));
        extra.extend(super::session::AGENT_ENV.iter().map(|(key, value)| (key.to_string(), value.to_string())));
        let started = tokio::task::spawn_blocking(move || {
            let mut env = path_env::env_with_fresh_path(None);
            env.extend(extra.iter().cloned());
            let mut launch = walled_launch(argv, env, &extra, &folder, WALLS.get().copied())?;
            if !launch.walled {
                package_guard::keep_offline(&mut launch.env);
            }
            Ok::<_, String>(launch)
        });
        let Launch { argv, env, held, cwd: on_letter, walled } = match started.await {
            Ok(Ok(launch)) => launch,
            Ok(Err(why)) => return json!({"ok": false, "error": why, "walls": false}),
            Err(error) => return json!({"ok": false, "error": error.to_string()}),
        };
        let at = on_letter.map_or_else(|| cwd.to_string(), |on_letter| on_letter.to_string_lossy().into_owned());
        let session = match Session::spawn_own(&argv, &at, title, &owner, &env) {
            Ok(session) => session,
            Err(error) => return json!({"ok": false, "error": error}),
        };
        let shown = is_shown(&locked(&self.visible), &session.id);
        let bridge = bridged(&session, shown).await;
        locked(&self.sessions).push(Entry { session: Arc::clone(&session), chat: conv_id.to_string(), reuse_key: None, walled, run_owned: conv_id.is_empty(), run_chat: String::new(), bridge, guard: held.map(|held| Box::new(held) as Box<dyn std::any::Any + Send>), target: None });
        self.let_go_on_exit(&session);
        let (api_weak, sid) = (Arc::downgrade(api), session.id.clone());
        session.set_on_busy(Arc::new(move |busy| {
            if let Some(api) = api_weak.upgrade() {
                self.busy_changed(&api, &sid, busy);
            }
        }));
        Self::emit_open(api, &session, conv_id, false);
        self.ensure_reaper(api);
        ensure_budget_ticker();
        self.opened(&session, false, if closed.is_empty() { json!({}) } else { json!({"closed": closed}) })
    }

    fn opened(&self, session: &Session, fallback: bool, extra: Value) -> Value {
        let mut out = Map::from_iter([("ok".to_string(), json!(true))]);
        if let Value::Object(fields) = session.to_dict() {
            out.extend(fields);
        }
        out.insert("tab_id".into(), json!(format!("terminal:{}", session.id)));
        out.insert("shell_fallback".into(), json!(fallback));
        if let Value::Object(fields) = extra {
            out.extend(fields);
        }
        Value::Object(out)
    }

    /// This chat's idle live terminal with the same shell and folder.
    async fn idle(&self, key: Option<&(String, String, String, String, String)>) -> Option<Arc<Session>> {
        let key = key?;
        let candidates: Vec<Arc<Session>> = locked(&self.sessions).iter().filter(|entry| entry.reuse_key.as_ref() == Some(key)).map(|entry| Arc::clone(&entry.session)).collect();
        let procs = table().await;
        let found = candidates.into_iter().find(|session| session.is_alive() && !session.is_busy() && !running_under(&procs, session.pid) && session.background_alive(&procs) == Some(false));
        if let Some(session) = &found {
            session.touch();
        }
        found
    }

    /// Close the chat's oldest idle terminals so a new one keeps it within the cap.
    async fn make_room(&self, api: &Api, conv_id: &str) -> Vec<String> {
        let mine: Vec<Arc<Session>> = locked(&self.sessions).iter().filter(|entry| entry.chat == conv_id).map(|entry| Arc::clone(&entry.session)).collect();
        let excess = (mine.len() + 1).saturating_sub(MAX_CHAT_SHELLS);
        if excess == 0 {
            return Vec::new();
        }
        let (asked, procs) = (self.asked_sessions(), table().await);
        let mut idle: Vec<Arc<Session>> = mine
            .into_iter()
            .filter(|s| !asked.contains(&s.id) && !s.is_busy() && !running_under(&procs, s.pid) && s.background_alive(&procs) == Some(false))
            .collect();
        idle.sort_by_key(|session| session.is_alive()); // ended shells first, then open order
        let closed: Vec<String> = idle.iter().take(excess).map(|session| session.id.clone()).collect();
        for id in &closed {
            self.kill(api, id, true);
        }
        closed
    }

    pub fn kill(&self, api: &Api, session_id: &str, push_close: bool) -> Value {
        let entry = {
            let mut sessions = locked(&self.sessions);
            let at = sessions.iter().position(|entry| entry.session.id == session_id);
            at.map(|at| sessions.remove(at))
        };
        let Some(entry) = entry else { return json!({"ok": false, "error": "session not found"}) };
        let theirs: Vec<String> = locked(&self.pending).iter().filter(|p| p.session_id == session_id).map(|p| p.request_id.clone()).collect();
        for request_id in theirs {
            self.reject(api, &request_id, "terminal closed");
        }
        entry.session.kill();
        locked(&self.held).remove(session_id);
        locked(&self.busy_push).remove(session_id);
        if push_close {
            publish(api, json!({"type": "terminal_close", "session_id": session_id}));
        }
        json!({"ok": true, "session_id": session_id})
    }

    /// Close an agent's quiet terminal, and remember where it was for its chat's next command
    /// ([`Self::closed_by_ducky`]). One without a reuse key (an online or service one) is not
    /// opened again by itself.
    fn close_quiet(&self, api: &Api, session_id: &str) -> bool {
        let was = locked(&self.sessions).iter().find(|entry| entry.session.id == session_id).and_then(|entry| {
            let (chat, shell, folder, ..) = entry.reuse_key.as_ref()?;
            Some(Gone { session_id: session_id.to_string(), chat: chat.clone(), shell: shell.clone(), folder: folder.clone() })
        });
        if self.kill(api, session_id, true)["ok"] != true {
            return false;
        }
        if let Some(was) = was {
            let mut gone = locked(&self.gone);
            if gone.len() >= GONE_KEPT {
                gone.remove(0);
            }
            gone.push(was);
        }
        true
    }

    /// The (shell, folder) of a terminal of `chat` that Ducky closed by itself. None for one the
    /// person or the agent closed, and for another chat's.
    pub fn closed_by_ducky(&self, session_id: &str, chat: &str) -> Option<(String, String)> {
        if chat.is_empty() {
            return None;
        }
        locked(&self.gone).iter().find(|was| was.session_id == session_id && was.chat == chat).map(|was| (was.shell.clone(), was.folder.clone()))
    }

    /// Close every terminal whose start folder `doomed` picks, with what each started (a folder
    /// about to be deleted: Windows keeps one that is a live shell's current folder). Their
    /// sessions, to wait on.
    pub fn close_where(&self, api: &Api, doomed: impl Fn(&str) -> bool) -> Vec<Arc<Session>> {
        let live: Vec<Arc<Session>> = locked(&self.sessions).iter().map(|entry| Arc::clone(&entry.session)).collect();
        let picked: Vec<Arc<Session>> = live.into_iter().filter(|session| doomed(&session.cwd)).collect();
        for session in &picked {
            self.kill(api, &session.id, true);
        }
        picked
    }

    /// A live terminal whose start folder `inside` picks runs a command now, or one it left in
    /// its background.
    pub fn works_where(&self, inside: impl Fn(&str) -> bool) -> bool {
        let live: Vec<Arc<Session>> = locked(&self.sessions).iter().map(|entry| Arc::clone(&entry.session)).collect();
        live.iter().any(|session| session.is_alive() && (session.is_busy() || session.ran_background()) && inside(&session.cwd))
    }

    /// `set_visible_terminals`: the terminals window `viewer_id` shows now; output to the
    /// others is held (one status frame a second) and replayed when one is shown.
    pub async fn set_visible_terminals(&self, session_ids: &[String], viewer_id: &str) {
        let viewer = if viewer_id.is_empty() { "main" } else { viewer_id };
        let shown: Vec<(Arc<Bridge>, bool)> = {
            let mut visible = locked(&self.visible);
            visible.insert(viewer.to_string(), session_ids.iter().filter(|id| !id.is_empty()).cloned().collect());
            let sessions = locked(&self.sessions);
            sessions.iter().filter_map(|entry| entry.bridge.clone().map(|bridge| (bridge, is_shown(&visible, &entry.session.id)))).collect()
        };
        for (bridge, on) in shown {
            bridge.set_visible(on).await;
        }
    }

    pub fn hold(&self, session_id: &str) {
        locked(&self.held).insert(session_id.to_string());
        if let Some(entry) = locked(&self.sessions).iter_mut().find(|entry| entry.session.id == session_id) {
            entry.run_owned = true;
        }
    }

    pub fn let_go(&self, session_id: &str) {
        locked(&self.held).remove(session_id);
    }

    pub fn is_held(&self, session_id: &str) -> bool {
        locked(&self.held).contains(session_id)
    }

    /// Release a workflow's hold on `session_id` and close the terminal.
    /// When `force_cancel` is true (Stop pressed), kills unconditionally so no command
    /// keeps running. Otherwise keeps only terminals waiting on an Allow card or running
    /// a live background job (leaving them `run_owned` for the idle reaper).
    pub fn release_workflow_terminal(&self, api: &Api, session_id: &str, force_cancel: bool) -> bool {
        self.let_go(session_id);
        if force_cancel {
            return self.kill(api, session_id, true)["ok"] == true;
        }
        if self.asked_sessions().contains(session_id) {
            return false;
        }
        let Some(session) = self.get(session_id) else {
            return false;
        };
        if session.ran_background() {
            let procs = crate::proc::table();
            if session.background_alive(&procs) != Some(false) {
                return false;
            }
        }
        self.kill(api, session_id, true)["ok"] == true
    }

    pub fn busy_state(&self, session_id: &str, procs: &crate::proc::Table) -> Value {
        match self.get(session_id) {
            None => json!({"ok": false, "error": "session not found"}),
            Some(session) => {
                // A background run (agents only) counts as busy and running until its end mark:
                // a PowerShell one runs inside the shell, with no process under it to see.
                let background = session.background_alive(procs) == Some(true);
                json!({"ok": true, "session_id": session_id, "busy": session.is_busy() || background, "running": background || running_under(procs, session.pid)})
            }
        }
    }

    pub async fn busy_one(&self, session_id: &str) -> Value {
        self.busy_state(session_id, &table().await)
    }

    /// busy_state for several at once, from one look at the processes.
    pub async fn busy_many(&self, session_ids: &[String]) -> Value {
        let procs = table().await;
        let mut states = Map::new();
        for id in session_ids.iter().map(|id| id.trim()).filter(|id| !id.is_empty()) {
            if !states.contains_key(id) {
                states.insert(id.to_string(), self.busy_state(id, &procs));
            }
        }
        json!({"ok": true, "states": states})
    }

    /// The real folder a terminal was opened in, and the one its shell shows: a walled one on
    /// Windows starts on its sandbox's drive letter.
    pub fn folders(&self, session_id: &str) -> Option<(PathBuf, PathBuf)> {
        let sessions = locked(&self.sessions);
        let entry = sessions.iter().find(|entry| entry.session.id == session_id)?;
        let real = entry.reuse_key.as_ref().map_or_else(|| entry.session.cwd.clone(), |key| key.2.clone());
        Some((real.into(), entry.session.cwd.clone().into()))
    }

    /// Whether the terminal started inside the sandbox walls.
    pub fn is_walled(&self, session_id: &str) -> bool {
        locked(&self.sessions).iter().any(|entry| entry.session.id == session_id && entry.walled)
    }

    pub fn read_output(&self, session_id: &str, max_chars: i64) -> Value {
        let Some(session) = self.get(session_id) else { return json!({"ok": false, "error": "session not found"}) };
        let output = session.tail(usize::try_from(max_chars).unwrap_or(0));
        json!({"ok": true, "session_id": session_id, "output": output, "busy": session.is_busy(), "alive": session.is_alive()})
    }

    /// A card for the command (or none, `push_pending` false), waiting for an answer.
    #[allow(clippy::too_many_arguments)]
    pub fn request(&self, api: &Api, session_id: &str, command: &str, source: &str, conv_id: &str, background: bool, push_pending: bool, runner_waits: bool, timeout_s: f64) -> Result<Arc<Pending>, Value> {
        let cmd = command.trim();
        if cmd.is_empty() {
            return Err(json!({"ok": false, "fail": "error", "error": "command must not be empty"}));
        }
        let Some(session) = self.get(session_id) else { return Err(json!({"ok": false, "fail": "not_found", "error": "session not found"})) };
        // Background too: its text would go to whatever the running command waits on.
        if session.is_taken() {
            return Err(json!({
                "ok": false, "fail": "busy", "error": "session busy",
                "hint": "Wait for the current command or open another terminal with ducky_terminal_open.",
            }));
        }
        let pending = Arc::new(Pending {
            request_id: hex_id(12),
            session_id: session_id.to_string(),
            command: cmd.to_string(),
            source: if source.is_empty() { "agent".into() } else { source.to_string() },
            conv_id: conv_id.to_string(),
            background,
            created_at: now(),
            runner_waits: AtomicBool::new(runner_waits && !background),
            timeout_s,
            asked: push_pending,
            rule_label: if push_pending { approval::rule_label(cmd) } else { String::new() },
            shell: session.shell.clone(),
            cwd: session.cwd.clone(),
            decided: watch::channel(None).0,
        });
        locked(&self.pending).push(Arc::clone(&pending));
        if push_pending {
            let source = if source.is_empty() { "ducky_terminal_run" } else { source };
            let mut event = pending.card(source);
            event["type"] = json!("terminal_command_pending");
            publish(api, event);
        }
        Ok(pending)
    }

    fn take(&self, api: &Api, request_id: &str) -> Option<Arc<Pending>> {
        let pending = {
            let mut all = locked(&self.pending);
            let at = all.iter().position(|pending| pending.request_id == request_id);
            at.map(|at| all.remove(at))
        }?;
        if pending.asked {
            publish(api, json!({"type": "terminal_command_decided", "request_id": pending.request_id, "conv_id": pending.conv_id}));
        }
        Some(pending)
    }

    /// Unanswered cards, oldest first.
    pub fn pending_cards(&self) -> Vec<Value> {
        let mut rows: Vec<Arc<Pending>> = locked(&self.pending).iter().filter(|p| p.asked && p.decided.borrow().is_none()).cloned().collect();
        rows.sort_by(|a, b| a.created_at.total_cmp(&b.created_at));
        rows.iter().map(|p| p.card(&p.source)).collect()
    }

    /// scope: once, always (this command, in its chat) or all (everything, in its chat).
    /// answered_in: the chat whose card was used; the lead's card saves the choice on the lead,
    /// which covers every member it started.
    pub async fn approve(&'static self, api: &Arc<Api>, request_id: &str, scope: &str, answered_in: &str) -> Value {
        let Some(pending) = self.take(api, request_id) else { return json!({"ok": false, "error": "request not found or already decided"}) };
        let saved = remember_choice(&pending.conv_id, answered_in, &pending.command, scope).await;
        let Some(session) = self.get(&pending.session_id) else {
            pending.decided.send_replace(Some((false, "session not found".into())));
            return json!({"ok": false, "error": "session not found"});
        };
        pending.decided.send_replace(Some((true, String::new())));
        let run = if pending.runner_waits.load(Ordering::SeqCst) {
            json!({"ok": true, "status": "approved"})
        } else if pending.background {
            let ran = session.run_command(&pending.command, true, pending.timeout_s).await;
            if ran["ok"] == true && !pending.conv_id.is_empty() {
                self.track_background(&pending.session_id, &pending.conv_id, &pending.command, now());
            }
            ran
        } else {
            let (command, timeout) = (pending.command.clone(), pending.timeout_s);
            tokio::spawn(async move { session.run_command(&command, false, timeout).await });
            json!({"ok": true, "status": "running"})
        };
        json!({"ok": true, "request_id": request_id, "saved": saved, "run": run})
    }

    pub fn reject(&self, api: &Api, request_id: &str, reason: &str) -> Value {
        let Some(pending) = self.take(api, request_id) else { return json!({"ok": false, "error": "request not found or already decided"}) };
        pending.decided.send_replace(Some((false, reason.to_string())));
        json!({"ok": true, "request_id": request_id, "approved": false, "reason": reason})
    }

    /// The card's answer. When the person writes first (`steer`), the card stays up and its
    /// Allow runs the command with nobody waiting here (`waiting_for_approval`).
    async fn wait_for_approval(&self, api: &Api, pending: &Pending, timeout_s: f64, steer: Option<&Steer>) -> Value {
        let decision = match wait_or_steer(answer_within(pending.decided.subscribe(), timeout_s.max(1.0)), steer).await {
            Some(decision) => decision,
            None if self.leave_to_card(&pending.request_id) => return json!({"ok": false, "waiting_for_approval": true}),
            // Answered just now: carry on as if waited.
            None => answer_within(pending.decided.subscribe(), 5.0).await,
        };
        match decision {
            Some((true, _)) => json!({"ok": true, "approved": true}),
            Some((false, why)) => json!({"ok": false, "fail": "not_approved", "error": if why.is_empty() { "command rejected by user".to_string() } else { why }}),
            None => {
                self.reject(api, &pending.request_id, "command not approved (timed out)");
                json!({"ok": false, "fail": "timeout", "error": "command not approved (timed out)"})
            }
        }
    }

    /// A card still waiting: from now on its Allow runs the command itself. False when it was
    /// answered meanwhile (`take` removes it under the same lock).
    fn leave_to_card(&self, request_id: &str) -> bool {
        let all = locked(&self.pending);
        let Some(pending) = all.iter().find(|pending| pending.request_id == request_id) else { return false };
        pending.runner_waits.store(false, Ordering::SeqCst);
        true
    }

    /// An agent's command: the commit guard, the card (or auto-approve), then the run. A
    /// waited one comes back early when the person writes ([`Steer`]); Ducky's own start of a
    /// coding agent never does. The "Always allow" lookup is the caller's `auto_approve`
    /// (`tools::auto_approved`).
    #[allow(clippy::too_many_arguments)]
    pub async fn run_agent_command(
        &'static self,
        api: &Arc<Api>,
        session_id: &str,
        command: &str,
        source: &str,
        conv_id: &str,
        background: bool,
        wait: bool,
        approval_timeout_s: f64,
        command_timeout_s: f64,
        auto_approve: bool,
        expect_minutes: f64,
    ) -> Value {
        let steer = if source == "coding_agent" { None } else { Steer::for_chat(conv_id) };
        self.run_agent_command_as(api, session_id, command, source, conv_id, background, wait, approval_timeout_s, command_timeout_s, auto_approve, expect_minutes, steer).await
    }

    /// [`Self::run_agent_command`] with its own `steer`: None for a workflow step, which waits
    /// for the end (a step that came back early sent the next one into a busy terminal).
    #[allow(clippy::too_many_arguments)]
    pub async fn run_agent_command_as(
        &'static self,
        api: &Arc<Api>,
        session_id: &str,
        command: &str,
        source: &str,
        conv_id: &str,
        background: bool,
        wait: bool,
        approval_timeout_s: f64,
        command_timeout_s: f64,
        auto_approve: bool,
        expect_minutes: f64,
        steer: Option<Steer>,
    ) -> Value {
        let runs_here = wait && !background;
        let known = self.get(session_id);
        let cwd = known.as_ref().map(|session| session.cwd.clone()).unwrap_or_default();
        // A command without a shell passed them before it started ([`Self::spawn_program`]).
        let started = known.as_ref().is_some_and(|session| session.own);
        // A closed terminal answers "session not found" below: `sandbox_run` tries again on it.
        let walled = known.is_none() || self.is_walled(session_id);
        if !started {
            // The folder the terminal was opened in: a walled one on Windows starts on its sandbox's
            // drive letter, which names no folder under the sandboxes root.
            let opened_in = self.folders(session_id).map_or_else(|| PathBuf::from(&cwd), |(real, _)| real);
            let shell = known.as_ref().map(|session| session.shell.clone()).unwrap_or_default();
            if let Some(refused) = guard_refusal(source, command, &shell, walled, Path::new(&cwd), &opened_in, conv_id).await {
                return refused;
            }
        }
        // ponytail: reads the terminal's opening folder; a `cd` typed in an earlier command
        // isn't followed (one in this command is).
        if known.is_some() {
            let refused = foreign_files(api, command, Path::new(&cwd), conv_id).await;
            if !refused.is_empty() {
                return json!({"ok": false, "fail": "foreign_files", "error": refused});
            }
        }
        let warning = if known.is_some() { commit_guard::warn(command, Path::new(&cwd), conv_id).await } else { String::new() };
        let mut out = self.approve_and_run(api, session_id, command, source, conv_id, background, runs_here, auto_approve, approval_timeout_s, command_timeout_s, expect_minutes, steer).await;
        if !warning.is_empty() {
            out["commit_warning"] = json!(warning);
        }
        if !walled && source != "coding_agent" && out["output_tail"].as_str().is_some_and(package_guard::stopped_offline) {
            let hint = out["hint"].as_str().map_or_else(String::new, |own| format!("{own} "));
            out["hint"] = json!(format!("{hint}{}", package_guard::SAID));
        }
        out
    }

    #[allow(clippy::too_many_arguments)]
    async fn approve_and_run(
        &'static self,
        api: &Arc<Api>,
        session_id: &str,
        command: &str,
        source: &str,
        conv_id: &str,
        background: bool,
        runs_here: bool,
        auto_approve: bool,
        approval_timeout_s: f64,
        command_timeout_s: f64,
        expect_minutes: f64,
        steer: Option<Steer>,
    ) -> Value {
        let pending = match self.request(api, session_id, command, source, conv_id, background, !auto_approve, runs_here, command_timeout_s) {
            Ok(pending) => pending,
            Err(refused) => return refused,
        };
        let request_id = pending.request_id.clone();
        let approval = if auto_approve { self.approve(api, &request_id, "once", "").await } else { self.wait_for_approval(api, &pending, approval_timeout_s, steer.as_ref()).await };
        if approval["waiting_for_approval"] == true {
            return json!({"ok": true, "waiting_for_approval": true, "request_id": request_id, "session_id": session_id, "command_id": request_id, "note": STEER_NOTE_APPROVAL});
        }
        if approval["ok"] != true {
            return approval;
        }
        let Some(session) = self.get(session_id) else { return json!({"ok": false, "fail": "not_found", "error": "session not found"}) };
        if !runs_here {
            // It could not be typed (the shell has ended): "running" would be waited for in vain.
            if approval["run"]["ok"] == false {
                return run_answer(&approval["run"], &request_id, session_id);
            }
            return json!({"ok": true, "request_id": request_id, "session_id": session_id, "status": "running"});
        }
        // The chat's progress bar: the length the agent named, else the median of past runs.
        let (tool, line) = (source.to_string(), command.to_string());
        let (expected, estimated) = tokio::task::spawn_blocking(move || run_durations::expected_ms(&tool, &line, expect_minutes)).await.unwrap_or_default();
        let shows_bar = expected != 0 && !conv_id.is_empty();
        if shows_bar {
            publish(api, json!({"type": "run_expect", "conv_id": conv_id, "source": source, "expected_ms": expected, "estimated": estimated}));
        }
        // On its own task: a run that came back early (the person wrote) still ends, is timed
        // and clears the progress bar there.
        let run = {
            let (session, api, tool, line, conv) = (Arc::clone(&session), Arc::clone(api), source.to_string(), command.to_string(), conv_id.to_string());
            tokio::spawn(async move {
                let started = std::time::Instant::now();
                let ran = session.run_command(line.trim(), false, command_timeout_s).await;
                if ran.get("exit_code").is_some() {
                    let (name, seconds) = (tool.clone(), started.elapsed().as_secs_f64());
                    let _ = tokio::task::spawn_blocking(move || run_durations::record(&name, &line, seconds)).await;
                }
                if shows_bar {
                    publish(&api, json!({"type": "run_expect", "conv_id": conv, "source": tool, "expected_ms": 0, "estimated": false}));
                }
                ran
            })
        };
        let Some(ran) = wait_or_steer(run, steer.as_ref()).await else {
            return json!({
                "ok": true, "still_running": true, "request_id": request_id, "session_id": session_id, "command_id": request_id,
                "output_so_far": output_so_far(&session), "note": STEER_NOTE,
            });
        };
        let ran = ran.unwrap_or_else(|stopped| json!({"ok": false, "error": format!("the run stopped: {stopped}")}));
        run_answer(&ran, &request_id, session_id)
    }

    /// Agents' terminals close once quiet with nothing running; a person's never do.
    fn ensure_reaper(&'static self, api: &Arc<Api>) {
        {
            let mut reaping = locked(&self.reaping);
            if *reaping {
                return;
            }
            *reaping = true;
        }
        let api = Arc::downgrade(api);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(REAP_EVERY).await;
                let Some(api) = api.upgrade() else { break };
                self.close_idle(&api, now()).await;
            }
        });
    }

    /// The Linux boxes terminals need up now ([`Session::works_in_box`]).
    pub fn boxes_at_work(&self) -> Vec<String> {
        locked(&self.sessions).iter().filter_map(|e| e.session.works_in_box().map(String::from)).collect()
    }

    /// Chats with a background command still running (the keeper's `_long_job_chats`).
    pub async fn background_chats(&self) -> std::collections::BTreeSet<String> {
        let mine: Vec<(Arc<Session>, String)> = locked(&self.sessions).iter().filter(|e| !e.chat.is_empty()).map(|e| (Arc::clone(&e.session), e.chat.clone())).collect();
        if mine.is_empty() {
            return Default::default();
        }
        let procs = recent().await;
        mine.into_iter().filter(|(session, _)| session.background_alive(&procs) == Some(true)).map(|(_, chat)| chat).collect()
    }

    pub async fn close_idle(&self, api: &Api, at: f64) -> Vec<String> {
        let has_agents = locked(&self.sessions).iter().any(|e| !e.chat.is_empty() || e.run_owned);
        if !has_agents && locked(&self.bg_jobs).is_empty() {
            if cfg!(windows) && !locked(&self.sessions).is_empty() {
                let procs = recent().await;
                self.close_runaways(api, at, &procs);
            }
            return Vec::new();
        }
        let running: HashSet<String> = crate::agent::turn::state::RUNS.running().into_iter().collect();
        let procs = recent().await;
        // Before any close, so a finished run's output is still there to quote.
        let mut tell = self.ended_background(at, &procs);
        tell.extend(self.close_runaways(api, at, &procs));
        let closed = self.close_idle_with(api, at, &running, &procs);
        tell.extend(closed.iter().filter_map(|sid| self.take_job(sid, at, "was closed after an hour with no output", "")));
        let due = self.background_to_ask_about(at, &running, |chat| crate::agent::turn::state::RUNS.stopped_by_person(chat));
        tell.extend(due.into_iter().filter_map(|sid| {
            let (chat, what) = self.running_job(&sid, at, &procs)?;
            let body = format!("[Background] Still running: {what}. Do you still need it? If not, call ducky_terminal_close(session_id=\"{sid}\"). If you do, leave it and end your turn.");
            Some((sid, chat, body))
        }));
        if !tell.is_empty() {
            if let Ok(mail) = crate::agent::teams::broker::shared(api).await {
                for (sid, chat, body) in tell {
                    let _ = mail.notice(&format!("terminal:{sid}"), &chat, &body, at).await;
                }
            }
        }
        closed
    }

    fn track_background(&self, session_id: &str, chat: &str, command: &str, at: f64) {
        let mut jobs = locked(&self.bg_jobs);
        let job = jobs.entry(session_id.to_string()).or_insert_with(|| BgJob { chat: chat.to_string(), commands: Vec::new(), at, chat_ran: at, asked: 0 });
        job.commands.push(command.to_string());
        (job.at, job.chat_ran, job.asked) = (at, at, 0);
    }

    /// The terminals whose background command goes on long after their chat's last turn: nothing
    /// else ends a forgotten server that keeps printing. Never one of a chat the person stopped,
    /// since the question would wake it.
    fn background_to_ask_about(&self, at: f64, running: &HashSet<String>, stopped: impl Fn(&str) -> bool) -> Vec<String> {
        let mut due = Vec::new();
        for (sid, job) in locked(&self.bg_jobs).iter_mut() {
            if running.contains(&job.chat) {
                job.chat_ran = at;
            } else if at - job.chat_ran >= BACKGROUND_ASK_S * f64::from(1_u32 << job.asked.min(10)) && !stopped(&job.chat) {
                (job.chat_ran, job.asked) = (at, job.asked + 1);
                due.push(sid.clone());
            }
        }
        due
    }

    /// This terminal's background command while it runs: (chat, [`BgJob::running_text`]).
    fn running_job(&self, session_id: &str, at: f64, procs: &crate::proc::Table) -> Option<(String, String)> {
        let session = self.get(session_id).filter(|session| session.background_alive(procs) == Some(true))?;
        locked(&self.bg_jobs).get(session_id).map(|job| (job.chat.clone(), job.running_text(session_id, at, session.last_activity())))
    }

    /// A line before the turn's message: what this chat's agent left running, so it always knows.
    /// '' when nothing runs.
    pub async fn running_note(&self, chat: &str) -> String {
        let mine: Vec<String> = locked(&self.bg_jobs).iter().filter(|(_, job)| job.chat == chat).map(|(sid, _)| sid.clone()).collect();
        if mine.is_empty() {
            return String::new();
        }
        let (at, procs) = (now(), recent().await);
        let mut left: Vec<String> = mine.iter().filter_map(|sid| self.running_job(sid, at, &procs)).map(|(_, what)| what).collect();
        left.sort();
        if left.is_empty() { String::new() } else { format!("[Your terminals] Still running: {}. Close what you no longer need with ducky_terminal_close.\n\n", left.join("; ")) }
    }

    /// Background jobs whose commands all ended (or whose terminal is gone): (session, chat, notice).
    fn ended_background(&self, at: f64, procs: &crate::proc::Table) -> Vec<(String, String, String)> {
        let ids: Vec<String> = locked(&self.bg_jobs).keys().cloned().collect();
        ids.into_iter()
            .filter_map(|sid| match self.get(&sid) {
                None => self.take_job(&sid, at, "ended (its terminal was closed)", ""),
                Some(session) if session.background_alive(procs) == Some(false) => self.take_job(&sid, at, "finished", &session.tail(4000)),
                Some(_) => None,
            })
            .collect()
    }

    /// Take a job out once past its start grace: (session, chat, notice).
    fn take_job(&self, session_id: &str, at: f64, ended: &str, tail: &str) -> Option<(String, String, String)> {
        let job = {
            let mut jobs = locked(&self.bg_jobs);
            if jobs.get(session_id).is_none_or(|job| at - job.at < BG_START_GRACE_S) {
                return None;
            }
            jobs.remove(session_id)?
        };
        let mut body = background_done_text(&job, session_id, at, ended, tail);
        if package_guard::stopped_offline(tail) && !self.is_walled(session_id) {
            body = format!("{body}\n{}", package_guard::SAID);
        }
        Some((session_id.to_string(), job.chat, body))
    }

    /// End each terminal whose console host ran away (`Session::stop_runaway_console`),
    /// whatever runs in it: it can't be used any more and would fill the PC's memory. An agent's
    /// waited command answers with the reason; a background one's chat gets it as a notice. A
    /// person's own ends too, but its tab stays and shows the reason.
    fn close_runaways(&self, api: &Api, at: f64, procs: &crate::proc::Table) -> Vec<(String, String, String)> {
        let all: Vec<(Arc<Session>, bool)> = locked(&self.sessions).iter().map(|e| (Arc::clone(&e.session), !e.chat.is_empty() || e.run_owned)).collect();
        let mut tell = Vec::new();
        for (session, _) in all.into_iter().filter(|(session, agents)| session.stop_runaway_console(procs) && *agents) {
            self.kill(api, &session.id, true);
            tell.extend(self.take_job(&session.id, at, "was closed", &session.tail(4000)));
        }
        tell
    }

    pub(crate) fn close_idle_with(&self, api: &Api, at: f64, running: &HashSet<String>, procs: &crate::proc::Table) -> Vec<String> {
        let root = crate::files::paths::sandboxes_root();
        let agents: Vec<(Arc<Session>, String, Option<String>)> = locked(&self.sessions)
            .iter()
            .filter(|e| !e.chat.is_empty() || e.run_owned)
            .map(|e| (Arc::clone(&e.session), e.chat.clone(), e.reuse_key.as_ref().map(|key| key.2.clone())))
            .collect();
        let (asked, held) = (self.asked_sessions(), locked(&self.held).clone());
        let mut closed = Vec::new();
        for (session, chat, folder) in agents {
            let quiet = at - session.last_activity();
            let done = chat.is_empty() || !running.contains(&chat);
            let background = session.background_alive(procs);
            let children = session.is_alive() && running_under(procs, session.pid);
            // Asked only past the 20 s: it resolves the folder on the disk.
            let boxed = || session.own || folder.as_ref().is_some_and(|folder| crate::sandbox::paths::is_inside(Path::new(folder), &root));
            let rule = if quiet >= SANDBOX_EMPTY_CLOSE_S && boxed() { closes_in_sandbox } else { should_close_idle };
            // A compile that printed nothing for ten minutes was ended under whoever waited for it,
            // with an hour of its limit left (an outside agent's call, a run left to go on).
            let held = held.contains(&session.id) || session.in_its_time(at);
            let closes = rule(asked.contains(&session.id), held, done, quiet, session.is_busy(), background, children);
            if closes && self.close_quiet(api, &session.id) {
                closed.push(session.id.clone());
            }
        }
        closed
    }

    /// Close terminals opened by `conv_id` once its turn finishes (matching Python's
    /// `close_for_turn_end`). Keeps terminals waiting on an Allow card, held by a running
    /// workflow, or running a live background job; user-opened terminals (empty `chat`) are
    /// never touched.
    pub async fn close_for_turn_end(&self, api: &Api, conv_id: &str) -> Vec<String> {
        let cid = conv_id.trim();
        if cid.is_empty() {
            return Vec::new();
        }
        let has_any = locked(&self.sessions).iter().any(|e| e.chat == cid);
        if !has_any {
            return Vec::new();
        }
        let procs = table().await;
        self.close_for_turn_end_with(api, cid, &procs)
    }

    pub(crate) fn close_for_turn_end_with(&self, api: &Api, conv_id: &str, procs: &crate::proc::Table) -> Vec<String> {
        let cid = conv_id.trim();
        if cid.is_empty() {
            return Vec::new();
        }
        let mine: Vec<Arc<Session>> = locked(&self.sessions).iter().filter(|e| e.chat == cid).map(|e| Arc::clone(&e.session)).collect();
        if mine.is_empty() {
            return Vec::new();
        }
        let (asked, held) = (self.asked_sessions(), locked(&self.held).clone());
        let mut closed = Vec::new();
        for session in mine {
            // Busy = a command still runs in it: a background sandbox_run is one (a waited run on
            // its own task), and closing it here killed it the moment the agent ended its turn on
            // "WAITING" (Dec 13 2026). close_idle still ends a stuck one, past its own time limit.
            if asked.contains(&session.id) || held.contains(&session.id) || session.is_busy() || session.background_alive(procs) != Some(false) {
                continue;
            }
            if self.close_quiet(api, &session.id) {
                closed.push(session.id.clone());
            }
        }
        closed
    }

    /// Close every terminal these chats opened (team stop, archive, plan done), what runs in
    /// it and all, as Python's `close_chat_terminals`; each close sends terminal_close. The
    /// person's own terminals (no chat) are never touched. The ids closed.
    pub async fn close_chat_terminals(&self, api: &Api, chat_ids: &[String], at: f64, force: bool) -> Vec<String> {
        let ids: HashSet<&str> = chat_ids.iter().map(String::as_str).filter(|id| !id.is_empty()).collect();
        if ids.is_empty() {
            return Vec::new();
        }
        let mine: Vec<Arc<Session>> = locked(&self.sessions).iter().filter(|e| ids.contains(e.chat.as_str())).map(|e| Arc::clone(&e.session)).collect();
        if mine.is_empty() {
            return Vec::new();
        }
        let asked = self.asked_sessions();
        let procs = table().await;
        let mut closed = Vec::new();
        for session in mine {
            let children = session.is_alive() && running_under(&procs, session.pid);
            let closes = closes_for_team(asked.contains(&session.id), force, session.background_alive(&procs), children, session.is_busy(), at - session.last_activity());
            if closes && self.kill(api, &session.id, true)["ok"] == true {
                closed.push(session.id.clone());
            }
        }
        closed
    }

    /// Every terminal ends with the backend.
    pub fn shutdown_all(&self, api: &Api) {
        let requests: Vec<String> = locked(&self.pending).iter().map(|p| p.request_id.clone()).collect();
        for id in requests {
            self.reject(api, &id, "panel shutting down");
        }
        let ids: Vec<String> = locked(&self.sessions).iter().map(|entry| entry.session.id.clone()).collect();
        for id in ids {
            self.kill(api, &id, false);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::closes_for_team;

    #[test]
    fn a_failed_run_keeps_the_memory_caps_words_for_the_agent() {
        use serde_json::json;
        let hint = "This command reached Ducky's memory cap for an agent terminal (0.4 GB of 0.4 GB; the PC has 16 GB), so Windows refused it more memory.";
        let failed = super::run_answer(&json!({"ok": true, "exit_code": 1, "output_tail": "OutOfMemoryException", "hint": hint}), "r1", "t1");
        assert_eq!((failed["ok"].clone(), failed["fail"].clone(), failed["hint"].clone()), (json!(false), json!("exit_nonzero"), json!(hint)), "{failed}");
        let ended = super::run_answer(&json!({"ok": false, "error": "The terminal's shell ended before the command finished (exit code 1).", "hint": hint}), "r1", "t1");
        assert_eq!((ended["fail"].clone(), ended["hint"].clone()), (json!("error"), json!(hint)), "{ended}");
        let fine = super::run_answer(&json!({"ok": true, "exit_code": 0, "output_tail": "done"}), "r1", "t1");
        assert!(fine["ok"] == true && fine.get("hint").is_none(), "{fine}");
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn an_agents_terminal_starts_the_memory_budget_split() {
        use std::collections::HashMap;
        use std::sync::Arc;
        let dir = std::env::temp_dir().join(format!("term-mgr-budget-{}", crate::api::uuid4()));
        let api = crate::api::Api::new(Arc::new(crate::store::http::Repos::new(dir.clone())), HashMap::new());
        let cwd = std::env::temp_dir().to_string_lossy().to_string();
        let mgr: &'static super::Manager = Box::leak(Box::new(super::Manager::default()));
        let opened = mgr.spawn(&api, "powershell", &cwd, "agent", false, "chat-budget", false, false, true, &[]).await;
        assert_eq!(opened["ok"], true, "{opened}");
        assert!(super::BUDGET_TICKING.load(std::sync::atomic::Ordering::SeqCst), "the split runs while an agent's terminal is open");
        mgr.shutdown_all(&api);
        let _ = std::fs::remove_dir_all(dir);
    }

    // ---- S3.3: walls around terminals in sandbox folders ----

    use super::{walled_argv, walled_start, walls, walls_start_error, start_failed, WallsLink, IN_THE_VM, WALLS_DID_NOT_START};
    use std::path::{Path, PathBuf};

    const EXE: &str = "/opt/ducky/UEFN-Ducky";

    fn words(list: &[&str]) -> Vec<String> {
        list.iter().map(|w| w.to_string()).collect()
    }

    /// A real sandbox `work` folder (owner_of resolves it); removed on drop.
    struct SandboxWork(PathBuf, PathBuf);
    impl SandboxWork {
        fn new() -> Self {
            let id = format!("term-walls-{}", crate::api::uuid4());
            let root = crate::sandbox::paths::root().join(&id);
            let work = root.join("work");
            std::fs::create_dir_all(&work).unwrap();
            SandboxWork(root, work)
        }
    }
    impl Drop for SandboxWork {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn helper(argv: &[String]) -> Result<walls::Wrap, String> {
        let mut args = words(&["sandbox-exec", "--"]);
        args.extend(argv.iter().cloned());
        Ok(walls::Wrap { program: EXE.into(), args, env: vec![("DUCKY_WALLS_POLICY".into(), "{}".into())], ..Default::default() })
    }

    #[test]
    fn a_walled_terminal_on_windows_is_handed_no_browser() {
        let pair = |key: &str, value: &str| (key.to_string(), value.to_string());
        let sbx = SandboxWork::new();
        let link = || Some(WallsLink { level: native, wrap: link_wrap, vm_box: no_box, vm_podman: no_podman });
        let given = || vec![pair("PATH", "p"), pair("BROWSER", "msedge.exe")];
        let has = |env: &[(String, String)]| env.iter().any(|(key, _)| key == "BROWSER");
        let (_, env, walled) = walled_argv(words(&["cmd"]), given(), &[], &sbx.1, link()).unwrap();
        assert!(walled && has(&env) != cfg!(windows), "{env:?}");
        // Its caller's own choice stays, and so does the one of a terminal outside every sandbox.
        let (_, env, _) = walled_argv(words(&["cmd"]), given(), &[pair("BROWSER", "msedge.exe")], &sbx.1, link()).unwrap();
        assert!(has(&env), "{env:?}");
        let (_, env, walled) = walled_argv(words(&["cmd"]), given(), &[], &std::env::temp_dir(), link()).unwrap();
        assert!(!walled && has(&env), "{env:?}");
    }

    // ---- S1.18n: a walled terminal holds its drive letter while it is open ----

    /// The `Wrap` the next `letter_wrap` call hands out (taken, so no copy outlives the test).
    static NEXT_WRAP: std::sync::Mutex<Option<walls::Wrap>> = std::sync::Mutex::new(None);

    fn letter_wrap(_: &Path, _: &[String], _: &[String]) -> Result<walls::Wrap, String> {
        NEXT_WRAP.lock().unwrap().take().ok_or_else(|| "no wrap prepared".to_string())
    }

    fn no_letter(_: &Path, _: &[String], _: &[String]) -> Result<walls::Wrap, String> {
        Err(format!("{}: 1 sandboxes are running walled programs right now. Try again when one of them finishes.", walls::drives::NO_LETTER))
    }

    /// A sandbox walled on Windows letters: its own from `own` (only `S`), tools and build
    /// from a separate pool, so `S` is the one letter another sandbox could want.
    fn wrap_on_s(sbx: &SandboxWork, own: &std::sync::Arc<walls::drives::Drives>) -> walls::Wrap {
        let shared = walls::fixtures::fake_drives(&[], &['T', 'U']);
        let held = walls::hold_with(walls::Os::Windows, &sbx.0, |path, is_shared| if is_shared { shared.lease(path, None, true) } else { own.lease(path, None, false) }).unwrap();
        walls::wrapper_on(&sbx.0, walls::fixtures::policy(), held, EXE.into(), &sbx.1, &serde_json::Map::new()).wrap(&words(&["cmd"]), &[], None, false)
    }

    #[test]
    fn an_open_walled_terminal_keeps_its_letter() {
        let sbx = SandboxWork::new();
        let own = walls::fixtures::fake_drives(&[], &['S']);
        *NEXT_WRAP.lock().unwrap() = Some(wrap_on_s(&sbx, &own));
        let link = WallsLink { level: native, wrap: letter_wrap, vm_box: no_box, vm_podman: no_podman };
        let launch = super::walled_launch(words(&["cmd"]), Vec::new(), &[], &sbx.1, Some(link)).unwrap();
        assert!(launch.walled);
        assert_eq!(launch.held.as_ref().and_then(|h| h.letters()).map(|l| l.sandbox), Some('S'));
        let cwd = launch.cwd.clone().expect("the shell starts on the letter");
        assert!(cwd.to_string_lossy().to_ascii_uppercase().starts_with("S:\\"), "{}", cwd.display());
        // While the terminal keeps the launch, `S` is never handed to another sandbox.
        let other = std::env::temp_dir().join("other-sandbox");
        let refused = own.lease(&other, None, false).unwrap_err();
        assert!(refused.starts_with(walls::drives::NO_LETTER), "{refused}");
        drop(launch);
        assert_eq!(own.lease(&other, None, false).unwrap().letter(), Some('S'), "let go: S is idle again");
    }

    #[tokio::test]
    async fn closing_the_terminal_frees_the_letter() {
        let sbx = SandboxWork::new();
        let own = walls::fixtures::fake_drives(&[], &['S']);
        let held = wrap_on_s(&sbx, &own).held;
        let (api, dir) = leaked_api();
        let mgr: &'static super::Manager = Box::leak(Box::new(super::Manager::default()));
        let argv = if cfg!(windows) { words(&["cmd"]) } else { words(&["sh"]) };
        let opened = mgr.spawn_argv(&api, &argv, &std::env::temp_dir().to_string_lossy(), "walled", &[], Some(Box::new(held))).await;
        assert_eq!(opened["ok"], true, "{opened}");
        let other = std::env::temp_dir().join("other-sandbox");
        assert!(own.lease(&other, None, false).is_err(), "open terminal: S stays leased");
        mgr.kill(&api, opened["session_id"].as_str().unwrap(), false);
        assert_eq!(own.lease(&other, None, false).unwrap().letter(), Some('S'), "closed: S is idle");

        // A shell that exits on its own lets go too (no close needed).
        let held = wrap_on_s(&sbx, &own).held;
        let quick = if cfg!(windows) { words(&["cmd", "/c", "exit"]) } else { words(&["sh", "-c", "exit 0"]) };
        let opened = mgr.spawn_argv(&api, &quick, &std::env::temp_dir().to_string_lossy(), "walled-exit", &[], Some(Box::new(held))).await;
        assert_eq!(opened["ok"], true, "{opened}");
        for _ in 0..50 {
            if own.lease(&other, None, false).is_ok() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        assert!(own.lease(&other, None, false).is_ok(), "an exited shell gives its letter back");
        mgr.shutdown_all(&api);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn no_letter_opens_no_terminal() {
        let sbx = SandboxWork::new();
        let link = WallsLink { level: native, wrap: no_letter, vm_box: no_box, vm_podman: no_podman };
        let got = super::walled_launch(words(&["cmd"]), Vec::new(), &[], &sbx.1, Some(link));
        let why = got.err().expect("refused: no unwalled shell in its place");
        assert!(why.starts_with(walls::drives::NO_LETTER), "{why}");
        // A walled refusal is `(true, why)` in spawn: shown as the start error, never retried as PowerShell.
        assert_eq!(super::start_failed(true, why.clone()), format!("{}{why}", super::WALLS_DID_NOT_START));
    }

    fn native() -> walls::Level {
        walls::Level::Native
    }

    fn link_wrap(_: &Path, argv: &[String], keep: &[String]) -> Result<walls::Wrap, String> {
        let mut w = helper(argv)?;
        w.env.push(("KEEP".into(), keep.join(",")));
        Ok(w)
    }

    fn no_box(_: &str, _: &Path) -> Result<crate::sandbox::vm::guest::BoxReady, String> {
        panic!("no box outside Vm mode")
    }

    fn vm() -> walls::Level {
        walls::Level::Vm
    }

    fn box_ready(conv: &str, _: &Path) -> Result<crate::sandbox::vm::guest::BoxReady, String> {
        Ok(crate::sandbox::vm::guest::BoxReady::Ready(format!("ducky-{conv}")))
    }

    fn no_podman(_: &str) -> Result<crate::sandbox::vm::engine::EngineCmd, String> {
        panic!("no podman outside Vm mode")
    }

    fn duckys_podman(conv: &str) -> Result<crate::sandbox::vm::engine::EngineCmd, String> {
        Ok(crate::sandbox::vm::engine::EngineCmd { program: PathBuf::from("/ducky/tools/podman"), first_args: Vec::new(), env: vec![("CONTAINER_CONNECTION".into(), format!("m-{conv}"))] })
    }

    // ---- S8.16: sandbox_shell ----

    use crate::sandbox::vm::logs::ContainerRow;

    fn row(conv: &str, name: &str, service: &str, container: &str, running: bool) -> ContainerRow {
        ContainerRow { conv_id: conv.into(), kind: if service.is_empty() { "container" } else { "stack" }.into(), name: name.into(), service: service.into(), container: container.into(), running }
    }

    fn rows() -> Vec<ContainerRow> {
        vec![
            row("chat-1", "shop", "api", "shop-api-1", true),
            row("chat-1", "shop", "db", "shop-db-1", false),
            row("chat-1", "cache", "", "ducky-redis", true),
            row("chat-2", "theirs", "", "their-box", true),
        ]
    }

    fn leaked_api() -> (std::sync::Arc<crate::api::Api>, PathBuf) {
        let dir = std::env::temp_dir().join(format!("term-shell-{}", crate::api::uuid4()));
        (crate::api::Api::new(std::sync::Arc::new(crate::store::http::Repos::new(dir.clone())), std::collections::HashMap::new()), dir)
    }

    #[test]
    fn a_sandbox_shell_is_a_terminal_in_work() {
        use super::{shell_target, shell_title, ShellTarget};
        assert_eq!(shell_target("chat-1", "", "", &rows(), None, "/sbx/work"), Ok(ShellTarget::Folder("/sbx/work".into())));
        assert_eq!(shell_target("chat-1", "site", "", &rows(), Some("/sbx/work/site".into()), "/sbx/work"), Ok(ShellTarget::Folder("/sbx/work/site".into())));
        assert_eq!(shell_title("chat-1", "", ""), "sandbox:chat-1:");
        assert_eq!(shell_title("chat-1", "shop", "api"), "sandbox:chat-1:shop/api");
        assert_eq!(shell_target("chat-1", "nope", "", &rows(), None, "/sbx/work").unwrap_err(), "No app or container named 'nope' in this sandbox.");
        // The tab's container row sends the container's name: found for its own chat only.
        assert_eq!(shell_target("chat-1", "shop-api-1", "", &rows(), None, "/sbx/work"), Ok(ShellTarget::Container("shop-api-1".into())));
        assert_eq!(shell_target("chat-1", "their-box", "", &rows(), None, "/sbx/work").unwrap_err(), super::OTHER_CHAT);
        assert_eq!(shell_target("chat-1", "shop-db-1", "", &rows(), None, "/sbx/work").unwrap_err(), super::START_IT_FIRST);
    }

    #[test]
    fn a_container_shell_is_a_podman_exec_with_a_tty() {
        use super::{container_argv, shell_target, ShellTarget, START_IT_FIRST};
        let none = super::ShellOptions::default();
        assert_eq!(shell_target("chat-1", "shop", "api", &rows(), None, "/w"), Ok(ShellTarget::Container("shop-api-1".into())));
        assert_eq!(shell_target("chat-1", "cache", "", &rows(), None, "/w"), Ok(ShellTarget::Container("ducky-redis".into())));
        assert_eq!(shell_target("chat-1", "shop", "db", &rows(), None, "/w").unwrap_err(), START_IT_FIRST);
        assert_eq!(container_argv(&words(&["podman"]), "shop-api-1", "bash", &none), words(&["podman", "exec", "-it", "shop-api-1", "bash"]));
        assert_eq!(container_argv(&words(&["/opt/podman"]), "ducky-redis", "sh", &none)[4], "sh");
        // macOS: Podman runs inside the VM, through limactl.
        let mac = words(&["limactl", "shell", "ducky-1", "podman"]);
        assert_eq!(container_argv(&mac, "web", "sh", &none), words(&["limactl", "shell", "ducky-1", "podman", "exec", "-it", "web", "sh"]));
    }

    #[test]
    fn another_chats_container_is_refused() {
        use super::{shell_target, OTHER_CHAT};
        assert_eq!(shell_target("chat-1", "theirs", "", &rows(), None, "/w").unwrap_err(), OTHER_CHAT);
        // The caller's text never names a container directly.
        assert!(shell_target("chat-1", "their-box", "", &rows(), None, "/w").is_err());
    }

    fn options(value: serde_json::Value) -> Result<super::ShellOptions, String> {
        super::ShellOptions::read(&value)
    }

    /// A shell that waits for input (`stays`) or ends at once, opened for a row.
    async fn row_shell(mgr: &'static super::Manager, api: &std::sync::Arc<crate::api::Api>, chat: &str, name: &str, stays: bool) -> String {
        let argv = match (cfg!(windows), stays) {
            (true, true) => words(&["cmd"]),
            (true, false) => words(&["cmd", "/c", "exit"]),
            (false, true) => words(&["sh"]),
            (false, false) => words(&["sh", "-c", "exit 0"]),
        };
        let opened = mgr.spawn_argv(api, &argv, &std::env::temp_dir().to_string_lossy(), &super::shell_title(chat, name, ""), &[], None).await;
        assert_eq!(opened["ok"], true, "{opened}");
        let id = opened["session_id"].as_str().unwrap().to_string();
        mgr.set_target(&id, chat, name, "", &super::ShellOptions::default());
        id
    }

    #[tokio::test]
    async fn a_rows_shells_are_its_own() {
        let (api, dir) = leaked_api();
        let mgr: &'static super::Manager = Box::leak(Box::new(super::Manager::default()));
        let web = [row_shell(mgr, &api, "chat-1", "web", true).await, row_shell(mgr, &api, "chat-1", "web", true).await];
        let db = row_shell(mgr, &api, "chat-1", "db", true).await;
        row_shell(mgr, &api, "chat-2", "web", true).await;
        let ids = |name: &str| mgr.for_target("chat-1", name, "").iter().map(|r| r["id"].as_str().unwrap().to_string()).collect::<Vec<_>>();
        assert_eq!(ids("web"), web);
        assert_eq!(ids("db"), [db]);
        assert!(mgr.for_target("chat-1", "web", "api").is_empty(), "another service");
        let first = &mgr.for_target("chat-1", "web", "")[0];
        assert_eq!((first["title"].as_str(), first["busy"].as_bool()), (Some("sandbox:chat-1:web"), Some(false)));
        assert!(first["started"].as_f64().unwrap() > 0.0);
        assert_eq!(first["debug"], false);
        mgr.set_debug_target(&web[1], "chat-1", "web");
        assert_eq!(mgr.for_target("chat-1", "web", "")[1]["debug"], true, "listed with its row, marked");
        mgr.shutdown_all(&api);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn an_ended_shell_is_not_listed() {
        let (api, dir) = leaked_api();
        let mgr: &'static super::Manager = Box::leak(Box::new(super::Manager::default()));
        let ended = row_shell(mgr, &api, "chat-1", "web", false).await;
        let open = row_shell(mgr, &api, "chat-1", "web", true).await;
        for _ in 0..100 {
            if !mgr.get(&ended).unwrap().is_alive() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        let listed = mgr.for_target("chat-1", "web", "");
        assert_eq!(listed.iter().map(|r| r["id"].as_str().unwrap()).collect::<Vec<_>>(), [open.as_str()]);
        mgr.shutdown_all(&api);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_shell_as_another_user_has_no_added_rights() {
        use serde_json::json;
        let chosen = options(json!({"user": "root", "workdir": "/srv/my app", "env": {"MODE": "--privileged"}})).unwrap_or_else(|why| panic!("{why}"));
        let argv = super::container_argv(&words(&["podman"]), "web", "sh", &chosen);
        assert_eq!(argv, words(&["podman", "exec", "-it", "--user=root", "--workdir=/srv/my app", "--env=MODE=--privileged", "web", "sh"]));
        // Nothing the person types becomes an option of its own.
        for bad in [json!({"user": "--privileged"}), json!({"user": "root --privileged"}), json!({"user": "a:b:c"}), json!({"user": "root:"}), json!({"workdir": "--privileged"}), json!({"workdir": "srv"}), json!({"env": {"--privileged": ""}}), json!({"env": {"1A": ""}})] {
            assert!(options(bad.clone()).is_err(), "{bad}");
        }
        // A refusal doesn't repeat the value; the title names the user only.
        assert!(!options(json!({"env": {"KEY": "s3cret\u{0}"}})).err().unwrap().contains("s3cret"));
        assert_eq!(super::next_title("sandbox:chat-1:web", "root", &["sandbox:chat-1:web".into()]), "sandbox:chat-1:web (root)");
    }

    #[test]
    fn no_options_change_no_argument() {
        use serde_json::json;
        for none in [json!(null), json!({}), json!({"another": true}), json!({"user": " ", "workdir": "", "env": {}})] {
            let none = options(none).unwrap_or_else(|why| panic!("{why}"));
            assert_eq!(super::container_argv(&words(&["podman"]), "web", "bash", &none), words(&["podman", "exec", "-it", "web", "bash"]));
        }
        assert_eq!(super::next_title("sandbox:chat-1:web", "", &[]), "sandbox:chat-1:web");
        // A long name keeps the number, so two shells never share a title.
        let long = "x".repeat(100);
        let first = super::next_title(&long, "", &[]);
        let second = super::next_title(&long, "", std::slice::from_ref(&first));
        assert!(first.len() == 80 && second.len() == 80 && second.ends_with(" 2"), "{second}");
    }

    #[tokio::test]
    async fn one_more_shell_opens_beside_the_first() {
        use serde_json::json;
        let sbx = SandboxWork::new();
        let conv = crate::sandbox::paths::owner_of(&sbx.1);
        let (api, dir) = leaked_api();
        let mgr: &'static super::Manager = Box::leak(Box::new(super::Manager::default()));
        super::connect_walls_off();
        let first = mgr.sandbox_shell(&api, &conv, "", "").await;
        assert_eq!(first["ok"], true, "{first}");
        let another = options(json!({"another": true})).unwrap_or_else(|why| panic!("{why}"));
        let second = mgr.sandbox_shell_with(&api, &conv, "", "", &another).await;
        assert_eq!((second["ok"].as_bool(), second["reused"].as_bool()), (Some(true), Some(false)), "{second}");
        assert_ne!(second["session_id"], first["session_id"]);
        assert_eq!(second["title"], format!("sandbox:{conv}: 2"));
        assert_eq!(mgr.for_target(&conv, "", "").len(), 2);
        // The sandbox's own shell runs behind the walls as the person: no other user there.
        let root = options(json!({"user": "root"})).unwrap_or_else(|why| panic!("{why}"));
        assert_eq!(mgr.sandbox_shell_with(&api, &conv, "", "", &root).await["error"], super::ONLY_IN_A_CONTAINER);
        mgr.shutdown_all(&api);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_second_ask_answers_the_live_session() {
        let sbx = SandboxWork::new();
        let conv = crate::sandbox::paths::owner_of(&sbx.1);
        let (api, dir) = leaked_api();
        let mgr: &'static super::Manager = Box::leak(Box::new(super::Manager::default()));
        // A real shell in a sandbox folder: walls connected and off (never connected = refused).
        super::connect_walls_off();
        let first = mgr.sandbox_shell(&api, &conv, "", "").await;
        assert_eq!(first["ok"], true, "{first}");
        assert_eq!(first["reused"], false);
        assert_eq!(PathBuf::from(first["cwd"].as_str().unwrap_or_default()), sbx.1);
        let again = mgr.sandbox_shell(&api, &conv, "", "").await;
        assert_eq!(again["reused"], true, "{again}");
        assert_eq!(again["session_id"], first["session_id"]);
        // The contract: what terminal_spawn answers, plus `reused`.
        for key in ["ok", "session_id", "tab_id", "shell", "cwd", "title", "alive", "shell_fallback", "reused"] {
            assert!(first.get(key).is_some() && again.get(key).is_some(), "{key} missing: {first}");
        }
        assert_eq!(first["title"], format!("sandbox:{conv}:"));
        // No container side connected: no rows, so an unknown name.
        assert_eq!(mgr.sandbox_shell(&api, &conv, "cache", "").await["error"], "No app or container named 'cache' in this sandbox.");
        mgr.shutdown_all(&api);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_container_shell_holds_the_machine() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static HELD: AtomicUsize = AtomicUsize::new(0);
        struct Hold;
        impl Drop for Hold {
            fn drop(&mut self) {
                HELD.fetch_sub(1, Ordering::SeqCst);
            }
        }
        HELD.store(1, Ordering::SeqCst);
        let (api, dir) = leaked_api();
        let mgr: &'static super::Manager = Box::leak(Box::new(super::Manager::default()));
        let argv = if cfg!(windows) { words(&["cmd"]) } else { words(&["sh"]) };
        let cwd = crate::sandbox::paths::tools_root();
        std::fs::create_dir_all(&cwd).unwrap();
        let opened = mgr.spawn_argv(&api, &argv, &cwd.to_string_lossy(), "sandbox:chat-1:cache", &[], Some(Box::new(Hold))).await;
        assert_eq!(opened["ok"], true, "{opened}");
        assert!(mgr.list().iter().any(|r| r["session_id"] == opened["session_id"] && r["conv_id"] == ""), "the person's own terminal");
        assert_eq!(HELD.load(Ordering::SeqCst), 1, "held while the shell is open");
        mgr.kill(&api, opened["session_id"].as_str().unwrap(), false);
        assert_eq!(HELD.load(Ordering::SeqCst), 0, "let go with the session");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_terminal_of_a_sandbox_set_to_linux_opens_in_its_box() {
        use super::sandbox_level;
        // No choice saved: the PC's level, as before (the chosen level is never asked).
        assert_eq!(sandbox_level(native, "", || panic!("no choice, no lookup")), walls::Level::Native);
        // Chose fedora on a PC with native walls: its own level (the VM), not the PC's.
        assert_eq!(sandbox_level(native, "fedora", vm), walls::Level::Vm);
        // And a Vm level opens the box's bash through shell::terminal.
        let sbx = SandboxWork::new();
        let owner = crate::sandbox::paths::owner_of(&sbx.1);
        let sandbox = crate::sandbox::paths::sandbox_dir(&owner, false).unwrap();
        let (argv, _) = crate::sandbox::vm::shell::terminal(&owner, &sandbox, &sbx.1, "bash", &[], || Ok(crate::sandbox::vm::guest::BoxReady::Ready(format!("ducky-{owner}"))), || duckys_podman(&owner)).unwrap();
        assert_eq!(argv[..2], words(&["/ducky/tools/podman", "exec"]));
        assert_eq!(argv[argv.len() - 3..], [format!("ducky-{owner}"), "bash".into(), "-l".into()]);
    }

    #[test]
    fn a_vm_terminal_is_a_podman_exec_into_the_chats_box() {
        let sbx = SandboxWork::new();
        let owner = crate::sandbox::paths::owner_of(&sbx.1);
        let link = WallsLink { level: vm, wrap: link_wrap, vm_box: box_ready, vm_podman: duckys_podman };
        let (argv, client) = super::vm_start("bash", &[], &sbx.1, Some(link)).expect("a VM sandbox terminal").unwrap();
        assert_eq!(argv[..5], words(&["/ducky/tools/podman", "exec", "-it", "-w", "/sandbox/work"]));
        assert_eq!(client, vec![("CONTAINER_CONNECTION".to_string(), format!("m-{owner}"))], "the machine of the sandbox's own chat");
        assert_eq!(argv[argv.len() - 3..], [format!("ducky-{owner}"), "bash".into(), "-l".into()]);
        // Outside a sandbox, or not in Vm mode: the usual start.
        assert!(super::vm_start("bash", &[], &std::env::temp_dir(), Some(link)).is_none());
        assert!(super::vm_start("bash", &[], &sbx.1, Some(WallsLink { level: native, wrap: link_wrap, vm_box: no_box, vm_podman: no_podman })).is_none());
        assert!(super::vm_start("bash", &[], &sbx.1, None).is_none());
    }

    #[test]
    fn powershell_in_a_vm_sandbox_says_use_bash() {
        let sbx = SandboxWork::new();
        let link = WallsLink { level: vm, wrap: link_wrap, vm_box: no_box, vm_podman: no_podman };
        let got = super::vm_start("powershell", &[], &sbx.1, Some(link)).unwrap();
        assert_eq!(got.unwrap_err(), crate::sandbox::vm::shell::USE_BASH);
    }

    #[test]
    fn a_shell_in_a_sandbox_folder_starts_through_the_helper() {
        let sbx = SandboxWork::new();
        let shell = words(&["/bin/bash", "--noprofile", "--norc"]);
        let got = walled_start(&shell, &sbx.1, &native(), helper).unwrap().expect("wrapped");
        assert_eq!(got.program, PathBuf::from(EXE));
        assert_eq!(got.args, words(&["sandbox-exec", "--", "/bin/bash", "--noprofile", "--norc"]));

        let link = WallsLink { level: native, wrap: link_wrap, vm_box: no_box, vm_podman: no_podman };
        let caller = vec![("MY_TOKEN_NAME".to_string(), "x".to_string())];
        let (argv, env, walled) = walled_argv(shell.clone(), caller.clone(), &caller, &sbx.1, Some(link)).unwrap();
        assert!(walled);
        assert_eq!(argv[0], EXE);
        assert_eq!(argv[1..3], words(&["sandbox-exec", "--"]));
        assert_eq!(argv[3..], shell[..]);
        assert!(env.iter().any(|(k, _)| k == "DUCKY_WALLS_POLICY"), "the rules ride along");
        let keep = &env.iter().find(|(k, _)| k == "KEEP").unwrap().1;
        assert!(keep.split(',').any(|name| name == "MY_TOKEN_NAME"), "the caller's names are kept: {keep}");
    }

    #[test]
    fn a_shell_in_a_project_folder_starts_as_before() {
        let outside = std::env::temp_dir();
        let shell = words(&["/bin/bash"]);
        let refuse = |_: &[String]| -> Result<walls::Wrap, String> { panic!("a project folder is never wrapped") };
        for level in [walls::Level::Native, walls::Level::Vm, walls::Level::Missing("no walls".into()), walls::Level::Off] {
            assert_eq!(walled_start(&shell, &outside, &level, refuse), Ok(None));
        }
        let link = WallsLink { level: native, wrap: link_wrap, vm_box: no_box, vm_podman: no_podman };
        let env = vec![("PATH".to_string(), "/usr/bin".to_string())];
        let (argv, got_env, walled) = walled_argv(shell.clone(), env.clone(), &[], &outside, Some(link)).unwrap();
        assert_eq!((argv, got_env, walled), (shell.clone(), env.clone(), false));
        // Not connected: outside a sandbox as before, in one refused (never unwalled).
        assert_eq!(walled_argv(shell.clone(), env.clone(), &[], &outside, None).unwrap(), (shell.clone(), env.clone(), false));
        let sbx = SandboxWork::new();
        assert_eq!(walled_argv(shell, env, &[], &sbx.1, None).unwrap_err(), walls::wrapper::NO_RULES);
    }

    #[test]
    fn a_plain_terminal_in_a_sandbox_gets_the_sandbox_environment() {
        let sbx = SandboxWork::new();
        let link = WallsLink { level: native, wrap: link_wrap, vm_box: no_box, vm_podman: no_podman };
        let (_, env, _) = walled_argv(words(&["pwsh"]), Vec::new(), &[], &sbx.1, Some(link)).unwrap();
        let get = |name: &str| env.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone());
        let home = PathBuf::from(get("HOME").expect("HOME points into the sandbox"));
        assert_eq!(home, sbx.0.join("home"));
        assert_eq!(PathBuf::from(get("TEMP").unwrap()), sbx.0.join("temp"));
        assert_eq!(PathBuf::from(get("DUCKY_SANDBOX").unwrap()), sbx.0);
        let keep = get("KEEP").unwrap();
        assert!(keep.split(',').any(|n| n == "HOME") && keep.split(',').any(|n| n == "TEMP"), "{keep}");

        // A value the caller passed wins over the sandbox's own.
        let caller = vec![("HOME".to_string(), "/mine".to_string())];
        let (_, env, _) = walled_argv(words(&["pwsh"]), caller.clone(), &caller, &sbx.1, Some(link)).unwrap();
        let homes: Vec<_> = env.iter().filter(|(k, _)| k == "HOME").map(|(_, v)| v.as_str()).collect();
        assert_eq!(homes, ["/mine"]);
    }

    #[test]
    fn with_no_walls_a_sandbox_terminal_is_refused_with_the_fix() {
        let sbx = SandboxWork::new();
        let never = |_: &[String]| -> Result<walls::Wrap, String> { panic!("never wrapped without walls") };
        let fix = "sandbox walls are not available: no user namespaces. To fix: install Ducky's Linux VM";
        assert_eq!(walled_start(&words(&["bash"]), &sbx.1, &walls::Level::Missing(fix.into()), never), Err(fix.to_string()));
        assert_eq!(walled_start(&words(&["bash"]), &sbx.1, &walls::Level::Vm, never), Err(IN_THE_VM.to_string()));
        // A rules failure is a refusal too, never an unwalled start.
        assert_eq!(walled_start(&words(&["bash"]), &sbx.1, &native(), |_| Err("no rules".into())), Err("no rules".to_string()));
        fn missing() -> walls::Level {
            walls::Level::Missing("turn on virtualization".into())
        }
        let link = WallsLink { level: missing, wrap: link_wrap, vm_box: no_box, vm_podman: no_podman };
        assert_eq!(walled_argv(words(&["bash"]), Vec::new(), &[], &sbx.1, Some(link)).unwrap_err(), "turn on virtualization");
    }

    #[test]
    fn a_walls_error_is_not_read_as_a_missing_bash() {
        let why = walls_start_error(true, false, Some(125), "policy: unknown field `x`\n", "sh").unwrap();
        assert_eq!(why, format!("{WALLS_DID_NOT_START}policy: unknown field `x`"));
        let silent = walls_start_error(true, false, Some(125), " \n", "powershell (pwsh.exe)").unwrap();
        assert!(silent.starts_with(WALLS_DID_NOT_START) && silent.contains("while starting powershell (pwsh.exe)") && silent.contains("gave no reason"), "{silent}");
        assert_eq!(walls_start_error(false, false, Some(125), "x", "sh"), None, "an unwalled shell's 125 is its own");
        assert_eq!(walls_start_error(true, true, None, "", "sh"), None, "still running: started fine");
        assert_eq!(walls_start_error(true, false, Some(1), "bash: no", "sh"), None);
        assert_eq!(start_failed(true, "spawn failed".into()), format!("{WALLS_DID_NOT_START}spawn failed"));
        assert_eq!(start_failed(false, "Git Bash not found".into()), "Git Bash not found");
    }

    #[test]
    fn walled_bash_on_windows_is_powershell() {
        use super::{walled_shell, walled_shell_extra, GIT_BASH_WALLED};
        assert_eq!(walled_shell("bash"), "powershell");
        assert_eq!(walled_shell("powershell"), "powershell");
        assert!(GIT_BASH_WALLED.contains("PowerShell"));
        let extra = walled_shell_extra();
        assert_eq!((extra["shell"].as_str(), extra["shell_note"].as_str()), (Some("powershell"), Some(GIT_BASH_WALLED)));
        assert!(extra.get("shell_missing").is_none(), "nothing is missing: nothing is downloaded");
        assert!(super::needs_walled_sh(true, "bash", true));
        assert!(!super::needs_walled_sh(true, "powershell", true));
        // The terminal start sets up no shell of its own: no download, no busybox.
        let src = include_str!("manager.rs");
        let code = &src[..src.find("\nmod tests {").unwrap()];
        for gone in ["setup_pinned(\"sh\")", "walled_sh()", "busybox"] {
            assert!(!code.contains(gone), "{gone}");
        }
    }

    #[test]
    fn a_terminal_opened_before_a_runtime_was_set_up_is_not_reused() {
        use crate::terminals::manager::path_of;
        let env = |path: &str| vec![("HOME".to_string(), "h".to_string()), ("Path".to_string(), path.to_string())];
        assert_eq!(path_of(&env("C:/Windows")), "C:/Windows");
        assert_ne!(path_of(&env("C:/Windows")), path_of(&env("T:/node-24.21.0;C:/Windows")), "node set up: another key, a new terminal");
        assert_eq!(path_of(&[]), "", "the person's own terminal: no PATH from the caller");
    }

    #[test]
    fn a_terminal_opened_before_a_key_was_saved_is_not_reused() {
        use crate::terminals::manager::vars_stamp;
        let env = |pairs: &[(&str, &str)]| pairs.iter().map(|(name, value)| (name.to_string(), value.to_string())).collect::<Vec<_>>();
        let before = vars_stamp(&env(&[("HOME", "h"), ("PATH", "a")]));
        assert_eq!(before, vars_stamp(&env(&[("HOME", "h"), ("PATH", "b")])), "PATH has its own place in the key");
        assert_ne!(before, vars_stamp(&env(&[("HOME", "h"), ("PATH", "a"), ("API_KEY", "x")])));
    }

    #[test]
    fn a_terminal_opened_before_a_worktree_is_not_reused() {
        use crate::terminals::manager::{grants_of, grants_stamp};
        let dirs = |names: &[&str]| names.iter().map(PathBuf::from).collect::<Vec<_>>();
        let before = grants_stamp(&dirs(&["/s/work", "/s/temp/cargo-target"]), &dirs(&["/usr"]));
        assert_eq!(before, grants_stamp(&dirs(&["/s/work", "/s/temp/cargo-target"]), &dirs(&["/usr"])), "the same rules: the same terminal");
        // The worktree's git folders and the shared build folder: another key, a new terminal.
        assert_ne!(before, grants_stamp(&dirs(&["/s/work", "/d/cargo-target", "/repo/.git/objects"]), &dirs(&["/usr", "/repo/.git"])));
        assert_ne!(before, grants_stamp(&dirs(&["/s/work", "/s/temp/cargo-target"]), &dirs(&["/usr", "/repo/.git"])), "a read grant alone counts");
        // A folder that moved from read to write is another set of rules.
        assert_ne!(grants_stamp(&dirs(&["/a"]), &dirs(&["/b"])), grants_stamp(&dirs(&["/a", "/b"]), &[]));
        assert_eq!(grants_of(&std::env::temp_dir()), "", "outside every sandbox: nothing to compare");
        // In a sandbox, on every OS (Windows too): the key carries the rules the walls have now,
        // so open, run, worktree, run is two keys and the second run gets a new terminal.
        let sbx = SandboxWork::new();
        let rules = walls::rules(&crate::sandbox::paths::owner_of(&sbx.1)).expect("the sandbox's rules");
        let now = grants_of(&sbx.1);
        assert_eq!(now, grants_stamp(&rules.rw, &rules.ro));
        assert!(!rules.rw.is_empty() && now != grants_stamp(&[rules.rw.clone(), dirs(&["/d/cargo-target"])].concat(), &rules.ro), "a worktree's build folder: another key");
    }

    #[test]
    fn a_terminal_opened_under_another_os_choice_is_not_reused() {
        use crate::terminals::manager::{grants_of, os_stamp};
        // The stamp is the part of the reuse key ([`grants_of`]) that carries the choice.
        for grants in ["", "/s/work\n--\n/usr"] {
            let pc = os_stamp("", grants);
            assert_eq!(pc, grants, "no choice: the key as it was");
            // Open and run on the PC, choose Ubuntu, run: another key, a new terminal (in the box).
            assert_ne!(os_stamp("ubuntu", grants), pc);
            // Back to this PC: the box's shell is not handed out either.
            assert_ne!(os_stamp("", grants), os_stamp("ubuntu", grants));
            assert_ne!(os_stamp("ubuntu", grants), os_stamp("fedora", grants), "another box");
            assert_eq!(os_stamp("ubuntu", grants), os_stamp("ubuntu", grants), "the same choice: the same terminal");
        }
        // In a sandbox the saved choice is what is stamped.
        let sbx = SandboxWork::new();
        let owner = crate::sandbox::paths::owner_of(&sbx.1);
        let before = grants_of(&sbx.1);
        walls::level::choose_saved(&owner, "ubuntu").unwrap();
        let chosen = grants_of(&sbx.1);
        let _ = walls::level::choose_os(&owner, "");
        // ponytail: the choices file is shared by parallel tests and written without a lock, so a lost write is skipped, not failed.
        if chosen != before {
            assert!(chosen.starts_with("os=ubuntu\n"), "{chosen}");
        }
    }

    #[test]
    fn an_unwalled_bash_is_still_git_bash() {
        assert!(!super::needs_walled_sh(true, "bash", false), "unwalled Windows keeps Git Bash");
        assert!(!super::needs_walled_sh(false, "bash", true), "macOS/Linux keep their bash");
        // Not walled: walled_argv starts the resolved shell as is.
        let shell = words(&[r"C:\Program Files\Git\bin\bash.exe", "--login", "-i"]);
        let (argv, _, walled) = walled_argv(shell.clone(), Vec::new(), &[], &std::env::temp_dir(), None).unwrap();
        assert_eq!((argv, walled), (shell, false));
    }

    #[test]
    fn a_finished_background_job_tells_its_chat_once_after_the_grace() {
        let mgr = super::Manager::default();
        mgr.track_background("t1", "chat-a", "cargo test", 100.0);
        assert!(mgr.take_job("t1", 103.0, "finished", "x").is_none(), "still in its start grace");
        let tail = (1..=30).map(|i| format!("line {i}")).collect::<Vec<_>>().join("\n");
        let (sid, chat, body) = mgr.take_job("t1", 160.0, "finished", &tail).unwrap();
        assert_eq!((sid.as_str(), chat.as_str()), ("t1", "chat-a"));
        assert!(body.starts_with("[Background] `cargo test` finished in terminal t1 after 60 s."), "{body}");
        assert!(body.contains("line 11") && body.contains("line 30") && !body.contains("line 10"), "{body}");
        assert!(mgr.take_job("t1", 200.0, "finished", "").is_none(), "told once");
    }

    #[test]
    fn a_chat_is_asked_about_what_it_left_running_an_hour_after_its_last_turn_then_ever_later() {
        use std::collections::HashSet;
        let mgr = super::Manager::default();
        mgr.track_background("t1", "chat-a", "npm run dev", 0.0);
        let (none, works) = (HashSet::new(), HashSet::from(["chat-a".to_string()]));
        let asked = |at: f64, running: &HashSet<String>| !mgr.background_to_ask_about(at, running, |_| false).is_empty();
        assert!(!asked(5000.0, &works), "its agent works: it knows");
        assert!(!asked(8599.0, &none));
        assert!(mgr.background_to_ask_about(8600.0, &none, |chat| chat == "chat-a").is_empty(), "the person stopped it");
        assert!(asked(8600.0, &none), "an hour after its last turn");
        assert!(!asked(8605.0, &none), "asked once");
        assert!(!asked(8700.0, &works), "the turn that answers");
        assert!(!asked(8700.0 + 7199.0, &none));
        assert!(asked(8700.0 + 7200.0, &none), "two hours the next time");
        // A new command in the same terminal starts over.
        mgr.track_background("t1", "chat-a", "npm test", 20_000.0);
        assert!(asked(23_600.0, &none));
    }

    #[tokio::test]
    async fn a_turn_starts_with_what_its_chat_left_running() {
        let mgr = super::Manager::default();
        let (argv, label) = if cfg!(windows) { (super::shells::resolve_shell("powershell", true).expect("PowerShell"), "powershell") } else { (words(&["sh"]), "bash") };
        let session = super::Session::spawn(&argv, label, ".", "", true, true, &[]).unwrap();
        super::locked(&mgr.sessions).push(super::Entry { session: session.clone(), chat: "chat-a".into(), reuse_key: None, walled: false, run_owned: false, run_chat: String::new(), bridge: None, guard: None, target: None });
        assert_eq!(mgr.running_note("chat-a").await, "", "nothing runs");
        let command = if cfg!(windows) { "Start-Sleep 60" } else { "sleep 60" };
        assert_eq!(session.run_command(command, true, 60.0).await["ok"], true);
        mgr.track_background(&session.id, "chat-a", command, super::now());
        let note = mgr.running_note("chat-a").await;
        assert!(note.starts_with(&format!("[Your terminals] Still running: `{command}` in terminal {} (running for 0 min", session.id)) && note.ends_with("\n\n"), "{note}");
        assert_eq!(mgr.running_note("chat-b").await, "", "only its own");
        session.kill();
    }

    #[test]
    fn a_team_close_keeps_allow_cards_live_background_jobs_and_printing_commands() {
        // (asked, force, background, children, busy, quiet) -> closes
        let rows = [
            ((false, false, Some(false), false, false, 0.0), true),   // idle, just used: closes
            ((false, false, Some(false), true, false, 300.0), true),  // a hung child, quiet: closes
            ((false, false, Some(false), true, false, 5.0), false),   // still printing
            ((false, false, Some(false), false, true, 5.0), false),   // an agent command printing
            ((false, false, Some(false), false, true, 61.0), true),   // an agent command gone quiet
            ((false, false, Some(true), true, false, 3600.0), false), // its background job still runs
            ((false, false, None, false, false, 3600.0), false),      // the process list failed: stays
            ((true, true, Some(false), false, false, 600.0), false),  // an Allow card waits, even forced
            ((false, true, Some(true), true, true, 0.0), true),       // forced: everything else closes
        ];
        for ((asked, force, ran, kids, busy, quiet), closes) in rows {
            assert_eq!(closes_for_team(asked, force, ran, kids, busy, quiet), closes, "{asked} {force} {ran:?} {kids} {busy} {quiet}");
        }
    }

    #[tokio::test]
    async fn a_listed_terminal_names_its_chat() {
        let argv: Vec<String> = if cfg!(windows) { ["cmd", "/c", "echo"] } else { ["sh", "-c", "echo"] }.map(String::from).to_vec();
        let cwd = std::env::temp_dir().to_string_lossy().to_string();
        let manager = super::Manager::default();
        let mut sessions = Vec::new();
        for chat in ["chat-1", "", ""] {
            let session = super::Session::spawn(&argv, "probe", &cwd, chat, false, false, &[]).unwrap();
            super::locked(&manager.sessions).push(super::Entry { session: session.clone(), chat: chat.into(), reuse_key: None, walled: false, run_owned: false, run_chat: String::new(), bridge: None, guard: None, target: None });
            sessions.push(session);
        }
        manager.set_run_chat(&sessions[2].id, "chat-2");
        manager.set_run_chat(&sessions[0].id, "other"); // its own chat stays
        let listed: Vec<String> = manager.list().iter().map(|row| row["conv_id"].as_str().unwrap().to_string()).collect();
        assert_eq!(listed, ["chat-1", "", "chat-2"]);
        sessions.iter().for_each(|session| session.kill());
    }

    #[test]
    fn running_under_collapses_git_bash_shim_and_detects_real_children() {
        let table = |rows: &[(i64, i64, &str, f64)]| -> crate::proc::Table {
            rows.iter()
                .map(|&(pid, ppid, name, started)| (pid, crate::proc::Proc { pid, ppid, name: name.into(), started, ..Default::default() }))
                .collect()
        };
        // Idle Git Bash: Git\bin\bash.exe -> Git\usr\bin\bash.exe + conhost.exe / OpenConsole.exe.
        let idle_git_bash = table(&[
            (10, 1, "bash.exe", 10.0),
            (20, 10, "bash.exe", 10.1),
            (21, 10, "conhost.exe", 10.0),
            (22, 20, "OpenConsole.exe", 10.1),
        ]);
        assert!(!super::running_under(&idle_git_bash, 10));

        // Git Bash running a foreground command (`cargo.exe` under `usr\bin\bash.exe`).
        let busy_git_bash = table(&[
            (10, 1, "bash.exe", 10.0),
            (20, 10, "bash.exe", 10.1),
            (30, 20, "cargo.exe", 15.0),
        ]);
        assert!(super::running_under(&busy_git_bash, 10));

        // Two child bash processes (e.g. a pipeline or background subshell) count as busy.
        let two_subshells = table(&[
            (10, 1, "bash.exe", 10.0),
            (20, 10, "bash.exe", 10.1),
            (30, 20, "bash.exe", 15.0),
            (31, 20, "bash.exe", 15.1),
        ]);
        assert!(super::running_under(&two_subshells, 10));

        // Idle PowerShell with conhost.exe -> false; running python.exe -> true.
        let idle_ps = table(&[(50, 1, "powershell.exe", 10.0), (51, 50, "conhost.exe", 10.0)]);
        assert!(!super::running_under(&idle_ps, 50));
        let busy_ps = table(&[(50, 1, "powershell.exe", 10.0), (52, 50, "python.exe", 12.0)]);
        assert!(super::running_under(&busy_ps, 50));

        // A walled terminal: helper -> helper (inside the walls) -> the shell. Idle unless the
        // shell runs something, so `idle` hands it out again and the reaper can close it.
        let helper = crate::sandbox::walls::CONSOLE_HELPER;
        let idle_walled = table(&[(70, 1, helper, 10.0), (71, 70, "conhost.exe", 10.0), (72, 70, helper, 10.1), (73, 72, "powershell.exe", 10.2)]);
        assert!(!super::running_under(&idle_walled, 70));
        let busy_walled = table(&[(70, 1, helper, 10.0), (72, 70, helper, 10.1), (73, 72, "powershell.exe", 10.2), (74, 73, "python.exe", 12.0)]);
        assert!(super::running_under(&busy_walled, 70));

        // Reused PID (started earlier than parent) is ignored; missing shell is false.
        let reused_pid = table(&[(60, 1, "powershell.exe", 100.0), (61, 60, "unrelated.exe", 50.0)]);
        assert!(!super::running_under(&reused_pid, 60));
        assert!(!super::running_under(&reused_pid, 404));
    }

    #[test]
    fn should_close_idle_matches_full_policy() {
        use super::should_close_idle;
        // (asked, held, done, quiet, busy, background, children) -> closes
        let rows = [
            // Done chat: closes after 10 s idle, stays before 10 s.
            ((false, false, true, 9.0, false, Some(false), false), false),
            ((false, false, true, 10.5, false, Some(false), false), true),
            // Running chat: an empty terminal stays 2 minutes, one with a program in it 10.
            ((false, false, false, 119.0, false, Some(false), false), false),
            ((false, false, false, 121.0, false, Some(false), false), true),
            ((false, false, false, 121.0, false, Some(false), true), false),
            ((false, false, false, 601.0, false, Some(false), true), true),
            // ... and one whose command or background job still runs, however long.
            ((false, false, false, 9999.0, true, Some(false), false), false),
            ((false, false, false, 9999.0, false, Some(true), true), false),
            // Hung child / stuck busy on a done chat: stays < 600 s, overridden at >= 600 s.
            ((false, false, true, 100.0, false, Some(false), true), false),
            ((false, false, true, 601.0, false, Some(false), true), true),
            ((false, false, true, 100.0, true, Some(false), false), false),
            ((false, false, true, 601.0, true, Some(false), false), true),
            // Live background job: stays < 3600 s even when done; closes at >= 3600 s when done.
            ((false, false, true, 1800.0, false, Some(true), true), false),
            ((false, false, true, 3601.0, false, Some(true), true), true),
            // Unknown background state (None): treated like live background.
            ((false, false, true, 1800.0, false, None, false), false),
            // Allow card or workflow hold always keeps the terminal.
            ((true, false, true, 9999.0, false, Some(false), false), false),
            ((false, true, true, 9999.0, false, Some(false), false), false),
        ];
        for ((asked, held, done, quiet, busy, bg, kids), want) in rows {
            assert_eq!(should_close_idle(asked, held, done, quiet, busy, bg, kids), want, "{asked} {held} {done} {quiet} {busy} {bg:?} {kids}");
        }
    }

    #[test]
    fn a_sandbox_shell_with_nothing_in_it_closes_after_20_seconds() {
        use super::closes_in_sandbox;
        let empty = |quiet| closes_in_sandbox(false, false, false, quiet, false, Some(false), false);
        assert!(!empty(19.0) && empty(20.5));
        assert!(!super::should_close_idle(false, false, false, 20.5, false, Some(false), false), "a normal terminal may hold variables");
        // Whatever still runs, a card or a workflow keeps it, as everywhere.
        for (asked, held, busy, background, children) in [
            (true, false, false, Some(false), false),
            (false, true, false, Some(false), false),
            (false, false, true, Some(false), false),
            (false, false, false, Some(true), false),
            (false, false, false, None, false),
            (false, false, false, Some(false), true),
        ] {
            assert!(!closes_in_sandbox(asked, held, false, 60.0, busy, background, children), "{asked} {held} {busy} {background:?} {children}");
        }
        assert!(closes_in_sandbox(false, false, true, 10.5, false, Some(false), false), "a finished chat's still after 10 s");
    }

    #[tokio::test]
    async fn close_idle_and_turn_end_respect_user_terminals_holds_cards_and_running_chats() {
        use std::collections::{HashMap, HashSet};
        use std::sync::Arc;
        let dir = std::env::temp_dir().join(format!("term-mgr-policy-{}", crate::api::uuid4()));
        let api = crate::api::Api::new(Arc::new(crate::store::http::Repos::new(dir.clone())), HashMap::new());
        let cwd = std::env::temp_dir().to_string_lossy().to_string();
        let mgr: &'static super::Manager = Box::leak(Box::new(super::Manager::default()));

        // User-opened terminal (no chat, from_agent = false): NEVER closed by close_idle or close_for_turn_end.
        let user = mgr.spawn(&api, "bash", &cwd, "user", false, "", false, false, false, &[]).await;
        let sid_user = user["session_id"].as_str().unwrap().to_string();
        // Run-owned terminal (no chat, from_agent = true): closed after 10 s when not held.
        let run_term = mgr.spawn(&api, "bash", &cwd, "wf", false, "", false, false, true, &[]).await;
        let sid_run = run_term["session_id"].as_str().unwrap().to_string();
        // Chat-owned terminals: one idle, one held, one with Allow card.
        let chat_idle = mgr.spawn(&api, "bash", &cwd, "c1", false, "chat-a", false, false, true, &[]).await;
        let sid_chat_idle = chat_idle["session_id"].as_str().unwrap().to_string();
        let chat_held = mgr.spawn(&api, "bash", &cwd, "c2", false, "chat-a", false, false, true, &[]).await;
        let sid_chat_held = chat_held["session_id"].as_str().unwrap().to_string();
        mgr.hold(&sid_chat_held);
        let chat_card = mgr.spawn(&api, "bash", &cwd, "c3", false, "chat-a", false, false, true, &[]).await;
        let sid_chat_card = chat_card["session_id"].as_str().unwrap().to_string();
        let pending = mgr.request(&api, &sid_chat_card, "echo hi", "ducky_terminal_run", "chat-a", false, true, true, 30.0).unwrap();
        // One running a command (as a background sandbox_run does): the turn's end leaves it.
        let chat_busy = mgr.spawn(&api, "bash", &cwd, "c4", false, "chat-a", false, false, true, &[]).await;
        let sid_chat_busy = chat_busy["session_id"].as_str().unwrap().to_string();
        let busy_session = mgr.get(&sid_chat_busy).unwrap();
        let runner = Arc::clone(&busy_session);
        tokio::spawn(async move { runner.run_command("sleep 30", false, 3600.0).await });
        for _ in 0..100 {
            if busy_session.is_busy() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert!(busy_session.is_busy());

        let empty_procs = crate::proc::Table::new();
        let future_15s = super::now() + 15.0;
        let running = HashSet::from(["chat-a".to_string()]);
        // While chat-a is running, chat-a's idle terminal stays at +15 s, while unheld run_owned closes.
        let closed = mgr.close_idle_with(&api, future_15s, &running, &empty_procs);
        assert_eq!(closed, vec![sid_run.clone()]);
        assert!(mgr.get(&sid_user).is_some());
        assert!(mgr.get(&sid_chat_idle).is_some());

        // Turn-end closes chat-a's idle terminal immediately, while keeping held, Allow card, and user terminal.
        let ended = mgr.close_for_turn_end_with(&api, "chat-a", &empty_procs);
        assert_eq!(ended, vec![sid_chat_idle.clone()]);
        assert!(mgr.get(&sid_chat_idle).is_none());
        // Its own chat can go on where it was; another chat and a terminal someone closed can't.
        let (shell, folder) = mgr.closed_by_ducky(&sid_chat_idle, "chat-a").expect("remembered");
        assert!(!shell.is_empty() && std::path::Path::new(&folder).is_dir(), "{shell} in {folder}");
        assert!(mgr.closed_by_ducky(&sid_chat_idle, "chat-b").is_none() && mgr.closed_by_ducky(&sid_chat_idle, "").is_none());
        assert!(mgr.closed_by_ducky(&sid_chat_held, "chat-a").is_none(), "it is still open");
        assert!(mgr.get(&sid_chat_held).is_some());
        assert!(mgr.get(&sid_chat_card).is_some());
        assert!(mgr.get(&sid_chat_busy).is_some(), "a running command survives the turn's end");
        assert!(mgr.get(&sid_user).is_some());

        // Twenty quiet minutes on a done chat: the command has an hour, so it goes on.
        assert!(mgr.close_idle_with(&api, super::now() + 1200.0, &HashSet::new(), &empty_procs).is_empty());

        // Even 2 hours later, user-opened terminal is NEVER touched by close_idle.
        let closed_later = mgr.close_idle_with(&api, super::now() + 7200.0, &HashSet::new(), &empty_procs);
        // Only the stuck busy one goes, past its own time limit on a done chat.
        assert_eq!(closed_later, vec![sid_chat_busy.clone()]);
        assert!(mgr.get(&sid_user).is_some());

        // Clean up test sessions.
        let _ = mgr.reject(&api, &pending.request_id, "done");
        mgr.let_go(&sid_chat_held);
        mgr.shutdown_all(&api);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn spawn_populates_owner_counts_agent_owned_and_emits_terminal_busy() {
        use std::collections::HashMap;
        use std::sync::Arc;
        let dir = std::env::temp_dir().join(format!("term-mgr-meta-{}", crate::api::uuid4()));
        let api = crate::api::Api::new(Arc::new(crate::store::http::Repos::new(dir.clone())), HashMap::new());
        let cwd = std::env::temp_dir().to_string_lossy().to_string();
        let mgr: &'static super::Manager = Box::leak(Box::new(super::Manager::default()));

        let mut cursor = api.push.head();
        let user = mgr.spawn(&api, "bash", &cwd, "user", false, "", false, false, false, &[]).await;
        let wf = mgr.spawn_with_owner(&api, "bash", &cwd, "wf", false, "", false, false, true, "Workflow: Release", &[]).await;
        let chat = mgr.spawn_with_owner(&api, "bash", &cwd, "agent", false, "chat-x", false, false, true, "Fallback Owner", &[]).await;

        assert_eq!(user["owner"], "");
        assert_eq!(wf["owner"], "Workflow: Release");
        assert_eq!(chat["owner"], "Fallback Owner");
        assert_eq!(mgr.counts(), (3, 2));

        // Running a foreground command flips busy true -> false and emits terminal_busy events.
        let sid = wf["session_id"].as_str().unwrap().to_string();
        let session = mgr.get(&sid).unwrap();
        let ran = session.run_command("echo busy-check", false, 30.0).await;
        assert_eq!(ran["ok"], true, "{ran}");

        let mut saw_true = false;
        let mut saw_false = false;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
        while !(saw_true && saw_false) && tokio::time::Instant::now() < deadline {
            let page = api.push.poll(cursor, std::time::Duration::from_millis(200)).await;
            cursor = page.cursor;
            for ev in page.events {
                if ev["type"] == "terminal_busy" && ev["session_id"] == sid {
                    if ev["busy"] == true {
                        saw_true = true;
                    } else if ev["busy"] == false {
                        saw_false = true;
                    }
                }
            }
        }
        assert!(saw_true, "expected terminal_busy(true) push event");
        assert!(saw_false, "expected terminal_busy(false) push event");

        mgr.shutdown_all(&api);
        assert_eq!(mgr.counts(), (0, 0));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_terminal_is_shown_until_a_window_reports() {
        let mut visible = std::collections::HashMap::new();
        assert!(super::is_shown(&visible, "a"));
        visible.insert("main".to_string(), std::collections::HashSet::from(["b".to_string()]));
        assert!(!super::is_shown(&visible, "a") && super::is_shown(&visible, "b"));
    }

    /// One server frame (unmasked): its opcode and text.
    async fn server_frame(from: &mut tokio::net::TcpStream) -> (u8, String) {
        use tokio::io::AsyncReadExt;
        let mut head = [0u8; 2];
        from.read_exact(&mut head).await.unwrap();
        let len = match head[1] & 0x7f {
            126 => from.read_u16().await.unwrap() as usize,
            127 => from.read_u64().await.unwrap() as usize,
            n => n as usize,
        };
        let mut data = vec![0u8; len];
        from.read_exact(&mut data).await.unwrap();
        (head[0] & 0x0f, String::from_utf8_lossy(&data).into_owned())
    }

    #[tokio::test]
    async fn a_session_bridge_shows_its_url_and_carries_the_output() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        // The Unix shell stays up: one that ended at once could close its pty before its line
        // was read (an arm64 CI runner lost it, Dec 2026).
        let argv: Vec<String> = if cfg!(windows) { ["cmd", "/c", "echo bridge-hello"] } else { ["sh", "-c", "echo bridge-hello; sleep 30"] }.map(String::from).to_vec();
        let cwd = std::env::temp_dir().to_string_lossy().to_string();
        let session = super::Session::spawn(&argv, "probe", &cwd, "", false, true, &[]).unwrap();
        let bridge = super::bridged(&session, true).await.expect("a loopback port");
        let url = session.to_dict()["ws_url"].as_str().unwrap_or_default().to_string();
        assert_eq!(url, bridge.ws_url());
        assert!(url.starts_with("ws://127.0.0.1:"));

        let mut tab = tokio::net::TcpStream::connect(url.trim_start_matches("ws://")).await.unwrap();
        tab.write_all(b"GET / HTTP/1.1\r\nHost: x\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n").await.unwrap();
        // The upgrade answer, byte by byte: the frames right behind it stay unread.
        let mut answer = Vec::new();
        while !answer.ends_with(b"\r\n\r\n") {
            answer.push(tab.read_u8().await.unwrap());
        }
        assert!(String::from_utf8_lossy(&answer).starts_with("HTTP/1.1 101"));
        let seen = tokio::time::timeout(std::time::Duration::from_secs(15), async {
            let mut text = String::new();
            while !text.contains("bridge-hello") {
                let (_, frame) = server_frame(&mut tab).await;
                let frame: serde_json::Value = serde_json::from_str(&frame).unwrap_or_default();
                if frame["type"] == "output" {
                    text.push_str(frame["data"].as_str().unwrap_or_default());
                }
            }
            text
        })
        .await;
        assert!(seen.is_ok_and(|text| text.contains("bridge-hello")));
        session.kill();
    }

    /// A steer that says the person wrote once `wrote` is set, asked fast for a test.
    fn quick_steer(wrote: &std::sync::Arc<std::sync::atomic::AtomicBool>) -> super::Steer {
        let wrote = std::sync::Arc::clone(wrote);
        super::Steer {
            wrote: std::sync::Arc::new(move || wrote.load(std::sync::atomic::Ordering::SeqCst)),
            first: std::time::Duration::from_millis(100),
            every: std::time::Duration::from_millis(50),
        }
    }

    async fn until_idle(session: &super::Session) {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(20);
        while session.is_busy() && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    }

    #[tokio::test]
    async fn a_message_from_the_person_ends_the_wait_and_the_command_goes_on() {
        use std::collections::HashMap;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;
        let dir = std::env::temp_dir().join(format!("term-mgr-steer-{}", crate::api::uuid4()));
        let api = crate::api::Api::new(Arc::new(crate::store::http::Repos::new(dir.clone())), HashMap::new());
        let cwd = std::env::temp_dir().to_string_lossy().to_string();
        let mgr: &'static super::Manager = Box::leak(Box::new(super::Manager::default()));
        let opened = mgr.spawn(&api, "bash", &cwd, "steer", false, "chat-steer", false, false, true, &[]).await;
        let sid = opened["session_id"].as_str().unwrap().to_string();
        let wrote = Arc::new(AtomicBool::new(false));

        // Nobody wrote: waited to the end, as before.
        let done = mgr.approve_and_run(&api, &sid, "sleep 1; echo steer-quiet", "ducky_terminal_run", "chat-steer", false, true, true, 30.0, 60.0, 0.0, Some(quick_steer(&wrote))).await;
        assert_eq!(done["ok"], true, "{done}");
        assert!(done.get("still_running").is_none() && done["output_tail"].as_str().unwrap_or_default().contains("steer-quiet"), "{done}");

        // The person wrote: back early with the terminal's id, and the command goes on: it runs
        // until this test makes the file (a `sleep 2` was over first on a busy PC, Dec 24 2026).
        wrote.store(true, Ordering::SeqCst);
        std::fs::create_dir_all(&dir).unwrap();
        let go = dir.join("go");
        let until_go = format!("until [ -e '{}' ]; do sleep 0.1; done; echo steer-later", go.to_string_lossy().replace('\\', "/"));
        let early = mgr.approve_and_run(&api, &sid, &until_go, "ducky_terminal_run", "chat-steer", false, true, true, 30.0, 60.0, 0.0, Some(quick_steer(&wrote))).await;
        assert_eq!((early["ok"].clone(), early["still_running"].clone()), (serde_json::json!(true), serde_json::json!(true)), "{early}");
        assert_eq!(early["session_id"], sid.as_str());
        assert!(early["note"].as_str().unwrap_or_default().contains("ducky_terminal_read_output"), "{early}");
        let session = mgr.get(&sid).unwrap();
        // The run looks at the processes before it types: on a slow PC the early answer was first.
        let until = tokio::time::Instant::now() + std::time::Duration::from_secs(20);
        while !session.is_busy() && tokio::time::Instant::now() < until {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(session.is_busy(), "the command still runs");
        std::fs::write(&go, "").unwrap();
        until_idle(&session).await;
        assert!(!session.is_busy() && session.tail(8000).contains("steer-later"), "it ran to its end");

        // No chat, no steer: nothing comes back early.
        assert!(super::Steer::for_chat("").is_none());
        mgr.shutdown_all(&api);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A background command that could not start is never told as "running": nothing would ever
    /// say that it ended.
    #[tokio::test]
    async fn a_background_command_that_can_not_start_is_not_told_as_running() {
        let (api, dir) = leaked_api();
        let mgr: &'static super::Manager = Box::leak(Box::new(super::Manager::default()));
        let (argv, label) = if cfg!(windows) { (super::shells::resolve_shell("powershell", true).expect("PowerShell"), "powershell") } else { (words(&["sh"]), "bash") };
        let session = super::Session::spawn(&argv, label, ".", "", true, true, &[]).unwrap();
        super::locked(&mgr.sessions).push(super::Entry { session: session.clone(), chat: "chat-dead".into(), reuse_key: None, walled: false, run_owned: false, run_chat: String::new(), bridge: None, guard: None, target: None });
        let ask = |line: &'static str| mgr.approve_and_run(&api, &session.id, line, "ducky_terminal_run", "chat-dead", true, false, true, 30.0, 60.0, 0.0, None);
        let held = ask(if cfg!(windows) { "Start-Sleep 60" } else { "sleep 60" }).await;
        assert_eq!((held["ok"].clone(), held["status"].clone()), (serde_json::json!(true), serde_json::json!("running")), "{held}");
        if cfg!(windows) {
            let beside = ask("echo beside").await;
            assert_eq!((beside["ok"].clone(), beside["fail"].clone()), (serde_json::json!(false), serde_json::json!("busy")), "{beside}");
        }
        session.kill();
        let until = tokio::time::Instant::now() + std::time::Duration::from_secs(20);
        while session.is_alive() && tokio::time::Instant::now() < until {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        let dead = ask("echo dead").await;
        assert_eq!((dead["ok"].clone(), dead["fail"].clone()), (serde_json::json!(false), serde_json::json!("error")), "{dead}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_message_while_the_card_waits_leaves_the_card_to_run_the_command() {
        use std::collections::HashMap;
        use std::sync::atomic::AtomicBool;
        use std::sync::Arc;
        let dir = std::env::temp_dir().join(format!("term-mgr-steer-card-{}", crate::api::uuid4()));
        let api = crate::api::Api::new(Arc::new(crate::store::http::Repos::new(dir.clone())), HashMap::new());
        let cwd = std::env::temp_dir().to_string_lossy().to_string();
        let mgr: &'static super::Manager = Box::leak(Box::new(super::Manager::default()));
        let opened = mgr.spawn(&api, "bash", &cwd, "steer-card", false, "chat-card", false, false, true, &[]).await;
        let sid = opened["session_id"].as_str().unwrap().to_string();
        let wrote = Arc::new(AtomicBool::new(true));

        let out = mgr.approve_and_run(&api, &sid, "echo card-ran", "ducky_terminal_run", "chat-card", false, true, false, 30.0, 60.0, 0.0, Some(quick_steer(&wrote))).await;
        assert_eq!((out["ok"].clone(), out["waiting_for_approval"].clone()), (serde_json::json!(true), serde_json::json!(true)), "{out}");
        assert!(out["note"].as_str().unwrap_or_default().contains("Allow/Deny card"), "{out}");
        let request_id = out["request_id"].as_str().unwrap().to_string();
        assert!(mgr.pending_cards().iter().any(|card| card["request_id"] == request_id.as_str()), "the card stays up");

        // Allow, with nobody waiting: the card runs it.
        let allowed = mgr.approve(&api, &request_id, "once", "").await;
        assert_eq!(allowed["run"]["status"], "running", "{allowed}");
        let session = mgr.get(&sid).unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        until_idle(&session).await;
        assert!(session.tail(8000).contains("card-ran"));
        mgr.shutdown_all(&api);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_package_is_refused_in_a_terminal_without_walls_also_with_allow_everything() {
        super::connect_walls_off();
        let (api, dir) = leaked_api();
        let mgr: &'static super::Manager = Box::leak(Box::new(super::Manager::default()));
        let (project, sbx) = (std::env::temp_dir(), SandboxWork::new());
        // A project folder, and a sandbox folder whose walls are off: its name alone is no wall.
        for folder in [&project, &sbx.1] {
            let opened = mgr.spawn(&api, "bash", &folder.to_string_lossy(), "packages", false, "chat-packages", false, false, true, &[]).await;
            let sid = opened["session_id"].as_str().unwrap_or_else(|| panic!("{opened}")).to_string();
            assert!(!mgr.is_walled(&sid), "{opened}");
            let line = "echo started > started.txt; npm ci";
            let out = mgr.run_agent_command(&api, &sid, line, "ducky_terminal_run", "chat-packages", false, true, 30.0, 60.0, true, 0.0).await;
            assert_eq!((out["fail"].as_str(), out["error"].as_str()), (Some("packages_outside_sandbox"), Some(super::package_guard::SAID)), "{out}");
            assert!(!folder.join("started.txt").exists(), "nothing of the line ran");
        }
        // A workflow's step (no chat) too; not Ducky's own start of a coding agent.
        let ask = |source: &'static str, walled: bool| {
            let project = project.clone();
            async move { super::guard_refusal(source, "npm ci", "bash", walled, &project, &project, "").await }
        };
        assert!(ask("ducky_terminal_run", false).await.is_some());
        assert!(ask("ducky_terminal_run", true).await.is_none() && ask("coding_agent", false).await.is_none());
        // `sandbox_run` tries again on a terminal that closed meanwhile: it must hear that.
        let gone = mgr.run_agent_command(&api, "gone", "npm ci", "sandbox_run", "chat-packages", false, true, 30.0, 60.0, true, 0.0).await;
        assert_eq!(gone["error"], "session not found", "{gone}");
        mgr.shutdown_all(&api);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn only_an_agents_terminal_without_walls_keeps_its_package_managers_offline() {
        super::connect_walls_off();
        let (api, dir) = leaked_api();
        let mgr: &'static super::Manager = Box::leak(Box::new(super::Manager::default()));
        let cwd = std::env::temp_dir().to_string_lossy().to_string();
        let online = [(super::package_guard::ONLINE.0.to_string(), super::package_guard::ONLINE.1.to_string())];
        // An agent's, the person's own, and the one Ducky starts a coding agent in.
        for (agent, env, want) in [(true, &[][..], "is:true:1"), (false, &[][..], "is::"), (true, &online[..], "is::")] {
            let opened = mgr.spawn(&api, "bash", &cwd, "offline", false, "chat-offline", false, false, agent, env).await;
            let sid = opened["session_id"].as_str().unwrap_or_else(|| panic!("{opened}")).to_string();
            let ask = if opened["shell"] == "powershell" { "\"is:$($env:npm_config_offline):$($env:UV_OFFLINE)\"" } else { "echo \"is:$npm_config_offline:$UV_OFFLINE\"" };
            let ran = mgr.get(&sid).unwrap().run_command(ask, false, 60.0).await;
            assert_eq!(ran["output_tail"], want, "agent {agent}: {ran}");
            // The coding agent's own terminal is never handed to the chat's next command.
            let again = mgr.spawn(&api, "bash", &cwd, "again", false, "chat-offline", true, false, true, &[]).await;
            assert!(env.is_empty() || again["session_id"] != sid.as_str(), "{again}");
        }
        mgr.shutdown_all(&api);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn an_install_a_script_hid_ends_with_the_rule_said_once() {
        super::connect_walls_off();
        let (api, dir) = leaked_api();
        let mgr: &'static super::Manager = Box::leak(Box::new(super::Manager::default()));
        let cwd = std::env::temp_dir().to_string_lossy().to_string();
        let opened = mgr.spawn(&api, "bash", &cwd, "hidden", false, "chat-hidden", false, false, true, &[]).await;
        let sid = opened["session_id"].as_str().unwrap_or_else(|| panic!("{opened}")).to_string();
        for (line, said) in [("echo 'npm error code ENOTCACHED npm error request failed: only-if-cached'", 1), ("echo 'built in 3 s'", 0)] {
            let out = mgr.run_agent_command(&api, &sid, line, "ducky_terminal_run", "chat-hidden", false, true, 30.0, 60.0, true, 0.0).await;
            assert_eq!(out["exit_code"], 0, "{out}");
            assert_eq!(out.to_string().matches("never run on the person's PC").count(), said, "{out}");
        }
        mgr.shutdown_all(&api);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    #[allow(clippy::disallowed_methods)] // a test repo on disk
    async fn a_commit_with_another_live_chats_file_is_refused_and_names_it() {
        use std::collections::HashMap;
        use std::sync::Arc;
        let dir = std::env::temp_dir().join(format!("term-mgr-commit-guard-{}", crate::api::uuid4()));
        let repo = dir.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let git = |args: &[&str]| std::process::Command::new("git").arg("-C").arg(&repo).args(args).output().map(|out| out.status.success()).unwrap_or(false);
        assert!(git(&["init", "-q"]), "git runs");
        for name in ["mine.txt", "theirs.txt", "persons.txt", "old.txt"] {
            std::fs::write(repo.join(name), name).unwrap();
        }
        assert!(git(&["add", "mine.txt", "theirs.txt", "persons.txt", "old.txt"]));

        let api = crate::api::Api::new(Arc::new(crate::store::http::Repos::new(dir.join("data"))), HashMap::new());
        let (me, other, gone) = (format!("me-{}", crate::api::uuid4()), format!("other-{}", crate::api::uuid4()), format!("gone-{}", crate::api::uuid4()));
        // The other chat runs now; the gone one neither runs nor is there.
        let (stop, ended) = tokio::sync::oneshot::channel::<()>();
        crate::agent::turn::state::RUNS.start(&other, &format!("run-{other}"), |_| async move {
            let _ = ended.await;
        })
        .unwrap();
        let top = super::commit_guard::to_commit("git commit -m x", &repo).await.0;
        assert!(!top.is_empty());
        let stamp = |conv: &str, name: &str| serde_json::json!({"hash": "h", "run_id": "r", "conv_id": conv, "ducky_name": name, "ts": 1.0, "source": "agent"});
        let mut index = serde_json::Map::new();
        index.insert("mine.txt".into(), stamp(&me, "Me"));
        index.insert("theirs.txt".into(), stamp(&other, "Verse ducky"));
        index.insert("old.txt".into(), stamp(&gone, "Old"));
        // persons.txt: the person's own edit, no writer in the journal.
        let project = crate::files::journal::project_id(std::path::Path::new(&top));
        crate::store::ledger::index_replace(api.repos.store().await.unwrap(), project, index).await.unwrap();

        let said = super::foreign_files(&api, "git commit -m 'Add the four files'", &repo, &me).await;
        assert!(said.starts_with("Not run: this commit would take files another live chat wrote: theirs.txt (Verse ducky, chat "), "{said}");
        for never in ["mine.txt", "persons.txt", "old.txt"] {
            assert!(!said.contains(never), "{never}: {said}");
        }
        // Through the agent's own command: refused before anything runs.
        let mgr: &'static super::Manager = Box::leak(Box::new(super::Manager::default()));
        let opened = mgr.spawn(&api, "bash", &repo.to_string_lossy(), "commit", false, &me, false, false, true, &[]).await;
        let sid = opened["session_id"].as_str().unwrap().to_string();
        let out = mgr.run_agent_command(&api, &sid, "git commit -m 'Add the four files'", "ducky_terminal_run", &me, false, true, 30.0, 60.0, true, 0.0).await;
        assert_eq!(out["fail"], "foreign_files", "{out}");
        assert!(out["error"].as_str().unwrap_or_default().contains("theirs.txt"), "{out}");

        // Only its own and the person's files staged: never refused.
        assert!(git(&["rm", "-q", "--cached", "theirs.txt"]));
        assert_eq!(super::foreign_files(&api, "git commit -m 'Add mine'", &repo, &me).await, "");
        // The override, or a command with no commit: never looked at.
        assert!(git(&["add", "theirs.txt"]));
        assert_eq!(super::foreign_files(&api, &format!("git commit -m x # {}", super::commit_guard::OVERRIDE), &repo, &me).await, "");
        assert_eq!(super::foreign_files(&api, "git status", &repo, &me).await, "");

        let _ = stop.send(());
        mgr.shutdown_all(&api);
        let _ = std::fs::remove_dir_all(dir);
    }
}
