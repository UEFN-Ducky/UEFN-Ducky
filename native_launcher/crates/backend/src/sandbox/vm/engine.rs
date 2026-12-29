//! The container engine behind Ducky's Linux VM: how Podman is called on each OS, which
//! machine is Ducky's, what state it is in, and getting it ready one caller at a time.
//!
//! Windows runs Ducky's own Podman (`<tools_root>/podman/podman.exe`) with a WSL 2 machine;
//! macOS and Linux run Podman inside Ducky's Lima VM (`limactl shell`; `vz` on macOS, QEMU
//! with KVM on Linux). No container ever runs on the PC's own Docker or Podman.
//! Every engine command gets Ducky's own environment plus the engine's config folders,
//! never a sandbox's: walled code never talks to the engine itself.
//!
//! Everything here blocks (it runs programs): call it from `spawn_blocking` or a thread.
#![allow(clippy::disallowed_methods)]

use std::collections::{BTreeMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::Value;

use super::contracts::{Capacity, Commands, EngineState, Health, Installer, Recovery, Services, Storage, VmError, VmResult};
use super::idle::Idle;
use super::upgrade;
use crate::sandbox::slow_vm::{self, patience};
use crate::sandbox::{place, vm_disk, wsl};

/// Time limit of one engine command.
pub const CALL_LIMIT: Duration = Duration::from_secs(60);
/// The same for the list of saved volumes before a stop: it never holds a stop up for long.
const NOTE_LIMIT: Duration = Duration::from_secs(10);
/// Time limit of starting the machine.
pub const START_LIMIT: Duration = Duration::from_secs(180);
/// The same for a Lima machine (macOS, Linux). A good start took close to 180 s on an Intel Mac
/// with a one-CPU VM (Dec 2026), so [`START_LIMIT`] cut off starts that were about to end, and
/// every retry with them.
const LIMA_START_LIMIT: Duration = Duration::from_secs(360);

fn start_limit(os: Os) -> Duration {
    match os {
        Os::Windows => START_LIMIT,
        Os::MacOs | Os::Linux => LIMA_START_LIMIT,
    }
}
/// Time limit of setting the machine up on Windows: its `init` with the download of Linux
/// (`windows::FIRST_INIT_SECONDS`), then 15 minutes for everything else.
pub const SETUP_LIMIT: Duration = Duration::from_secs(75 * 60);
/// macOS and Linux set-up: the Lima download, then `limactl start`'s own 1800 s (its first
/// start downloads the guest image and installs Podman in it), then what a slow Mac still needs
/// for that installation (`macos::finishes_by_itself`).
const LIMA_SETUP_LIMIT: Duration = Duration::from_secs(3600);
/// How long a caller waits for setup or start before it is told to come back.
pub const PATIENCE: Duration = Duration::from_secs(10);
/// How often a waiting caller looks whether it should go on waiting.
const WAIT_SLICE: Duration = Duration::from_millis(250);

pub const SETTING_UP: &str = "Setting up the sandbox VM (first time, a few minutes). Try again shortly.";
pub const STARTING: &str = "Starting the sandbox VM. Try again shortly.";
/// The fix of every "busy, not broken" refusal (set-up, start, check or stop under way).
pub const TRY_AGAIN: &str = "Try again shortly.";
pub const CHECKING: &str = "Checking the sandbox VM. Try again shortly.";
pub const STOPPING: &str = "The sandbox VM is stopping. Try again shortly.";
/// The machine's state could not be read: never said of one that is known to be stopped.
pub const NOT_ANSWERING: &str = "Ducky's Linux VM is not answering right now";
/// How long after an unclear answer the machine is asked again.
const ASK_AGAIN: Duration = if cfg!(test) { Duration::from_millis(30) } else { Duration::from_secs(3) };
/// A machine that is on and whose engine refuses for this long is broken, not busy: a start
/// repairs it.
const REFUSES_FOR: Duration = if cfg!(test) { Duration::from_secs(1) } else { Duration::from_secs(20) };

// ---------------------------------------------------------------- how podman is called

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Os {
    Windows,
    Linux,
    MacOs,
}

impl Os {
    pub fn current() -> Os {
        if cfg!(windows) {
            Os::Windows
        } else if cfg!(target_os = "macos") {
            Os::MacOs
        } else {
            Os::Linux
        }
    }

    /// Ducky's machine is a Lima VM (`vm::macos`): macOS and Linux. Windows' is Podman's WSL machine.
    pub fn lima(self) -> bool {
        self != Os::Windows
    }
}

/// How Ducky's machine is made and where it lives. The default is every PC's until the person
/// chooses otherwise.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MachineOptions {
    /// The data root whose `vm` folder holds the machine ([`windows_data`]).
    pub data_dir: PathBuf,
    /// The new machine's disk. A machine that exists keeps its own.
    pub disk_gb: u32,
    /// False: no hardware virtualization, the VM runs in software (Linux without KVM).
    pub accelerated: bool,
}

impl Default for MachineOptions {
    fn default() -> MachineOptions {
        MachineOptions { data_dir: crate::app_data_dir(), disk_gb: super::windows::DISK_GB, accelerated: true }
    }
}

impl MachineOptions {
    /// This Ducky's options: the one place every start path reads them from.
    ///
    /// `data_dir` is never the folder the person chose (`place::folder`): a move puts the disk
    /// there under the old paths (Windows: the distro of the same name, Linux: a link at
    /// `LIMA_HOME`), so the machine's name, records and locks stay where they are. Asking for
    /// it here would also wait for itself: `place` asks for [`Paths::this_ducky`].
    pub fn this_ducky() -> MachineOptions {
        MachineOptions { disk_gb: vm_disk::size_gb(), accelerated: slow_vm::accelerated(), ..MachineOptions::default() }
    }
}

/// Asked before every start of the machine, on every path: its disk is there, whole, and
/// nobody is changing or moving it. Puts right what a change left that Ducky's end cut off.
/// Blocks (it may run WSL commands).
pub fn may_start() -> VmResult<()> {
    // Never asked again when an earlier answer already refuses: nothing touches a disk that is away.
    start_gate(place::missing(), place::moving(), vm_disk::before_start)
}

fn start_gate(missing: Option<String>, moving: bool, disk: impl FnOnce() -> Result<(), String>) -> VmResult<()> {
    let refused = |reason: String, fix: &str| Err(VmError::Refused { reason, fix: fix.into() });
    if let Some(why) = missing {
        return refused(why, "Connect the drive, then try again.");
    }
    if moving {
        return refused("Ducky's sandbox data is being moved to another folder; the VM stays off until that is done".into(), "Wait until the move is done.");
    }
    disk().or_else(|why| refused(why, "Wait until the change is done."))
}

/// Which of Ducky's Linux machines: the one all chats share, or a chat's own.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Machine {
    Shared,
    /// By its chat's id, checked ([`Machine::own`]): it names a folder.
    Own(String),
}

/// The folder in Ducky's data that holds the chats' own machines, one folder per chat.
const OWN_MACHINES: &str = "machines";

impl Machine {
    /// The own machine of `chat`; None for an id that can't be a folder's name.
    pub fn own(chat: &str) -> Option<Machine> {
        let plain = (1..=64).contains(&chat.len()) && chat.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
        plain.then(|| Machine::Own(chat.to_string()))
    }

    /// The chat it belongs to; None for the shared one.
    pub fn chat(&self) -> Option<&str> {
        match self {
            Machine::Shared => None,
            Machine::Own(chat) => Some(chat),
        }
    }

    /// Its data root under Ducky's own, `app_data`. Everything of a machine is named by this
    /// folder: its Lima or WSL name, profile, locks and notes.
    pub fn root(&self, app_data: &Path) -> PathBuf {
        match self {
            Machine::Shared => app_data.to_path_buf(),
            Machine::Own(chat) => app_data.join(OWN_MACHINES).join(chat),
        }
    }
}

/// The own machines that have a folder in `app_data`, chosen now or left by an earlier run.
#[allow(clippy::disallowed_methods)] // one folder list, from blocking threads
pub fn own_machines_in(app_data: &Path) -> Vec<Machine> {
    let entries = std::fs::read_dir(app_data.join(OWN_MACHINES)).into_iter().flatten().flatten();
    let mut found: Vec<Machine> = entries.filter(|e| e.file_type().is_ok_and(|kind| kind.is_dir())).filter_map(|e| Machine::own(e.file_name().to_str()?)).collect();
    found.sort();
    found
}

/// The shared machine and every own one on this PC. A folder list; starts nothing.
pub fn kept_machines() -> Vec<Machine> {
    std::iter::once(Machine::Shared).chain(own_machines_in(&MachineOptions::this_ducky().data_dir)).collect()
}

/// Ducky's folders the engine lives in. Never a sandbox's.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Paths {
    /// Shared portable tools (`sandbox::paths::tools_root`).
    pub tools_root: PathBuf,
    /// This Ducky's data root (`app_data_dir`): one machine per data root.
    pub app_data: PathBuf,
    /// macOS and Linux `LIMA_HOME`: short (`~/.ducky-lima`, as `vm::macos::lima_home`) so
    /// Lima's sockets fit macOS's 104 bytes (Linux's 108).
    pub lima_home: PathBuf,
}

impl Paths {
    pub fn this_ducky() -> Paths {
        Paths { tools_root: crate::sandbox::paths::tools_root(), app_data: MachineOptions::this_ducky().data_dir, lima_home: super::macos::lima_home() }
    }

    /// `machine`'s folders: its own data root, with the shared tools and Lima home.
    pub fn of(machine: &Machine) -> Paths {
        let shared = Paths::this_ducky();
        Paths { app_data: machine.root(&shared.app_data), ..shared }
    }

    /// How the machine of these folders is made ([`super::windows::at`] takes it too).
    pub fn options(&self) -> MachineOptions {
        MachineOptions { data_dir: self.app_data.clone(), ..MachineOptions::this_ducky() }
    }

    /// Ducky's own pinned `limactl`, where `macos::setup_lima` downloads it. Never PATH's.
    fn limactl(&self) -> PathBuf {
        super::macos::limactl_in(&self.tools_root)
    }
}

/// A program, the arguments that come before the caller's, and the variables added to
/// Ducky's own environment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EngineCmd {
    pub program: PathBuf,
    pub first_args: Vec<String>,
    pub env: Vec<(String, String)>,
}

/// Every engine program (podman.exe, wsl.exe, limactl, PowerShell) starts with no console
/// window: `CREATE_NO_WINDOW` on Windows. A podman.exe started without it showed a console
/// titled with its path during VM start.
pub fn no_window(cmd: &mut Command) -> &mut Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    cmd
}

impl EngineCmd {
    /// A ready `Command` with `args` after the first ones, with no console window
    /// ([`no_window`]), whoever starts it. Inherits Ducky's environment; adds only `env`.
    pub fn command<S: AsRef<str>>(&self, args: &[S]) -> Command {
        let mut cmd = Command::new(&self.program);
        no_window(&mut cmd);
        cmd.args(&self.first_args).args(args.iter().map(AsRef::as_ref));
        for (k, v) in &self.env {
            cmd.env(k, v);
        }
        cmd
    }
}

fn path_str(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

/// The Windows machine's private folder, as `windows::data_dir` (`<app data>/vm/podman`).
pub fn windows_data(paths: &Paths) -> PathBuf {
    paths.app_data.join("vm").join("podman")
}

/// Longest wait for another process's bring-up of the same machine (a first set-up took
/// 150 s, S1.3).
const BRING_UP_WAIT: Duration = Duration::from_secs(15 * 60);
/// Files in a machine's bring-up folder (`PodmanDriver::bring_up_dir`).
pub(super) const START_LOCK: &str = "start.lock";
/// Held only while a bring-up runs (inside [`START_LOCK`], after its look found the machine
/// not up for this folder): a holder of the start lock that only looks is no bring-up. The stop
/// after a close holds it too (`at_close`): a start then waits for the stop.
const BRINGING_UP: &str = "bringing-up.lock";
const BRING_UP_ANSWER: &str = "bring-up.json";

/// Holds `dir/start.lock`; with it, whether another holder was waited for. Polls, so a caller
/// cut off by its own limit lets go. None: the file can't be opened, or another holder kept
/// it for `wait`.
#[allow(clippy::disallowed_methods)] // a small file, from a driver thread
pub(super) fn hold_start_lock(dir: &Path, wait: Duration) -> Option<(std::fs::File, bool)> {
    let _ = std::fs::create_dir_all(dir);
    let file = std::fs::OpenOptions::new().create(true).append(true).read(true).open(dir.join(START_LOCK)).ok()?;
    let deadline = Instant::now() + wait;
    let mut waited = false;
    loop {
        match file.try_lock() {
            Ok(()) => return Some((file, waited)),
            Err(std::fs::TryLockError::WouldBlock) if Instant::now() < deadline => {
                waited = true;
                std::thread::sleep(Duration::from_millis(200));
            }
            Err(_) => return None,
        }
    }
}

/// Another process is bringing the machine up now (it holds `dir/`[`BRINGING_UP`]). The
/// machine may already answer (running, `podman info` ok) before that bring-up has mounted
/// the folder again, and a box made in that gap fails `statfs /ducky/data/<sandbox>/…`.
/// A holder of the start lock that is only looking ([`one_bring_up`]'s `up`) does not count:
/// counting it sent every backend that read Ready into a start of its own, each looking under
/// the lock in turn, so ready calls queued past their patience (`This sandbox's VM box isn't
/// running yet`, stops refused, volumes left in use). Never waits.
#[allow(clippy::disallowed_methods)] // a small file, from a driver thread
pub(super) fn bring_up_running(dir: &Path) -> bool {
    let Ok(file) = std::fs::OpenOptions::new().append(true).read(true).open(dir.join(BRINGING_UP)) else { return false };
    matches!(file.try_lock(), Err(std::fs::TryLockError::WouldBlock))
}

/// `dir/`[`BRINGING_UP`], held for the bring-up that follows. None when it can't be opened
/// or another process holds it (a bring-up without the start lock): the bring-up runs anyway.
#[allow(clippy::disallowed_methods)] // a small file, from a driver thread
pub(super) fn mark_bringing_up(dir: &Path) -> Option<std::fs::File> {
    let _ = std::fs::create_dir_all(dir);
    let file = std::fs::OpenOptions::new().create(true).append(true).read(true).open(dir.join(BRINGING_UP)).ok()?;
    file.try_lock().ok().map(|()| file)
}

/// One bring-up of a machine at a time, across every process that uses it (the live tests'
/// backends, a second Ducky window): several at once each remounted the folder, re-ran the
/// guest firewall and restarted the engine under the others' new boxes (`statfs
/// /ducky/data/<sandbox>/…: no such file`, on WSL and on Lima). After taking the lock it
/// looks again (`up`: ready, with this Ducky's folder mounted): a bring-up another process
/// just finished is not redone. True from the second return: it was reused.
pub(super) fn one_bring_up(dir: &Path, wait: Duration, up: &dyn Fn() -> bool, bring_up: &dyn Fn() -> VmResult<()>) -> VmResult<bool> {
    let held = hold_start_lock(dir, wait);
    match &held {
        None => eprintln!("sandbox_vm: pid {} brings the VM up without the machine-wide start lock ({})", std::process::id(), dir.display()),
        Some((_, waited)) => {
            if up() {
                return Ok(true);
            }
            eprintln!("sandbox_vm: pid {} brings the VM up (waited for another: {waited})", std::process::id());
        }
    }
    let _bringing = mark_bringing_up(dir);
    bring_up().map(|()| false)
}

#[allow(clippy::disallowed_methods)] // a small file, from a driver thread
fn save_bring_up(dir: &Path, answer: &serde_json::Value) {
    let _ = std::fs::create_dir_all(dir);
    let _ = std::fs::write(dir.join(BRING_UP_ANSWER), answer.to_string());
}

#[allow(clippy::disallowed_methods)] // a small file, from a driver thread
fn saved_bring_up(dir: &Path) -> Option<serde_json::Value> {
    serde_json::from_str(&std::fs::read_to_string(dir.join(BRING_UP_ANSWER)).ok()?).ok()
}

/// Every process that reaches for a machine holds a shared lock on this file in its bring-up
/// folder, so a process about to stop the machine (idle, app shutdown) sees whether another
/// one still uses it.
const USERS_LOCK: &str = "users.lock";

/// What this process keeps about one machine, whichever [`PodmanDriver`] asks ([`here`]).
#[derive(Default)]
struct Here {
    /// This process's share of the machine's [`USERS_LOCK`].
    user: Mutex<Option<std::fs::File>>,
    /// A look at the machine and its stop never overlap (Windows). `podman machine list` asks WSL
    /// whether the distro runs, then runs a command in it (`wsl -d <distro> sh`): a stop that ends
    /// between the two has that command boot the distro again, with nothing left to stop it
    /// (walls soak-x64: the VM back up a minute after its idle stop).
    looking: std::sync::RwLock<()>,
    /// [`PodmanDriver::mounted_here`] was answered for the machine as it runs now. Off, its mount is
    /// gone: another program can boot the distro next, without Ducky's folder and without what keeps
    /// it on, and it reads Ready like Ducky's own start.
    mount_asked: std::sync::atomic::AtomicBool,
}

/// The one [`Here`] of the machine whose bring-up folder is `dir`.
fn here(dir: PathBuf) -> Arc<Here> {
    static ALL: Mutex<BTreeMap<PathBuf, Arc<Here>>> = Mutex::new(BTreeMap::new());
    Arc::clone(ALL.lock().unwrap_or_else(|p| p.into_inner()).entry(dir).or_default())
}

#[allow(clippy::disallowed_methods)] // a small file, from a driver thread
fn open_users_lock(dir: &Path) -> Option<std::fs::File> {
    let _ = std::fs::create_dir_all(dir);
    std::fs::OpenOptions::new().create(true).append(true).read(true).open(dir.join(USERS_LOCK)).ok()
}

/// This process uses the machine: it holds its share (once; a share it already holds stays).
fn note_user_in(slot: &Mutex<Option<std::fs::File>>, dir: &Path) {
    let mut mine = slot.lock().unwrap_or_else(|p| p.into_inner());
    if mine.is_none() {
        *mine = open_users_lock(dir).filter(|file| file.try_lock_shared().is_ok());
    }
}

/// Another process holds a share of the machine. Asked only by a stop (idle or shutdown), so
/// this process's own share is let go first (two handles conflict inside one process too) and
/// is not taken back: an idle process is no user, and holds a share again only when it uses
/// the machine ([`note_user_in`]). Taking it back kept two idle processes holding the machine
/// up for each other for good (vm-fallback-x64: `idle_due` true, nothing held, never stopped).
fn others_use_in(slot: &Mutex<Option<std::fs::File>>, dir: &Path) -> bool {
    let mut mine = slot.lock().unwrap_or_else(|p| p.into_inner());
    drop(mine.take());
    let Some(probe) = open_users_lock(dir) else { return false };
    // Alone: the probe's lock goes with it.
    matches!(probe.try_lock(), Err(std::fs::TryLockError::WouldBlock))
}


/// `podman.exe` on Windows: the path `windows::ensure_ready` saved in `podman-exe`, else the
/// tools folder's.
#[allow(clippy::disallowed_methods)] // one small file
fn windows_exe(paths: &Paths) -> PathBuf {
    std::fs::read_to_string(windows_data(paths).join("podman-exe"))
        .ok()
        .map(|saved| PathBuf::from(saved.trim()))
        .filter(|saved| !saved.as_os_str().is_empty())
        .unwrap_or_else(|| paths.tools_root.join("podman").join("podman.exe"))
}

/// The machine `windows.rs` builds: its program and moved profile (`windows::machine_env`).
/// Podman ignores `XDG_CONFIG_HOME` on Windows, so the whole profile moves.
fn windows_machine_tool(paths: &Paths) -> EngineCmd {
    let program = windows_exe(paths);
    let bin = program.parent().map(Path::to_path_buf).unwrap_or_default();
    EngineCmd { env: super::windows::machine_env(&windows_data(paths), &bin), program, first_args: Vec::new() }
}

/// Ducky's machine name on `os`: Windows keeps the one `windows.rs` made for this install
/// (`uefn-ducky-<id>`); Linux and macOS name their Lima VM [`machine_name`] of the data root.
pub fn machine_for(os: Os, paths: &Paths) -> String {
    match os {
        Os::Windows => super::windows::machine_name(&windows_data(paths)),
        _ => machine_name(&paths.app_data),
    }
}

/// How Podman is called on `os` for Ducky's machine `machine`.
pub fn podman(os: Os, paths: &Paths, machine: &str) -> EngineCmd {
    match os {
        Os::Windows => {
            // Container commands name the machine; `podman machine ...` calls don't.
            let mut cmd = windows_machine_tool(paths);
            cmd.env.push(("CONTAINER_CONNECTION".into(), machine.into()));
            cmd
        }
        // Inside the Lima VM, never the PC's own `podman`.
        Os::Linux | Os::MacOs => EngineCmd {
            program: paths.limactl(),
            first_args: vec!["shell".into(), machine.into(), "podman".into()],
            env: lima_env(paths),
        },
    }
}

/// What stands for the guest's copy of a PC file in [`podman_with_host_file`]'s arguments.
const GUEST_FILE: &str = "@DUCKY_GUEST_FILE@";

/// The guest side of [`podman_with_host_file`]: copies stdin into a private file in the guest
/// user's runtime folder (a tmpfs, 0600, the user rootless Podman runs as), runs Podman with
/// that path in place of [`GUEST_FILE`], and removes the file when the call ends, failed or
/// killed. A file a dropped ssh left behind is swept by the next call after an hour.
const GUEST_FILE_SCRIPT: &str = r#"d="${XDG_RUNTIME_DIR:-/run/user/$(id -u)}"
find "$d" -maxdepth 1 -name 'ducky-file-*' -mmin +60 -delete 2>/dev/null
umask 077
f=$(mktemp "$d/ducky-file-XXXXXX") || exit 125
trap 'rm -f "$f"' EXIT
trap 'exit 129' HUP INT TERM
cat > "$f" || exit 125
for a; do shift; [ "$a" = @DUCKY_GUEST_FILE@ ] && a="$f"; set -- "$@" "$a"; done
podman "$@""#;

/// A Podman call on `os` whose `flag` names a file on the PC: `(cmd, args, stdin)`. macOS's
/// and Linux's Podman runs in the Lima guest, whose one mount is the sandboxes folder (no place
/// for a credential), so the file's bytes go in over `limactl shell`'s stdin to
/// [`GUEST_FILE_SCRIPT`]: no mount, and never argv, env or a log. Windows' remote client reads
/// the PC's file itself.
#[allow(clippy::disallowed_methods)] // one small file, read whole
pub fn podman_with_host_file(os: Os, paths: &Paths, machine: &str, args: &[String], flag: &str) -> std::io::Result<(EngineCmd, Vec<String>, Option<Vec<u8>>)> {
    let mut cmd = podman(os, paths, machine);
    let at = args.iter().position(|a| a == flag).map(|i| i + 1).filter(|&i| i < args.len() && os.lima());
    let Some(at) = at else { return Ok((cmd, args.to_vec(), None)) };
    let bytes = std::fs::read(&args[at])?;
    cmd.first_args.pop(); // "podman": the script calls it
    let mut out: Vec<String> = ["sh", "-c", GUEST_FILE_SCRIPT, "ducky"].map(String::from).to_vec();
    out.extend(args.iter().enumerate().map(|(i, a)| if i == at { GUEST_FILE.to_string() } else { a.clone() }));
    Ok((cmd, out, Some(bytes)))
}

fn lima_env(paths: &Paths) -> Vec<(String, String)> {
    vec![("LIMA_HOME".into(), path_str(&paths.lima_home))]
}

/// `limactl` itself (macOS and Linux machine list, start, stop).
pub fn limactl(paths: &Paths) -> EngineCmd {
    EngineCmd { program: paths.limactl(), first_args: Vec::new(), env: lima_env(paths) }
}

/// The program that manages the machine: `podman machine ...` on Windows, `limactl ...` on
/// macOS and Linux.
fn machine_tool(os: Os, paths: &Paths) -> EngineCmd {
    match os {
        Os::MacOs | Os::Linux => limactl(paths),
        Os::Windows => windows_machine_tool(paths),
    }
}

/// Ducky's machine for this data root: `ducky-` and a hash of the root, so a test Ducky
/// (its own data root) never reuses or stops the person's machine.
pub fn machine_name(data_root: &Path) -> String {
    let mut text = path_str(data_root).replace('\\', "/");
    while text.len() > 1 && text.ends_with('/') {
        text.pop();
    }
    if cfg!(any(windows, target_os = "macos")) {
        text = text.to_lowercase();
    }
    // FNV-1a: stable across Rust versions, unlike `DefaultHasher`.
    let hash = text.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3));
    format!("ducky-{:012x}", hash & 0xffff_ffff_ffff)
}

// ---------------------------------------------------------------- state

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Wsl {
    Ready,
    Missing,
    VirtualizationOff,
    /// `wsl --status` gave no answer in time, or its service failed: nothing is known.
    NoAnswer,
}

/// What WSL itself says about Ducky's distro.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DistroWord {
    Running,
    Stopped,
    /// No answer, a late one, a cut-off one or an error.
    Unread,
}

/// Facts gathered by `Driver::probe`; `state_from` turns them into a state without I/O.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Probes {
    /// Podman (Windows) or Ducky's limactl (macOS, Linux) is there.
    pub tool: bool,
    /// `podman machine list --format json` (Windows) or `limactl list --json` (macOS, Linux).
    pub machines: Option<String>,
    /// `podman info` answered.
    pub info_ok: bool,
    /// `podman info` ended with an error: an answer, unlike one that never came.
    pub info_refused: bool,
    /// WSL's own word, asked when Podman says the machine is off (Windows). Podman says so too
    /// when its own question to WSL failed.
    pub distro_word: Option<DistroWord>,
    /// `wsl --status` (Windows).
    pub wsl: Option<Wsl>,
    /// Why Windows runs no VM and its fix, when it says (`check::why_no_vm`).
    pub no_vm: Option<(String, String)>,
    /// `sw_vers -productVersion`'s major (macOS).
    pub macos_major: Option<u32>,
    /// `/etc/os-release`'s `ID` and `ID_LIKE` (Linux).
    pub distro: Option<String>,
    /// `/dev/kvm` for this account (Linux). None: not looked at, so not usable.
    pub kvm: Option<super::kvm::Kvm>,
    /// The QEMU programs Lima needs that are not on PATH (Linux).
    pub qemu_missing: Vec<String>,
    /// This CPU is Arm (Linux: which QEMU the fix names).
    pub arm: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MachineState {
    Ready,
    /// Only on a clear word that it is off.
    Stopped,
    /// On, and its engine clearly refuses. A start repairs it once that lasts ([`REFUSES_FOR`]).
    EngineDown,
    /// No readable answer (a busy PC). Nothing is started, stopped or cleaned because of it.
    Unknown,
    NotSetUp,
    Cannot { reason: String, fix: String },
}

impl MachineState {
    pub fn engine_state(&self) -> EngineState {
        match self {
            MachineState::Ready => EngineState::Ready,
            // A job may ask for it: that repairs an engine that stays down.
            MachineState::Stopped | MachineState::EngineDown => EngineState::Sleeping,
            MachineState::Unknown => EngineState::Refused { reason: NOT_ANSWERING.into(), fix: TRY_AGAIN.trim_end_matches('.').into() },
            MachineState::NotSetUp => EngineState::Absent,
            MachineState::Cannot { reason, fix } => EngineState::Refused { reason: reason.clone(), fix: fix.clone() },
        }
    }
}

fn cannot(reason: impl Into<String>, fix: impl Into<String>) -> MachineState {
    MachineState::Cannot { reason: reason.into(), fix: fix.into() }
}

/// The fix for a Linux without Podman, by distribution.
pub fn install_podman_fix(distro: Option<&str>) -> String {
    let ids = distro.unwrap_or_default().to_lowercase();
    let has = |id: &str| ids.split_whitespace().any(|w| w == id);
    let line = if has("ubuntu") || has("debian") {
        "sudo apt install podman"
    } else if has("fedora") || has("rhel") || has("centos") || has("rocky") || has("almalinux") {
        "sudo dnf install podman"
    } else if has("arch") || has("manjaro") {
        "sudo pacman -S podman"
    } else if has("opensuse") || has("suse") || has("opensuse-tumbleweed") || has("opensuse-leap") {
        "sudo zypper install podman"
    } else if has("alpine") {
        "sudo apk add podman"
    } else {
        return "Install podman with your distribution's package manager, then try again.".into();
    };
    format!("Install podman: {line}")
}

/// One machine from a machine list: its name, whether it runs, and what kind it is.
struct Listed {
    name: String,
    /// None: the list doesn't say.
    running: Option<bool>,
    kind: Option<String>,
}

/// The machines in a list; None when it is empty text or cut off, which is no list without
/// machines (`[]`; limactl prints nothing then).
fn listed(os: Os, json: &str) -> Option<Vec<Listed>> {
    // podman: one array. limactl: one object per line (newer versions may print an array).
    let values: Vec<Value> = match serde_json::from_str::<Value>(json.trim()) {
        Ok(Value::Array(items)) => items,
        Ok(one @ Value::Object(_)) => vec![one],
        _ if os.lima() => json.lines().map(str::trim).filter(|l| l.starts_with(['{', '['])).map(|l| serde_json::from_str::<Value>(l).ok()).collect::<Option<Vec<Value>>>()?,
        _ => return None,
    };
    let text = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).map(str::to_string);
    let all = values
        .iter()
        .filter_map(|v| match os {
            Os::MacOs | Os::Linux => Some(Listed {
                name: text(v, "name")?,
                running: text(v, "status").filter(|s| !s.is_empty()).map(|s| s == "Running"),
                kind: Some("lima".into()),
            }),
            _ => Some(Listed {
                name: text(v, "Name")?,
                running: v.get("Running").and_then(Value::as_bool),
                kind: text(v, "VMType"),
            }),
        })
        .collect();
    Some(all)
}

/// What `wsl --status` says; None when its answer is unclear. `there`: wsl.exe is on this PC.
fn wsl_from(status: &VmResult<Ran>, there: bool) -> Option<Wsl> {
    let ran = match status {
        Ok(ran) => ran,
        Err(VmError::TimedOut { .. }) => return Some(Wsl::NoAnswer),
        // Windows could not start it (no memory left): not a PC without WSL.
        Err(_) => return Some(if there { Wsl::NoAnswer } else { Wsl::Missing }),
    };
    let said = format!("{}\n{}", ran.stdout, ran.stderr).to_lowercase();
    if said.contains("virtualization") || said.contains("virtual machine platform") || said.contains("hcs_e_hyperv_not_installed") {
        Some(Wsl::VirtualizationOff)
    } else if ran.ok {
        Some(Wsl::Ready)
    } else {
        wsl::refusal(&said).map(|refusal| match refusal {
            wsl::Refusal::NotInstalled => Wsl::Missing,
            wsl::Refusal::Error => Wsl::NoAnswer,
        })
    }
}

/// `ask` runs `wsl --status` within the time it is given. Only an unclear answer is asked for
/// again ([`wsl::Unclear`]); all asks together stay within [`CALL_LIMIT`].
fn wsl_asked(mut ask: impl FnMut(Duration) -> VmResult<(Ran, Option<i32>)>, there: bool, pause: Duration) -> Wsl {
    let began = Instant::now();
    let mut unclear = wsl::Unclear::new();
    loop {
        let (status, code) = match ask(CALL_LIMIT.saturating_sub(began.elapsed())) {
            Ok((ran, code)) => (Ok(ran), code),
            Err(error) => (Err(error), None),
        };
        if let Some(word) = wsl_from(&status, there) {
            return word;
        }
        let said = status.map(|ran| format!("{}\n{}", ran.stdout, ran.stderr)).unwrap_or_default();
        match unclear.heard(&said, code) {
            wsl::Next::Ask => std::thread::sleep(pause),
            wsl::Next::Missing => return Wsl::Missing,
            wsl::Next::NoAnswer => return Wsl::NoAnswer,
        }
    }
}

/// `distro`'s state in a `wsl --list --verbose` answer: `* name  Stopped  2`. A row is whole when
/// it ends in its version. None: the state is in a language that isn't read here, so
/// [`running_word`] is asked.
fn distro_word(distro: &str, list: &VmResult<Ran>) -> Option<DistroWord> {
    let Ok(ran) = list else { return Some(DistroWord::Unread) };
    if !ran.ok {
        // WSL's own code for a PC with no distro at all; any other error says nothing.
        let none = format!("{}{}", ran.stdout, ran.stderr).to_uppercase().contains("WSL_E_DEFAULT_DISTRO_NOT_FOUND");
        return Some(if none { DistroWord::Stopped } else { DistroWord::Unread });
    }
    let rows: Vec<Vec<&str>> = ran
        .stdout
        .lines()
        .map(|line| line.trim().trim_start_matches(['\u{feff}', '*']).split_whitespace().collect::<Vec<_>>())
        .filter(|words| !words.is_empty())
        .collect();
    let whole = |words: &[&str]| words.len() >= 3 && matches!(words[words.len() - 1], "1" | "2");
    match rows.iter().find(|words| words[0] == distro) {
        Some(words) if whole(words) => match words[1].to_lowercase().as_str() {
            "running" => Some(DistroWord::Running),
            "stopped" => Some(DistroWord::Stopped),
            "installing" | "uninstalling" | "converting" => Some(DistroWord::Unread),
            _ => None,
        },
        Some(_) => Some(DistroWord::Unread),
        // Gone from a list that came whole: nothing of it runs.
        None => Some(if rows.last().is_some_and(|words| whole(words)) { DistroWord::Stopped } else { DistroWord::Unread }),
    }
}

/// The same from `wsl --list --running --quiet`: names only, in every language. With none
/// running WSL fails with a sentence; a real error carries its code.
fn running_word(distro: &str, list: &VmResult<Ran>) -> DistroWord {
    let Ok(ran) = list else { return DistroWord::Unread };
    if ran.stdout.lines().any(|line| line.trim().trim_matches('\u{feff}') == distro) {
        return DistroWord::Running;
    }
    let said = format!("{}{}", ran.stdout, ran.stderr).to_lowercase();
    if said.trim().is_empty() || (!ran.ok && (said.contains("wsl/") || said.contains("0x8"))) {
        DistroWord::Unread
    } else {
        DistroWord::Stopped
    }
}

/// The state of Ducky's machine `name` from what `probes` found. No I/O.
pub fn state_from(os: Os, name: &str, probes: &Probes) -> MachineState {
    match os {
        Os::Windows => match probes.wsl {
            Some(Wsl::Missing) | None => cannot(
                "WSL 2 is not installed on this PC",
                "Open PowerShell as administrator, run `wsl --install --no-distribution`, then restart the PC.",
            ),
            Some(Wsl::VirtualizationOff) => match &probes.no_vm {
                Some((reason, fix)) => cannot(reason.clone(), fix.clone()),
                None => cannot(
                    "virtualization is turned off on this PC",
                    "Turn on virtualization (Intel VT-x or AMD-V/SVM) in the PC's BIOS/UEFI settings, then restart the PC.",
                ),
            },
            Some(Wsl::NoAnswer) => MachineState::Unknown,
            Some(Wsl::Ready) => machine_state(os, name, probes),
        },
        // Lima with QEMU needs KVM and the PC's QEMU; without them nothing offers a set-up and
        // no job starts. Never the PC's own Podman instead.
        Os::Linux => {
            use super::kvm::{self, Kvm};
            match probes.kvm {
                None | Some(Kvm::Missing) => cannot(kvm::KVM_MISSING, kvm::KVM_MISSING_FIX),
                Some(Kvm::NoAccess) => cannot(kvm::KVM_NO_ACCESS, kvm::KVM_NO_ACCESS_FIX),
                Some(Kvm::Ready) if !probes.qemu_missing.is_empty() => cannot(kvm::qemu_reason(&probes.qemu_missing), kvm::install_qemu_fix(probes.distro.as_deref(), probes.arm)),
                Some(Kvm::Ready) => machine_state(os, name, probes),
            }
        }
        Os::MacOs => match probes.macos_major {
            Some(major) if major < 13 => cannot(
                format!("macOS {major} is too old for the sandbox VM"),
                "Update to macOS 13 (Ventura) or newer.",
            ),
            _ => machine_state(os, name, probes),
        },
    }
}

fn machine_state(os: Os, name: &str, probes: &Probes) -> MachineState {
    if !probes.tool {
        return MachineState::NotSetUp;
    }
    // No list is not a list without the machine: that one would set it up again.
    let Some(all) = probes.machines.as_deref().and_then(|j| listed(os, j)) else {
        return MachineState::Unknown;
    };
    let Some(ours) = all.iter().find(|m| m.name == name) else {
        return MachineState::NotSetUp;
    };
    // Full identity before reuse: same name and the kind Ducky makes.
    let want = if os.lima() { "lima" } else { "wsl" };
    if ours.kind.as_deref().is_some_and(|k| !k.eq_ignore_ascii_case(want)) {
        let rm = if os.lima() { format!("limactl delete {name}") } else { format!("podman machine rm {name}") };
        return cannot(format!("a machine named {name} exists but is not Ducky's"), format!("Remove it ({rm}), then try again."));
    }
    match ours.running {
        Some(true) if probes.info_ok => MachineState::Ready,
        Some(true) if probes.info_refused => MachineState::EngineDown,
        Some(false) if os.lima() => MachineState::Stopped,
        Some(false) => match probes.distro_word {
            Some(DistroWord::Stopped) => MachineState::Stopped,
            // WSL runs it, Podman doesn't see its services.
            Some(DistroWord::Running) => MachineState::EngineDown,
            Some(DistroWord::Unread) | None => MachineState::Unknown,
        },
        Some(true) | None => MachineState::Unknown,
    }
}

// ---------------------------------------------------------------- running commands

/// Ends the child (and stops waiting for it) when dropped: no engine command outlives
/// its caller.
struct KillOnDrop(Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ran {
    pub ok: bool,
    pub stdout: String,
    pub stderr: String,
}

fn text_of(bytes: &[u8]) -> String {
    // `wsl.exe` writes UTF-16LE.
    if bytes.len() >= 2 && bytes.iter().skip(1).step_by(2).filter(|b| **b == 0).count() * 2 >= bytes.len() / 2 {
        let units: Vec<u16> = bytes.as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes(*c)).collect();
        return String::from_utf16_lossy(&units).replace('\u{feff}', "");
    }
    String::from_utf8_lossy(bytes).into_owned()
}

/// Run `cmd` with a time limit; past it the program is killed.
pub fn run_limited(cmd: Command, limit: Duration) -> VmResult<Ran> {
    run_with_code(cmd, limit).map(|(ran, _)| ran)
}

/// [`run_limited`], with the exit code (None: it was ended from outside).
pub fn run_with_code(mut cmd: Command, limit: Duration) -> VmResult<(Ran, Option<i32>)> {
    no_window(&mut cmd).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let program = cmd.get_program().to_string_lossy().into_owned();
    let child = cmd
        .spawn()
        .map_err(|e| VmError::Refused { reason: format!("{program} did not start: {e}"), fix: "Try again; if it keeps failing, reinstall the sandbox VM.".into() })?;
    let mut child = KillOnDrop(child);
    let drain = Drained::read;
    let out = drain(child.0.stdout.take().map(|p| Box::new(p) as Box<dyn Read + Send>));
    let err = drain(child.0.stderr.take().map(|p| Box::new(p) as Box<dyn Read + Send>));
    let started = Instant::now();
    let status = loop {
        match child.0.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if started.elapsed() >= limit => return Err(VmError::TimedOut { after: limit }),
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(e) => return Err(VmError::Refused { reason: format!("{program}: {e}"), fix: "Try again.".into() }),
        }
    };
    // The program ended, but a process it left behind can hold its pipes open for good (`limactl`
    // runs ssh with ControlPersist: a new ssh master keeps stderr). The pipes get the rest of
    // the limit, then what they said so far is the answer: a call never outlives its limit.
    let rest = limit.saturating_sub(started.elapsed()).max(WAIT_SLICE);
    let stdout = text_of(&out.within(rest));
    let stderr = text_of(&err.within(rest));
    Ok((Ran { ok: status.success(), stdout, stderr }, status.code()))
}

/// One pipe read on its own thread, chunk by chunk, so a reader still blocked gives up what it has.
struct Drained {
    said: Arc<Mutex<Vec<u8>>>,
    ended: std::sync::mpsc::Receiver<()>,
}

impl Drained {
    fn read(pipe: Option<Box<dyn Read + Send>>) -> Drained {
        let said = Arc::new(Mutex::new(Vec::new()));
        let (tell, ended) = std::sync::mpsc::channel();
        let into = Arc::clone(&said);
        std::thread::spawn(move || {
            if let Some(mut pipe) = pipe {
                let mut chunk = [0u8; 8192];
                while let Ok(n @ 1..) = pipe.read(&mut chunk) {
                    into.lock().unwrap_or_else(|p| p.into_inner()).extend_from_slice(&chunk[..n]);
                }
            }
            let _ = tell.send(());
        });
        Drained { said, ended }
    }

    /// Everything once the pipe closed, or what came within `wait`.
    fn within(&self, wait: Duration) -> Vec<u8> {
        let _ = self.ended.recv_timeout(wait);
        self.said.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }
}

// ---------------------------------------------------------------- driver

/// The side effects the engine needs. `PodmanDriver` runs the real commands; tests fake it.
pub trait Driver: Send + Sync {
    fn probe(&self) -> Probes;
    /// `progress` names the step it is on ('downloading Podman', 'making the machine'...).
    fn set_up(&self, progress: &dyn Fn(&str)) -> VmResult<()>;
    fn start(&self) -> VmResult<()>;
    fn stop(&self) -> VmResult<()>;
    /// `podman ps --format json`: the running containers.
    fn containers(&self) -> VmResult<String>;
    /// False where there is no machine to stop or wake (test engines); every real OS has one.
    fn has_machine(&self) -> bool {
        true
    }
    /// Asked before a machine that is off is started or made: does the PC have room for it?
    fn room(&self) -> VmResult<()> {
        Ok(())
    }
    /// Ducky's Podman or Lima folder exists. A file check: never runs a program.
    fn set_up_before(&self) -> bool;
    /// A running machine shows this Ducky's sandboxes folder at `/ducky/data`. False sends it
    /// through [`Driver::start`] once, which mounts it: a machine another Ducky process started
    /// (its own data root) read Ready, and every run here failed `statfs /ducky/data/<sandbox>`.
    fn mounted_here(&self) -> bool {
        true
    }
    /// The machine is about to stop: keep which saved-data volumes it holds ([`super::at_stop`]),
    /// for a removal that finds it stopped. Can't list them: nothing is kept.
    fn note_volumes(&self) {}
    /// The machine runs or is about to: what [`Driver::note_volumes`] kept counts no more.
    fn forget_volumes(&self) {}
    /// This process uses the machine (it asked for it ready).
    fn note_user(&self) {}
    /// This process stopped the machine, so it uses it no more. A share kept past the stop held
    /// the machine up for good once another Ducky process started it.
    fn let_go(&self) {}
    /// Another Ducky process uses the machine too (the live tests' backends, a backend that is
    /// taking over from one that is quitting): the idle and shutdown stops leave it up, since
    /// a stop ends every box and stack in it.
    fn others_use(&self) -> bool {
        false
    }
    /// Another process is bringing the machine up (its bring-up runs, not just its look under
    /// the start lock): a Ready read is not ready for work yet, since its folder may not be
    /// mounted again.
    fn bringing_up_elsewhere(&self) -> bool {
        false
    }
    /// The pinned engine client and the machine as `upgrade::switch` drives it; None where
    /// there is no client outside the machine (Linux, macOS) or the pin is not unpacked yet.
    fn upgrade_target(&self) -> Option<Upgrade<'_>> {
        None
    }
    /// The machine moved to `record.current`: use that client from now on.
    fn switched(&self, _record: &upgrade::Record) {}
}

/// What [`Driver::upgrade_target`] hands `upgrade::switch`.
pub struct Upgrade<'a> {
    pub pinned: upgrade::Client,
    /// `upgrade::record_path(app data)`.
    pub record: PathBuf,
    pub machine: Box<dyn upgrade::Machine + 'a>,
}

/// Whether each of these `ducky-vol-*` volumes has a verified recovery copy.
pub type RecoveryCheck = fn(&[String]) -> bool;
static RECOVERY_CHECK: OnceLock<RecoveryCheck> = OnceLock::new();

/// Connects the check that saved sandbox data has a verified recovery copy (`backup::recovery_copies`).
pub fn connect_recovery_check(check: RecoveryCheck) -> bool {
    RECOVERY_CHECK.set(check).is_ok()
}

/// May an engine update go? With no `ducky-vol-*` volume there is nothing to risk; else the
/// connected check decides. Volumes nobody could list, or no check, make the update wait.
pub fn recovery_ok(check: Option<RecoveryCheck>, ducky_volumes: impl FnOnce() -> Option<Vec<String>>) -> bool {
    match ducky_volumes() {
        None => false,
        Some(names) => names.is_empty() || check.is_some_and(|check| check(&names)),
    }
}

/// Running containers of any kind (boxes too) in a `podman ps --format json` answer.
pub fn running_containers(ps_json: &str) -> usize {
    let Ok(Value::Array(list)) = serde_json::from_str::<Value>(ps_json.trim()) else {
        return 0;
    };
    list.iter().filter(|c| c["State"].as_str().is_none_or(|s| s.eq_ignore_ascii_case("running"))).count()
}

/// The `ducky-vol-*` volumes of a `podman volume ls --format json` answer; None when it can't be read.
pub fn ducky_volumes(ls_json: &str) -> Option<Vec<String>> {
    let list: Vec<Value> = match ls_json.trim() {
        "" => Vec::new(),
        text => serde_json::from_str(text).ok()?,
    };
    Some(list.iter().filter_map(|v| v["Name"].as_str()).filter(|n| n.starts_with("ducky-vol-")).map(String::from).collect())
}

/// Running containers in a `podman ps --format json` answer that are not idle boxes. A box
/// (`sleep infinity`, label `ducky.box` or a `ducky-box` name, as `rows::parse_ps`) waits
/// for work and never counts as use; a stack, cluster or image run does.
pub fn working_containers(ps_json: &str) -> usize {
    working(ps_json).len()
}

fn working(ps_json: &str) -> Vec<Value> {
    let Ok(Value::Array(list)) = serde_json::from_str::<Value>(ps_json.trim()) else {
        return Vec::new();
    };
    list.into_iter()
        .filter(|c| c["State"].as_str().is_none_or(|s| s.eq_ignore_ascii_case("running")))
        .filter(|c| !is_box(c))
        .collect()
}

/// A chat's idle box (`guest::run_args`): named `ducky-<chat>`, made from the `ducky-box:<hash>`
/// image (its `ducky.image` label), newer ones labelled `ducky.box`. Only the first and last
/// were checked, so a real box counted as work and the VM never went idle (S9
/// `review_a_vm_left_running_stops`: the held row was `ducky-<chat>`, image `ducky-box:d664…`).
/// The box image carries `ducky.box` too, and every container made from it (or from an image
/// built on it) inherits the label: one started as a run, a stack or a saved container is work.
fn is_box(c: &Value) -> bool {
    let label = |key: &str| c["Labels"][key].as_str().unwrap_or_default();
    if [RUN_LABEL, "com.docker.compose.project", "ducky.container"].iter().any(|key| !label(key).is_empty()) {
        return false;
    }
    !label("ducky.box").is_empty()
        || is_box_repo(label(super::guest::IMAGE_LABEL))
        || c["Names"].as_array().into_iter().flatten().any(|n| n.as_str().is_some_and(|n| n == super::image::REPO || n.starts_with("ducky-box-")))
}

/// `name` is an image of Ducky's own box repo, exactly: `ducky-box:<tag>`, as Podman lists it
/// too (`localhost/ducky-box:<tag>`). `me/my-ducky-box` and `ducky-boxer` are a person's.
pub fn is_box_repo(name: &str) -> bool {
    let bare = name.strip_prefix("localhost/").unwrap_or(name);
    bare.split([':', '@']).next() == Some(super::image::REPO)
}

/// When this run of Ducky first reached for the VM (unix seconds). A container started
/// before it was started by an earlier run, so no live owner in this run holds it.
pub fn born() -> u64 {
    static BORN: OnceLock<u64> = OnceLock::new();
    *BORN.get_or_init(|| std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs()))
}

/// Container ids of an earlier run that a chat of this run took back (Recovery's adopt).
static ADOPTED: Mutex<Option<HashSet<String>>> = Mutex::new(None);

/// Count these containers as this run's own from now on: they keep the machine up.
pub fn adopt(ids: &[String]) {
    ADOPTED.lock().unwrap_or_else(|p| p.into_inner()).get_or_insert_with(HashSet::new).extend(ids.iter().cloned());
}

/// The [`working_containers`] that keep the machine up past its idle time: started by this
/// run (`StartedAt` at or after `born`) or adopted by it. One an earlier run left behind (it
/// was killed, or closed over a running machine) has no live owner and does not: the idle
/// stop ends it with the machine. A row with no start time counts (unknown is not orphaned).
// ponytail: compares the machine's clock with the PC's; a machine clock running behind could
// take a container started right after `born` for an older one. Label containers with the
// run's id if that ever shows.
pub fn holding_containers(ps_json: &str, born: u64, adopted: &HashSet<String>) -> usize {
    held_by(ps_json, born, run_id(), adopted).len()
}

/// The label an image run carries with [`run_id`]: whose run started it.
pub const RUN_LABEL: &str = "ducky.run";

/// This process's run of Ducky (pid and first-use time): unique per backend process, so a
/// container labelled with another id was started by a backend that is gone. `born` can't
/// tell that in a process that reached for the VM before the other backend started its
/// container (S9 `review_a_vm_left_running_stops`: walls_live's own long-lived process).
pub fn run_id() -> &'static str {
    static ID: OnceLock<String> = OnceLock::new();
    ID.get_or_init(|| {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        format!("{}-{nanos:x}", std::process::id())
    })
}

/// Each running container that keeps the machine up, with why (name, reason). Adopted ones
/// hold; one labelled [`RUN_LABEL`] holds only when it is this run's; an unlabelled one goes
/// by its start time, and an unreadable start time holds (unknown is not orphaned).
pub fn held_by(ps_json: &str, born: u64, run: &str, adopted: &HashSet<String>) -> Vec<(String, &'static str)> {
    working(ps_json)
        .iter()
        .filter_map(|c| {
            let name = c["Names"].as_array().and_then(|n| n.first()).and_then(Value::as_str).unwrap_or("?").to_string();
            let why = if c["Id"].as_str().is_some_and(|id| adopted.contains(id)) {
                "adopted by a chat of this run"
            } else if let Some(owner) = c["Labels"][RUN_LABEL].as_str() {
                if owner != run {
                    return None; // another backend's run, and that backend is gone
                }
                "started by this run"
            } else {
                match started_at(&c["StartedAt"]).unwrap_or(0) {
                    0 => "its start time is unknown",
                    started if started >= born => "started after this run reached for the VM",
                    _ => return None,
                }
            };
            Some((name, why))
        })
        .collect()
}

/// A container's `StartedAt` in unix seconds, as Podman writes it: a number (seconds, or
/// nanoseconds), a number in a string, or a date (`2026-12-17T10:00:00.5Z`, `+01:00`, or Go's
/// `2026-12-17 10:00:00.5 +0000 UTC`). None when it can't be read: the caller keeps it held.
pub fn started_at(v: &Value) -> Option<u64> {
    const NANOS: u64 = 100_000_000_000; // above this a "seconds" value is nanoseconds
    let secs = |n: u64| if n > NANOS { n / 1_000_000_000 } else { n };
    if let Some(n) = v.as_u64() {
        return Some(secs(n));
    }
    let text = v.as_str()?.trim();
    if let Ok(n) = text.parse::<u64>() {
        return Some(secs(n));
    }
    date_secs(text)
}

/// `YYYY-MM-DD[T ]hh:mm:ss[.frac][Z|±hh:mm|±hhmm][ UTC]` to unix seconds.
fn date_secs(text: &str) -> Option<u64> {
    let num = |s: &str| s.parse::<i64>().ok();
    let (date, rest) = (text.get(..10)?, text.get(11..)?);
    if !matches!(text.as_bytes().get(10), Some(b'T' | b' ')) {
        return None;
    }
    let mut d = date.split('-');
    let (y, m, day) = (num(d.next()?)?, num(d.next()?)?, num(d.next()?)?);
    let (h, min, s) = (num(rest.get(..2)?)?, num(rest.get(3..5)?)?, num(rest.get(6..8)?)?);
    // After the seconds: an optional fraction, then the zone.
    let zone = rest[8..].trim_start_matches(|c: char| c == '.' || c.is_ascii_digit()).trim().trim_end_matches("UTC").trim();
    let offset = match zone {
        "" | "Z" => 0,
        z => {
            let sign = match z.as_bytes()[0] {
                b'+' => 1,
                b'-' => -1,
                _ => return None,
            };
            let digits: String = z[1..].chars().filter(char::is_ascii_digit).collect();
            (num(digits.get(..2)?)? * 3600 + num(digits.get(2..4)?)? * 60) * sign
        }
    };
    // Days from 1970-01-01 (Howard Hinnant's days_from_civil).
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    u64::try_from(days * 86_400 + h * 3600 + min * 60 + s - offset).ok()
}

/// Sets the machine up when it is missing and leaves it running (S6.3 macOS registers its
/// own; Windows uses `windows::ensure_ready` without one). The last argument reports the
/// step it is on.
pub type SetUpHook = Box<dyn Fn(Os, &Paths, &str, &dyn Fn(&str)) -> VmResult<()> + Send + Sync>;
static SET_UP_HOOK: OnceLock<SetUpHook> = OnceLock::new();

/// Replace the built-in setup (download, image, provisioning). First registration wins.
pub fn set_set_up_hook(hook: SetUpHook) -> bool {
    SET_UP_HOOK.set(hook).is_ok()
}

/// Run `work` to its end on its own small runtime, for at most `limit`. For plain threads
/// (no runtime entered): the timer is made INSIDE the runtime. Made outside, as an argument
/// to `block_on`, it panics with "there is no reactor running".
pub(super) fn block_limited<T>(limit: Duration, work: impl std::future::Future<Output = T>) -> VmResult<T> {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(|e| VmError::Refused {
        reason: format!("no runtime for the VM: {e}"),
        fix: "Try again; if it keeps failing, restart the PC.".into(),
    })?;
    rt.block_on(async { tokio::time::timeout(limit, work).await }).map_err(|_| VmError::TimedOut { after: limit })
}

pub struct PodmanDriver {
    pub which: Machine,
    pub os: Os,
    pub paths: Paths,
    pub machine: String,
}

impl PodmanDriver {
    pub fn new(os: Os, paths: Paths) -> PodmanDriver {
        PodmanDriver { which: Machine::Shared, os, machine: machine_for(os, &paths), paths }
    }

    pub fn for_this_ducky() -> PodmanDriver {
        PodmanDriver::new(Os::current(), Paths::this_ducky())
    }

    pub fn for_machine(which: &Machine) -> PodmanDriver {
        PodmanDriver { which: which.clone(), ..PodmanDriver::new(Os::current(), Paths::of(which)) }
    }

    fn here(&self) -> Arc<Here> {
        here(self.bring_up_dir())
    }

    /// [`may_start`] for this machine. A change of the shared machine's disk is nothing to a
    /// chat's own one; a drive that is away or a move of the data folder is.
    fn may_start(&self) -> VmResult<()> {
        match self.which {
            Machine::Shared => may_start(),
            Machine::Own(_) => start_gate(place::missing(), place::moving(), || Ok(())),
        }
    }

    /// The engine client folders every other machine of this Ducky runs on: they share the tools
    /// folder, so this one's update never removes them.
    fn clients_of_others(&self) -> Vec<PathBuf> {
        let base = MachineOptions::this_ducky().data_dir;
        let roots = kept_machines().into_iter().map(|machine| machine.root(&base)).filter(|root| *root != self.paths.app_data);
        roots
            .filter_map(|root| upgrade::read_record(&upgrade::record_path(&root)))
            .flat_map(|record| std::iter::once(record.current.dir).chain(record.rollback.map(|client| client.dir)))
            .collect()
    }

    /// `podman.exe` of one unpacked client folder (`<tools>/podman-<version>`).
    fn client_exe(client: &upgrade::Client) -> PathBuf {
        client.dir.join("usr").join("bin").join("podman.exe")
    }

    /// `machine_env` for `client`: the moved profile with that client's folder on PATH.
    fn client_cmd(&self, client: &upgrade::Client) -> EngineCmd {
        let program = Self::client_exe(client);
        let bin = program.parent().map(Path::to_path_buf).unwrap_or_default();
        EngineCmd { env: super::windows::machine_env(&windows_data(&self.paths), &bin), program, first_args: Vec::new() }
    }

    /// `windows::ensure_ready`: the zip, the machine (made once, started when stopped), the
    /// one-folder mount, the host block, bridges and engine repair. Run on its own small
    /// runtime: the driver is called from plain threads.
    fn windows_ready(&self) -> VmResult<()> {
        let refused = |reason: String| VmError::Refused { reason, fix: "Try again; if it keeps failing, restart the PC.".into() };
        // A removal outside this process took the name file: set up the machine this engine looks for.
        super::windows::keep_name(&windows_data(&self.paths), &self.machine);
        let answer = block_limited(SETUP_LIMIT, super::windows::at(self.paths.options(), super::windows::ensure_ready()))?;
        // The VM status shows Windows' safety flags (drives hidden, host blocked, bridges), ready or not.
        super::record_safety_of(&self.which, &answer);
        save_bring_up(&self.bring_up_dir(), &answer);
        match answer["ok"] == true {
            true => Ok(()),
            false => Err(refused(answer["error"].as_str().unwrap_or("Ducky's Podman machine did not come up").to_string())),
        }
    }

    /// `macos::setup_lima`: Lima downloaded first (pinned, hash-checked), then the machine
    /// made from Ducky's own template (one mount: the sandboxes folder) and the host block.
    /// On Linux the probe's KVM and QEMU check runs first: a PC that can't run the VM is told
    /// so with its fix, and nothing is downloaded or made.
    fn lima_ready(&self) -> VmResult<()> {
        if self.os == Os::Linux {
            if let MachineState::Cannot { reason, fix } = state_from(self.os, &self.machine, &self.probe()) {
                return Err(VmError::Refused { reason, fix });
            }
        }
        let refused = |reason: String| VmError::Refused { reason, fix: "Try again; if it keeps failing, restart the computer.".into() };
        let answer = block_limited(patience(LIMA_SETUP_LIMIT), super::macos::setup_lima(&self.machine))?;
        super::record_safety_of(&self.which, &answer);
        save_bring_up(&self.bring_up_dir(), &answer);
        match answer["ok"] == true {
            true => Ok(()),
            false => Err(refused(answer["error"].as_str().unwrap_or("Ducky's Lima machine did not come up").to_string())),
        }
    }

    /// Where this machine's bring-up lock and last answer live: this Ducky's own data, so two
    /// installs (two machines) never wait on each other.
    pub(super) fn bring_up_dir(&self) -> PathBuf {
        self.paths.app_data.join("vm").join(format!("bring-up-{}", self.machine))
    }

    /// `/ducky/data` shows this Ducky's sandboxes folder inside rootless Podman (Windows: the
    /// folder's mount marker). Lima mounts its one folder from the machine's own template.
    fn folder_shown(&self) -> bool {
        if self.os != Os::Windows {
            return true;
        }
        // `windows::mount_data` writes this marker into the folder before mounting it, so the
        // machine sees it only when `/ducky/data` is this folder.
        let Some(marker) = super::super::wsl::mount_marker(&super::super::paths::root()) else { return true };
        let Some(name) = marker.file_name().map(|n| n.to_string_lossy().into_owned()) else { return true };
        let inside = format!("{}/{name}", super::paths::MACHINE_ROOT);
        marker.is_file() && self.run_tool(&["machine", "ssh", self.machine.as_str(), "podman", "unshare", "test", "-e", inside.as_str()], CALL_LIMIT).is_ok_and(|ran| ran.ok)
    }

    /// Up for this Ducky: ready and its folder shown. Then the last bring-up's safety flags
    /// (another process's, saved beside the lock) are this process's too.
    fn up_here(&self) -> bool {
        let up = state_from(self.os, &self.machine, &self.probe()) == MachineState::Ready && self.folder_shown();
        if up {
            if let Some(answer) = saved_bring_up(&self.bring_up_dir()) {
                super::record_safety_of(&self.which, &answer);
            }
        }
        up
    }

    fn run_tool<S: AsRef<str>>(&self, args: &[S], limit: Duration) -> VmResult<Ran> {
        // Only set-up downloads Lima: every other call looks, and says so when it is not there.
        if self.os.lima() && !self.paths.limactl().is_file() {
            return Err(VmError::Refused { reason: super::macos::NOT_SET_UP.into(), fix: "Set the VM up from the sandbox tab.".into() });
        }
        run_limited(machine_tool(self.os, &self.paths).command(args), limit)
    }

    fn must(&self, what: &str, ran: VmResult<Ran>) -> VmResult<()> {
        match ran? {
            Ran { ok: true, .. } => Ok(()),
            Ran { stderr, stdout, .. } => {
                let said = if stderr.trim().is_empty() { stdout } else { stderr };
                Err(VmError::Refused {
                    reason: format!("{what} failed: {}", said.trim()),
                    fix: "Try again; if it keeps failing, restart the PC.".into(),
                })
            }
        }
    }

    fn wsl(&self) -> Wsl {
        let ask = |limit| {
            let mut cmd = Command::new("wsl.exe");
            no_window(&mut cmd).arg("--status");
            run_with_code(cmd, limit)
        };
        wsl_asked(ask, wsl::wsl_exe().is_file(), wsl::ASK_AGAIN)
    }

    /// WSL's own word on Ducky's distro. Reads lists only: it boots nothing.
    fn distro_word(&self) -> DistroWord {
        let distro = format!("podman-{}", self.machine);
        let ask = |args: &[&str]| {
            let mut cmd = Command::new(super::super::wsl::wsl_exe());
            no_window(&mut cmd).args(args).env("WSL_UTF8", "1");
            run_limited(cmd, CALL_LIMIT)
        };
        distro_word(&distro, &ask(&["--list", "--verbose"])).unwrap_or_else(|| running_word(&distro, &ask(&["--list", "--running", "--quiet"])))
    }

    /// `podman info`: (it answered, it ended with an error).
    fn info(&self) -> (bool, bool) {
        let cmd = podman(self.os, &self.paths, &self.machine).command(&["info", "--format", "json"]);
        run_limited(cmd, CALL_LIMIT).map_or((false, false), |r| (r.ok, !r.ok && !r.stderr.trim().is_empty()))
    }
}

/// [`Here::looking`] covers this process only: a look of another Ducky can still boot the distro right
/// after its stop, and whoever copies or swaps its disk next finds it in use. Ended again until
/// two looks find it off. True: it was back.
fn end_while_back(back: &dyn Fn() -> bool, end: &dyn Fn() -> bool, pause: Duration) -> bool {
    let (mut was, mut off) = (false, 0);
    for _ in 0..10 {
        std::thread::sleep(pause);
        if back() {
            (was, off) = (true, 0);
            end();
        } else {
            off += 1;
            if off == 2 {
                break;
            }
        }
    }
    was
}

impl Driver for PodmanDriver {
    fn probe(&self) -> Probes {
        let mut p = Probes::default();
        let here = self.here();
        match self.os {
            Os::Windows => {
                p.wsl = Some(self.wsl());
                if p.wsl == Some(Wsl::VirtualizationOff) {
                    // The BIOS is only one of four reasons, each with its own fix.
                    p.no_vm = crate::sandbox::check::why_no_vm();
                }
                if p.wsl != Some(Wsl::Ready) {
                    return p;
                }
                p.tool = podman(self.os, &self.paths, &self.machine).program.is_file();
                if !p.tool {
                    return p;
                }
                let _looking = here.looking.read().unwrap_or_else(|p| p.into_inner());
                p.machines = self.run_tool(&["machine", "list", "--format", "json"], CALL_LIMIT).ok().filter(|r| r.ok).map(|r| r.stdout);
            }
            // KVM and QEMU first (files only): without them no Lima call runs.
            Os::Linux => {
                p.arm = super::kvm::arm();
                p.kvm = Some(super::kvm::allowed(super::kvm::kvm(), slow_vm::on()));
                p.qemu_missing = super::kvm::qemu_missing(p.arm, std::env::var_os("PATH").as_deref());
                p.distro = super::kvm::distro();
                if p.kvm != Some(super::kvm::Kvm::Ready) || !p.qemu_missing.is_empty() {
                    return p;
                }
                p.tool = self.paths.limactl().is_file();
                if !p.tool {
                    return p;
                }
                p.machines = self.run_tool(&["list", "--json"], CALL_LIMIT).ok().filter(|r| r.ok).map(|r| r.stdout);
            }
            Os::MacOs => {
                let mut sw = Command::new("sw_vers");
                no_window(&mut sw);
                sw.arg("-productVersion");
                p.macos_major = run_limited(sw, CALL_LIMIT).ok().and_then(|r| r.stdout.trim().split('.').next()?.parse().ok());
                if p.macos_major.is_some_and(|m| m < 13) {
                    return p;
                }
                p.tool = self.paths.limactl().is_file();
                if !p.tool {
                    return p;
                }
                p.machines = self.run_tool(&["list", "--json"], CALL_LIMIT).ok().filter(|r| r.ok).map(|r| r.stdout);
            }
        }
        let running = p.machines.as_deref().and_then(|j| listed(self.os, j)).unwrap_or_default().iter().find(|m| m.name == self.machine).and_then(|m| m.running);
        match running {
            Some(true) => (p.info_ok, p.info_refused) = self.info(),
            Some(false) if self.os == Os::Windows => {
                here.mount_asked.store(false, std::sync::atomic::Ordering::SeqCst);
                p.distro_word = Some(self.distro_word());
            }
            _ => {}
        }
        p
    }

    fn set_up(&self, progress: &dyn Fn(&str)) -> VmResult<()> {
        self.may_start()?;
        self.forget_volumes();
        if let Some(hook) = SET_UP_HOOK.get() {
            return hook(self.os, &self.paths, &self.machine, progress);
        }
        progress("making the machine");
        let bring_up = || match self.os {
            Os::Windows => self.windows_ready(),
            Os::MacOs | Os::Linux => self.lima_ready(),
        };
        one_bring_up(&self.bring_up_dir(), patience(BRING_UP_WAIT), &|| self.up_here(), &bring_up).map(drop)
    }

    fn start(&self) -> VmResult<()> {
        self.may_start()?;
        self.forget_volumes();
        let bring_up = || match self.os {
            // Its start also repairs the mount, host block, bridges and engine.
            Os::Windows => self.windows_ready(),
            Os::MacOs | Os::Linux => {
                let ran = self.run_tool(&super::macos::start_args(&self.machine, None), patience(LIMA_START_LIMIT));
                self.must("limactl start", ran)
            }
        };
        one_bring_up(&self.bring_up_dir(), patience(BRING_UP_WAIT), &|| self.up_here(), &bring_up).map(drop)
    }

    fn stop(&self) -> VmResult<()> {
        match self.os {
            Os::Windows => {
                let here = self.here();
                let _alone = here.looking.write().unwrap_or_else(|p| p.into_inner());
                here.mount_asked.store(false, std::sync::atomic::Ordering::SeqCst);
                // Meant to stop: nothing noted before it comes back by itself.
                super::windows::at_once(self.paths.options(), super::windows::forget_stopped);
                let ran = self.run_tool(&["machine", "stop", &self.machine], CALL_LIMIT);
                // Ducky's own distro, never another one or all of WSL.
                let end = || {
                    let mut wsl = Command::new("wsl.exe");
                    no_window(&mut wsl).args(own_distro_end_args(&self.machine));
                    run_limited(wsl, CALL_LIMIT).is_ok_and(|ran| ran.ok)
                };
                // A stop that hung or failed leaves WSL holding the machine's disk.
                self.must("podman machine stop", ran).or_else(|error| if end() { Ok(()) } else { Err(error) })?;
                // One that another Ducky starts for its own work stays up.
                let back = || !self.bringing_up_elsewhere() && self.distro_word() == DistroWord::Running;
                if end_while_back(&back, &end, Duration::from_secs(1)) {
                    eprintln!("sandbox_vm: pid {} the VM was up again right after its stop and was stopped once more", std::process::id());
                }
                Ok(())
            }
            Os::MacOs | Os::Linux => {
                let ran = self.run_tool(&["stop", &self.machine], CALL_LIMIT);
                // A half-started instance (its SSH never came up) won't stop politely.
                self.must("limactl stop", ran).or_else(|_| {
                    let ran = self.run_tool(&["stop", "--force", &self.machine], CALL_LIMIT);
                    self.must("limactl stop --force", ran)
                })
            }
        }
    }

    // ponytail: asked once until the machine is seen off; a later remount by another process
    // isn't noticed. A false sends one start (`windows_ready` mounts this folder and keeps a
    // machine on that another program booted), never a start per job.
    fn mounted_here(&self) -> bool {
        if self.os != Os::Windows || self.here().mount_asked.swap(true, std::sync::atomic::Ordering::SeqCst) {
            return true;
        }
        // Asked under the engine's own lock: never waits here. Several processes that each
        // find another folder mounted meet at the start's machine-wide lock (`one_bring_up`),
        // where all but the first find it mounted and do nothing.
        let shown = self.folder_shown();
        if !shown {
            tracing::info!(target: "sandbox_vm", pid = std::process::id(), folder = %super::super::paths::root().display(), machine = %self.machine, "the VM shows another sandboxes folder at /ducky/data: one start mounts this one");
        }
        shown
    }

    fn note_volumes(&self) {
        let listed = run_limited(podman(self.os, &self.paths, &self.machine).command(&["volume", "ls", "--format", "json"]), NOTE_LIMIT);
        let held = listed.ok().filter(|ran| ran.ok).and_then(|ran| super::super::volumes::engine_volumes(&ran.stdout).ok());
        let names = held.map(|held| held.into_iter().map(|volume| volume.name).collect::<Vec<_>>());
        if !names.is_some_and(|names| super::at_stop::write(&self.paths.app_data, &self.machine, &names).is_ok()) {
            self.forget_volumes();
        }
    }

    fn forget_volumes(&self) {
        super::at_stop::forget(&self.paths.app_data, &self.machine);
    }

    fn note_user(&self) {
        note_user_in(&self.here().user, &self.bring_up_dir());
    }

    fn let_go(&self) {
        drop(self.here().user.lock().unwrap_or_else(|p| p.into_inner()).take());
    }

    fn others_use(&self) -> bool {
        others_use_in(&self.here().user, &self.bring_up_dir())
    }

    fn bringing_up_elsewhere(&self) -> bool {
        bring_up_running(&self.bring_up_dir())
    }

    fn containers(&self) -> VmResult<String> {
        let cmd = podman(self.os, &self.paths, &self.machine).command(&["ps", "--format", "json"]);
        match run_limited(cmd, CALL_LIMIT)? {
            Ran { ok: true, stdout, .. } => Ok(stdout),
            Ran { stderr, .. } => Err(VmError::Refused { reason: format!("podman ps failed: {}", stderr.trim()), fix: "Try again.".into() }),
        }
    }

    fn upgrade_target(&self) -> Option<Upgrade<'_>> {
        // Only Windows runs a client outside the machine.
        if self.os != Os::Windows {
            return None;
        }
        use super::super::runtimes;
        let picked = runtimes::select_in(runtimes::manifests(), "podman", runtimes::Target::current(), &self.paths.tools_root).ok()?;
        // A pin not unpacked yet is fetched by `windows::ensure_ready`; nothing to move to.
        let runtimes::Selection::Installed(spec, folder) = picked else { return None };
        Some(Upgrade {
            pinned: upgrade::Client { version: spec.version.to_string(), dir: folder },
            record: upgrade::record_path(&self.paths.app_data),
            machine: Box::new(WinMachine { driver: self }),
        })
    }

    #[allow(clippy::disallowed_methods)] // one small file
    fn switched(&self, record: &upgrade::Record) {
        // The program lookup reads `podman-exe`: point it at the new client.
        let exe = Self::client_exe(&record.current);
        let _ = std::fs::write(windows_data(&self.paths).join("podman-exe"), exe.to_string_lossy().as_bytes());
        // `switch` only moved after recovery was verified.
        upgrade::remove_old(&self.paths.tools_root, "podman", record, &self.clients_of_others(), true);
    }

    /// The shared machine is what every sandbox needs: only one more is refused.
    fn room(&self) -> VmResult<()> {
        if self.which == Machine::Shared {
            return Ok(());
        }
        let free_mb = crate::proc::memory().1 / (1024 * 1024);
        super::budget::room_for_one_more(free_mb).map_err(|reason| VmError::Refused { reason, fix: "Close a program or stop another machine, then try again.".into() })
    }

    fn set_up_before(&self) -> bool {
        match self.os {
            // `windows.rs`'s marker that its machine was made: a stat, no process.
            Os::Windows => super::windows::at_once(self.paths.options(), super::windows::machine_exists),
            Os::MacOs | Os::Linux => self.paths.lima_home.join(&self.machine).is_dir(),
        }
    }
}

/// `wsl.exe` arguments that end Ducky's own machine distro (`podman-<machine>`, as Podman
/// names it): only that distro, never another one or all of WSL.
pub fn own_distro_end_args(machine: &str) -> [String; 2] {
    ["--terminate".into(), format!("podman-{machine}")]
}

/// Ducky's Windows machine as `upgrade::switch` drives it.
struct WinMachine<'a> {
    driver: &'a PodmanDriver,
}

impl upgrade::Machine for WinMachine<'_> {
    /// A box, stack, build or saved container runs.
    fn busy(&self) -> bool {
        match self.driver.containers() {
            Ok(ps) => running_containers(&ps) > 0,
            // No answer in time: something may run, so the update waits.
            Err(error) => matches!(error, VmError::TimedOut { .. }),
        }
    }

    fn recovery_verified(&self) -> bool {
        recovery_ok(RECOVERY_CHECK.get().copied(), || {
            let cmd = podman(self.driver.os, &self.driver.paths, &self.driver.machine).command(&["volume", "ls", "--format", "json"]);
            // Can't ask (machine stopped): not known, so the update waits.
            run_limited(cmd, CALL_LIMIT).ok().filter(|r| r.ok).and_then(|r| ducky_volumes(&r.stdout))
        })
    }

    fn stop(&mut self) -> Result<(), String> {
        // A machine that could not be started again is not stopped for an update.
        self.driver.may_start().map_err(|e| e.to_string())?;
        match self.driver.stop() {
            Ok(()) => Ok(()),
            // Already stopped counts as stopped; a machine that doesn't say so may still run.
            Err(_) if matches!(state_from(self.driver.os, &self.driver.machine, &self.driver.probe()), MachineState::Stopped | MachineState::NotSetUp) => Ok(()),
            Err(e) => Err(e.to_string()),
        }
    }

    fn start_with(&mut self, client: &upgrade::Client) -> Result<(), String> {
        self.driver.may_start().map_err(|e| e.to_string())?;
        self.driver.forget_volumes();
        let args = super::windows::start_args(&self.driver.machine);
        let _held = super::docker_name::held_for(&args);
        match run_limited(self.driver.client_cmd(client).command(&args), START_LIMIT) {
            Ok(Ran { ok: true, .. }) => Ok(()),
            Ok(Ran { stderr, stdout, .. }) => Err(if stderr.trim().is_empty() { stdout } else { stderr }.trim().to_string()),
            Err(e) => Err(e.to_string()),
        }
    }

    fn info_ok(&mut self, client: &upgrade::Client) -> bool {
        let mut cmd = self.driver.client_cmd(client);
        cmd.env.push(("CONTAINER_CONNECTION".into(), self.driver.machine.clone()));
        run_limited(cmd.command(&["info", "--format", "json"]), CALL_LIMIT).is_ok_and(|r| r.ok)
    }
}

// ---------------------------------------------------------------- the engine

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Job {
    Checking,
    SettingUp,
    Starting,
    Stopping,
}

impl Job {
    fn says(self) -> &'static str {
        match self {
            Job::Checking => CHECKING,
            Job::SettingUp => SETTING_UP,
            Job::Starting => STARTING,
            Job::Stopping => STOPPING,
        }
    }
}

struct Work {
    job: Option<Job>,
    /// Bumped each time a job ends; waiters watch it.
    round: u64,
    /// How the last job ended.
    last: VmResult<()>,
    /// When a check last read the machine Ready; any job that ends clears it.
    ready_at: Option<Instant>,
    /// When a look last read the machine clearly off; any other clear state and any job that
    /// ends clears it.
    off_at: Option<Instant>,
    /// A set-up ended Ok and no check has read the machine since. A check that still finds
    /// it not set up refuses instead of starting another set-up: a set-up that makes a
    /// machine the engine can't see never loops in `setting_up`.
    set_up_unseen: bool,
    /// The last state a look, a start or a stop was sure of: what an unclear answer is shown as.
    seen: Option<MachineState>,
    /// Since when the machine is on with an engine that refuses; any clear state ends it.
    refusing: Option<Instant>,
    /// When the job in flight began.
    since: Option<Instant>,
    /// A start running longer than this is over (a start that never returns: the Mac's
    /// `limactl start` whose SSH never came up). [`start_limit`]; tests shorten it.
    start_limit: Duration,
}

impl Work {
    /// The engine refuses for so long that it is broken, not busy.
    fn refuses_for_good(&self) -> bool {
        self.refusing.is_some_and(|since| since.elapsed() >= REFUSES_FOR)
    }

    /// `state` is sure.
    fn sure(&mut self, state: MachineState) {
        self.off_at = (state == MachineState::Stopped).then(Instant::now);
        self.seen = Some(state);
        self.refusing = None;
    }
}

/// A Ready read this recent stands for the next job and `state()`: a Windows probe (WSL status,
/// machine list, `podman info`) took 4-5 s, two or three per job, so a 4-call image remove ran
/// past the tab's 30 s.
/// ponytail: a machine stopped outside Ducky inside this window fails one job; its error says so.
const READY_FRESH: Duration = Duration::from_secs(10);

/// A clear 'off' this recent stands for what only shows the state: the open Sandbox tab asks from
/// several places, and a machine that was off cost a `podman machine list` every second.
const OFF_FRESH: Duration = Duration::from_secs(5);

/// Ducky's machine: readiness one caller at a time, holds, and the idle stop.
pub struct VmEngine {
    os: Os,
    name: String,
    driver: Box<dyn Driver>,
    work: Mutex<Work>,
    done: Condvar,
    patience: Duration,
    idle: Arc<Idle>,
    /// The setup step running now; empty when none.
    step: Mutex<String>,
    /// Why the engine client update waits or was rolled back; empty when none.
    update: Mutex<String>,
    /// The same for the tab ([`upgrade::shown`]); None when the pinned client is in use.
    upgrade: Mutex<Option<Value>>,
    /// The pinned version that could not start the machine in this run: only the person's
    /// Migrate tries it again. Each check did, and stopped the machine every time.
    failed_pin: Mutex<Option<String>>,
    /// Where the shared inventory comes from; unset = `inventory::shared()`. Tests set it.
    inventory_source: OnceLock<InventorySource>,
}

type InventorySource = Box<dyn Fn() -> Option<Arc<crate::sandbox::inventory::Inventory>> + Send + Sync>;

impl VmEngine {
    pub fn new(os: Os, name: impl Into<String>, driver: Box<dyn Driver>, patience: Duration, idle_after: Duration) -> Arc<VmEngine> {
        Arc::new(VmEngine {
            os,
            name: name.into(),
            driver,
            work: Mutex::new(Work { job: None, round: 0, last: Ok(()), ready_at: None, off_at: None, set_up_unseen: false, seen: None, refusing: None, since: None, start_limit: start_limit(os) }),
            done: Condvar::new(),
            patience,
            idle: Arc::new(Idle::new(idle_after)),
            step: Mutex::new(String::new()),
            update: Mutex::new(String::new()),
            upgrade: Mutex::new(None),
            failed_pin: Mutex::new(None),
            inventory_source: OnceLock::new(),
        })
    }

    /// The shared inventory when it exists (`inventory::shared()` is None without an engine).
    fn inventory(&self) -> Option<Arc<crate::sandbox::inventory::Inventory>> {
        match self.inventory_source.get() {
            Some(source) => source(),
            None => crate::sandbox::inventory::shared(),
        }
    }

    /// The machine started again: listings still in flight from the old VM are dropped.
    /// A short lock only; never probes.
    fn inventory_restarted(&self) {
        if let Some(inv) = self.inventory() {
            inv.restart();
        }
    }

    /// The machine stopped: the inventory shows its rows as saved. A short lock only.
    fn inventory_sleeping(&self) {
        if let Some(inv) = self.inventory() {
            inv.set_engine(EngineState::Sleeping);
        }
    }

    /// The machine is up: the tab's rows say so. Only a timer tick read the state before, so
    /// `sandbox_rows` said `sleeping` while the VM ran (S9.23). A short lock only; never probes.
    fn inventory_awake(&self) {
        if let Some(inv) = self.inventory() {
            inv.set_engine(EngineState::Ready);
        }
    }

    /// `engine_update` for the VM status: why a newly pinned engine client is not in use yet,
    /// or empty. Never an error: work goes on with the recorded client.
    pub fn engine_update(&self) -> String {
        self.update.lock().map(|s| s.clone()).unwrap_or_default()
    }

    /// The overview's `vm.upgrade`: `{state, from_version, to_version, detail}` of an update
    /// that waits or failed, else None. A lock only; never probes.
    pub fn upgrade(&self) -> Option<Value> {
        self.upgrade.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    fn show_upgrade(&self, shown: Option<Value>) {
        *self.upgrade.lock().unwrap_or_else(|p| p.into_inner()) = shown;
    }

    /// Move the machine to the pinned engine client when it may (`upgrade::switch`). Called
    /// with the one-caller lock held (job Checking). When the outcome says
    /// [`upgrade::Outcome::touched`], the machine's state must be read again. `asked`: the
    /// person's word, which also tries a pin that failed before. None: nothing was tried.
    fn move_to_pin(&self, asked: bool) -> Option<upgrade::Outcome> {
        let Upgrade { pinned, record, mut machine } = self.driver.upgrade_target()?;
        let failed = || self.failed_pin.lock().unwrap_or_else(|p| p.into_inner());
        if !asked && failed().as_deref() == Some(pinned.version.as_str()) {
            return None;
        }
        let before = upgrade::read_record(&record);
        let out = upgrade::switch(before.as_ref(), &pinned, &mut *machine, |r| upgrade::write_record(&record, r).map_err(|e| e.to_string()));
        drop(machine);
        let mut shown = before.and_then(|before| upgrade::shown(&out, &before.current.version, &pinned.version));
        if let (Some(shown), upgrade::Outcome::Waiting(_)) = (shown.as_mut(), &out) {
            // How many it waits for says more than that it waits.
            let count = self.driver.containers().map_or(0, |ps| running_containers(&ps));
            if count > 0 {
                shown["detail"] = format!("{count} container{} run{}", if count == 1 { "" } else { "s" }, if count == 1 { "s" } else { "" }).into();
            }
        }
        self.show_upgrade(shown);
        *failed() = matches!(out, upgrade::Outcome::KeptOld { .. }).then(|| pinned.version.clone());
        let note = match &out {
            upgrade::Outcome::Current | upgrade::Outcome::Adopted => String::new(),
            upgrade::Outcome::Switched { .. } => {
                if let Some(now) = upgrade::read_record(&record) {
                    self.driver.switched(&now);
                }
                String::new()
            }
            upgrade::Outcome::Waiting(why) => why.clone(),
            upgrade::Outcome::KeptOld { reason, recovery } => format!("{reason}. {recovery}"),
        };
        if let Ok(mut u) = self.update.lock() {
            *u = note;
        }
        if out.touched() {
            // Stopped and started with another client: a new VM run.
            self.inventory_restarted();
        }
        Some(out)
    }

    /// What setup is doing now ('downloading Podman', 'making the machine', 'building the
    /// sandbox image'), or empty.
    pub fn progress(&self) -> String {
        self.step.lock().map(|s| s.clone()).unwrap_or_default()
    }

    fn set_progress(&self, step: &str) {
        if let Ok(mut s) = self.step.lock() {
            *s = step.to_string();
        }
    }

    fn busy(&self, job: Job) -> VmError {
        let step = self.progress();
        let reason = if step.is_empty() { job.says().to_string() } else { format!("{} Now: {step}.", job.says()) };
        VmError::Refused { reason, fix: TRY_AGAIN.into() }
    }

    /// The idle time (Settings' `sandbox_idle_stop_minutes`).
    pub fn set_idle_time(&self, after: Duration) {
        self.idle.set_after(after);
    }

    pub fn os(&self) -> Os {
        self.os
    }

    pub fn machine(&self) -> &str {
        &self.name
    }

    /// The machine's state now, [`MachineState::Unknown`] when it doesn't say. Reads only: never
    /// sets up or starts anything.
    pub fn machine_state(&self) -> MachineState {
        let began = self.round();
        let state = state_from(self.os, &self.name, &self.driver.probe());
        let mut w = self.work.lock().unwrap_or_else(|p| p.into_inner());
        // A start or stop that ended meanwhile knows better than this look.
        if w.round == began {
            match &state {
                MachineState::Unknown => {}
                MachineState::EngineDown => {
                    w.off_at = None;
                    w.refusing.get_or_insert_with(Instant::now);
                }
                sure => w.sure(sure.clone()),
            }
        }
        state
    }

    /// What `state` is shown as: the last sure state while the machine gives no clear answer.
    fn as_known(&self, state: MachineState) -> MachineState {
        let w = self.work.lock().unwrap_or_else(|p| p.into_inner());
        let unclear = match state {
            MachineState::Unknown => true,
            MachineState::EngineDown => !w.refuses_for_good(),
            _ => false,
        };
        w.seen.clone().filter(|_| unclear).unwrap_or(state)
    }

    /// [`VmEngine::machine_state`] for what only shows it or asks the engine next.
    pub fn known_state(&self) -> MachineState {
        if self.off_lately() {
            return MachineState::Stopped;
        }
        self.as_known(self.machine_state())
    }

    /// Nothing in flight and a look read the machine off within [`OFF_FRESH`]. Never for a job:
    /// that one looks itself and starts the machine.
    fn off_lately(&self) -> bool {
        let w = self.work.lock().unwrap_or_else(|p| p.into_inner());
        w.job.is_none() && w.off_at.is_some_and(|at| at.elapsed() < OFF_FRESH)
    }

    fn not_answering() -> VmError {
        VmError::Refused { reason: format!("{NOT_ANSWERING}."), fix: TRY_AGAIN.into() }
    }

    /// Keep the machine running while the guard lives (ten idle minutes stop it).
    pub fn hold(&self) -> super::idle::Hold {
        self.idle.hold()
    }

    /// Keep the machine running until `until`, or until [`VmEngine::end_lease`] gives `id` back.
    pub fn lease(&self, id: u64, until: Instant) {
        self.idle.lease(id, until);
    }

    /// Give lease `id` back at `now`; false when it had run out.
    pub fn end_lease(&self, id: u64, now: Instant) -> bool {
        self.idle.end_lease(id, now)
    }

    /// The start in flight ran past [`Work::start_limit`] and never returned: it is over. Every
    /// caller waiting on it hears this error now (not its own long wait), the half-started
    /// machine is stopped (the slot says Stopping meanwhile), and the next call starts it
    /// again. The stuck start's own end, if it ever comes, is ignored.
    fn start_overdue(self: &Arc<Self>, w: &mut Work) -> VmError {
        let err = VmError::Refused {
            reason: format!("the sandbox VM did not start within {} s (its start never returned); it was stopped so the next try starts it fresh", patience(w.start_limit).as_secs()),
            fix: "Try again; if it keeps failing, restart the PC.".into(),
        };
        self.set_progress("");
        w.round += 1;
        w.last = Err(err.clone());
        w.ready_at = None;
        w.off_at = None;
        w.job = Some(Job::Stopping);
        w.since = Some(Instant::now());
        self.done.notify_all();
        let (me, said) = (Arc::clone(self), err.clone());
        let stopper = std::thread::Builder::new().name("sandbox-vm-stop".into()).spawn(move || {
            let _ = me.driver.stop();
            me.driver.let_go();
            let mut w = me.work.lock().unwrap_or_else(|p| p.into_inner());
            me.finish(&mut w, Err(said));
        });
        if stopper.is_err() {
            self.finish(w, Err(err.clone()));
        }
        err
    }

    fn finish(&self, w: &mut Work, last: VmResult<()>) {
        self.set_progress("");
        w.job = None;
        w.since = None;
        w.round += 1;
        w.last = last;
        w.ready_at = None;
        w.off_at = None;
        self.done.notify_all();
    }

    /// Set up or start the machine when needed, one job at a time. A caller is answered
    /// within the patience (10 s); past it the job goes on and the caller hears why to come
    /// back.
    pub fn ensure_ready(self: &Arc<Self>) -> VmResult<()> {
        self.ready_within(Duration::ZERO, Duration::ZERO, &|| true)
    }

    /// [`VmEngine::ensure_ready`] for a job: a start, a check or a stop in flight is waited
    /// out for up to `wake` (a stop, then the start after it), so the job runs instead of
    /// being told to come back. A first set-up takes minutes and still answers within the
    /// patience. `go_on` false (the job was cancelled) ends the wait. A start that fails
    /// answers its own reason.
    pub fn ensure_ready_for_job(self: &Arc<Self>, wake: Duration, go_on: &dyn Fn() -> bool) -> VmResult<()> {
        self.job_ready_within(wake, Duration::ZERO, go_on)
    }

    /// [`VmEngine::ensure_ready_for_job`] for a chat's own machine: its first job makes it, so a
    /// set-up is waited out like a start.
    pub fn ensure_made_for_job(self: &Arc<Self>, wake: Duration, go_on: &dyn Fn() -> bool) -> VmResult<()> {
        self.job_ready_within(wake, wake, go_on)
    }

    fn job_ready_within(self: &Arc<Self>, wake: Duration, set_up: Duration, go_on: &dyn Fn() -> bool) -> VmResult<()> {
        // Jobs only: a plain caller (the tab, a pin move) still looks every time.
        if self.ready_lately() && !self.driver.bringing_up_elsewhere() {
            self.note_use();
            self.idle.touch(Instant::now());
            self.inventory_awake();
            return Ok(());
        }
        self.ready_within(wake, set_up, go_on)
    }

    /// Nothing in flight and a check read Ready within [`READY_FRESH`]. Only a real check
    /// renews it, so a steady stream of jobs still looks again every few seconds.
    pub fn ready_lately(&self) -> bool {
        let w = self.work.lock().unwrap_or_else(|p| p.into_inner());
        w.job.is_none() && w.ready_at.is_some_and(|at| at.elapsed() < READY_FRESH)
    }

    /// This process uses the machine from here on, so it is on or about to be: another process
    /// can't take it for free, and what its last stop noted counts no more.
    fn note_use(&self) {
        self.driver.note_user();
        self.driver.forget_volumes();
    }

    /// `wake` and `set_up`: how long a start and a set-up in flight are waited for, the patience at least.
    fn ready_within(self: &Arc<Self>, wake: Duration, set_up: Duration, go_on: &dyn Fn() -> bool) -> VmResult<()> {
        self.note_use();
        let started = Instant::now();
        let (made, long) = (started + self.patience.max(set_up), started + self.patience.max(wake));
        let mut ran_one = false;
        let mut w = self.work.lock().unwrap_or_else(|p| p.into_inner());
        loop {
            if let Some(job) = w.job {
                if job == Job::Starting && w.since.is_some_and(|at| at.elapsed() >= patience(w.start_limit)) {
                    return Err(self.start_overdue(&mut w));
                }
                let round = w.round;
                let until = if job == Job::SettingUp { made } else { long };
                let left = until.saturating_duration_since(Instant::now());
                if left.is_zero() || !go_on() {
                    return Err(self.busy(job));
                }
                // In slices, so a cancelled job is not held to the end of the wait.
                let (g, _) = self.done.wait_timeout_while(w, left.min(WAIT_SLICE), |w| w.round == round).unwrap_or_else(|p| p.into_inner());
                w = g;
                if w.round == round {
                    continue;
                }
                // A set-up or start that ended: its failure is this caller's answer. A stop that
                // ended is neither: the machine is looked at again and started.
                if matches!(job, Job::SettingUp | Job::Starting) {
                    w.last.clone()?;
                    ran_one = true;
                }
                continue;
            }
            w.job = Some(Job::Checking);
            // Again: a stop this caller waited out let the share go and made its note.
            self.note_use();
            drop(w);
            let mut state = self.machine_state();
            // A newly pinned client takes over before the machine starts (S6.15).
            let moved = matches!(state, MachineState::Ready | MachineState::Stopped) && self.move_to_pin(false).is_some_and(|out| out.touched());
            if moved {
                state = self.machine_state();
            }
            w = self.work.lock().unwrap_or_else(|p| p.into_inner());
            let after_set_up = std::mem::take(&mut w.set_up_unseen);
            // No clear answer: nothing is started or set up, it is asked again. A machine that
            // just changed its client needs its start either way.
            let unclear = match state {
                MachineState::Unknown => true,
                MachineState::EngineDown => !w.refuses_for_good(),
                _ => false,
            };
            if unclear && !moved {
                w.set_up_unseen = after_set_up;
                self.finish(&mut w, Err(Self::not_answering()));
                if Instant::now() + ASK_AGAIN >= long {
                    return Err(Self::not_answering());
                }
                drop(w);
                let again = Instant::now() + ASK_AGAIN;
                while Instant::now() < again {
                    if !go_on() {
                        return Err(Self::not_answering());
                    }
                    std::thread::sleep(again.saturating_duration_since(Instant::now()).min(WAIT_SLICE));
                }
                w = self.work.lock().unwrap_or_else(|p| p.into_inner());
                continue;
            }
            if !ran_one && !moved && matches!(state, MachineState::Stopped | MachineState::NotSetUp) {
                if let Err(err) = self.driver.room() {
                    self.finish(&mut w, Err(err.clone()));
                    return Err(err);
                }
            }
            let job = match state {
                // Started by the other client only: the folder, the firewall and the engine's
                // repairs come with a start.
                MachineState::Ready if !ran_one && moved => Job::Starting,
                // Running, but `/ducky/data` is another data root's: one start mounts this one.
                MachineState::Ready if !ran_one && !self.driver.mounted_here() => Job::Starting,
                // Another process's bring-up is in flight: this start waits at its lock and then
                // reuses it (`one_bring_up`), instead of a box made before the folder is back.
                MachineState::Ready if !ran_one && self.driver.bringing_up_elsewhere() => Job::Starting,
                MachineState::Ready => {
                    self.finish(&mut w, Ok(()));
                    w.ready_at = Some(Instant::now());
                    drop(w);
                    self.idle.touch(Instant::now());
                    self.inventory_awake();
                    return Ok(());
                }
                MachineState::Cannot { reason, fix } => {
                    let err = VmError::Refused { reason, fix };
                    self.finish(&mut w, Err(err.clone()));
                    return Err(err);
                }
                // Only NotSetUp loops (each look starts another set-up); a Stopped read still starts it.
                MachineState::NotSetUp if after_set_up => {
                    let err = VmError::Refused {
                        reason: "the sandbox VM did not come up (NotSetUp after setting it up)".into(),
                        fix: "Try again; if it keeps failing, restart the PC.".into(),
                    };
                    self.finish(&mut w, Err(err.clone()));
                    return Err(err);
                }
                _ if ran_one => {
                    let err = VmError::Refused {
                        reason: format!("the sandbox VM did not come up ({state:?} after setting it up)"),
                        fix: "Try again; if it keeps failing, restart the PC.".into(),
                    };
                    self.finish(&mut w, Err(err.clone()));
                    return Err(err);
                }
                MachineState::NotSetUp => Job::SettingUp,
                // Unknown comes this far only right after the client changed.
                MachineState::Stopped | MachineState::EngineDown | MachineState::Unknown => Job::Starting,
            };
            // Who starts a machine that was down, for a start nobody expected (a soak's idle
            // window). On stderr: the backend installs no `tracing` subscriber. Never in unit
            // tests: resolving a backtrace takes longer than their idle-timer margins.
            if state != MachineState::Ready && !cfg!(test) {
                eprintln!("sandbox_vm: pid {} the VM is brought up ({job:?} from {state:?}) by:\n{}", std::process::id(), std::backtrace::Backtrace::force_capture());
            }
            w.job = Some(job);
            w.since = Some(Instant::now());
            let mine = w.round;
            let me = Arc::clone(self);
            std::thread::Builder::new()
                .name("sandbox-vm-ready".into())
                .spawn(move || {
                    let began = Instant::now();
                    let out = match job {
                        // Set-up leaves the machine running.
                        Job::SettingUp => me.driver.set_up(&|step| me.set_progress(step)),
                        _ => me.driver.start(),
                    };
                    crate::api::usage_events::sandbox_vm(if job == Job::SettingUp { "setup" } else { "start" }, out.is_ok(), began.elapsed());
                    if matches!(out, Err(VmError::TimedOut { .. })) && job == Job::Starting {
                        // A start cut off at its limit leaves a half-started machine: stopped, so the next start is clean.
                        let _ = me.driver.stop();
                    }
                    let mut w = me.work.lock().unwrap_or_else(|p| p.into_inner());
                    // A start already called over ([`VmEngine::start_overdue`]) ends unheard: a
                    // newer job may own the slot now.
                    if w.round != mine {
                        return;
                    }
                    if matches!(out, Err(VmError::TimedOut { .. })) && job == Job::Starting {
                        me.driver.let_go();
                    }
                    if out.is_ok() {
                        me.idle.touch(Instant::now());
                        me.inventory_restarted();
                        me.inventory_awake();
                    }
                    w.set_up_unseen = job == Job::SettingUp && out.is_ok();
                    if out.is_ok() {
                        w.sure(MachineState::Ready);
                    }
                    me.finish(&mut w, out);
                })
                .map_err(|e| VmError::Refused { reason: format!("no thread to start the VM: {e}"), fix: "Try again.".into() })?;
        }
    }

    /// After the idle time with no hold, ask `podman ps` once: a running container of this
    /// run that isn't a box ([`holding_containers`]) keeps the machine up and is asked about
    /// again one idle time later; otherwise the machine stops. Returns whether it stopped.
    pub fn stop_if_idle(&self, now: Instant) -> bool {
        if !self.idle.due(now) || self.work.lock().map(|w| w.job.is_some()).unwrap_or(true) {
            return false;
        }
        let Some(held) = self.holding_now() else {
            tracing::info!(target: "sandbox_vm", "idle stop: the VM doesn't say what runs in it, it stays up");
            self.idle.touch(now);
            return false;
        };
        if !held.is_empty() {
            tracing::info!(target: "sandbox_vm", ?held, "idle stop: the VM stays up for these containers");
            self.idle.touch(now);
            return false;
        }
        self.stop_if(|idle| idle.due(now))
    }

    /// The containers that keep the machine up, one `podman ps`: this run's (or adopted)
    /// running containers that aren't boxes ([`held_by`]). Empty when `ps` fails on a machine
    /// that is gone, or whose engine is broken: no reason to keep it up. None when a busy
    /// machine just didn't answer: a stop would end whatever runs in it.
    fn holding_now(&self) -> Option<Vec<(String, &'static str)>> {
        let adopted = ADOPTED.lock().unwrap_or_else(|p| p.into_inner()).clone().unwrap_or_default();
        // Cut-off text is no list without containers.
        if let Some(ps) = self.driver.containers().ok().filter(|ps| serde_json::from_str::<Vec<Value>>(ps.trim()).is_ok()) {
            return Some(held_by(&ps, born(), run_id(), &adopted));
        }
        match self.machine_state() {
            MachineState::Ready | MachineState::Unknown => None,
            MachineState::EngineDown => self.work.lock().unwrap_or_else(|p| p.into_inner()).refuses_for_good().then(Vec::new),
            MachineState::Stopped | MachineState::NotSetUp | MachineState::Cannot { .. } => Some(Vec::new()),
        }
    }

    /// How long the idle watch waits before its next look ([`Idle::next_look`]).
    pub fn next_idle_look(&self, now: Instant) -> Duration {
        self.idle.next_look(now)
    }

    /// What the idle stop sees now, for a failure message: the running containers, this
    /// run's `born` and id, and which of them hold the machine and why. Never starts it.
    pub fn idle_report(&self) -> Value {
        let adopted = ADOPTED.lock().unwrap_or_else(|p| p.into_inner()).clone().unwrap_or_default();
        let ps = self.driver.containers();
        let held = ps.as_deref().map(|ps| held_by(ps, born(), run_id(), &adopted)).unwrap_or_default();
        let rows: Value = ps.as_deref().ok().and_then(|ps| serde_json::from_str(ps).ok()).unwrap_or(Value::Null);
        let ducky: Vec<Value> = rows.as_array().into_iter().flatten()
            .filter(|c| c["Names"].as_array().into_iter().flatten().any(|n| n.as_str().is_some_and(|n| n.starts_with("ducky-"))))
            .map(|c| serde_json::json!({"names": c["Names"], "state": c["State"], "started_at": c["StartedAt"], "labels": c["Labels"]}))
            .collect();
        serde_json::json!({"born": born(), "run": run_id(), "held": held, "containers": ducky,
            "idle_due": self.idle.due(Instant::now()), "ps_error": ps.err().map(|e| e.to_string())})
    }

    /// A machine an earlier run left running gets the idle timer. Only when Ducky's Podman or
    /// Lima folder exists: a PC that never used the VM runs nothing. A machine this run has
    /// used is not left over: its idle time goes on from its last use. Asked once per run, so an
    /// unclear answer is asked again a few times.
    pub fn check_left_running(&self, now: Instant) -> bool {
        if self.idle.used() || !self.driver.set_up_before() {
            return false;
        }
        let mut state = self.machine_state();
        for _ in 0..5 {
            if !matches!(state, MachineState::Unknown | MachineState::EngineDown) {
                break;
            }
            std::thread::sleep(ASK_AGAIN);
            state = self.machine_state();
        }
        state == MachineState::Ready && self.idle.adopt(now)
    }

    /// Running containers that aren't idle boxes; 0 when the machine isn't up. Never starts it.
    pub fn working_containers(&self) -> usize {
        self.driver.containers().map(|ps| working_containers(&ps)).unwrap_or(0)
    }

    /// Stop the machine if this Ducky used it, in this process and at once. Holds don't keep it up.
    pub fn stop_now(&self) -> bool {
        self.stop_if(|idle| idle.used())
    }

    /// The app is closing: this run used the machine, and no job of its own (a start, a stop) is
    /// in flight on it. Holds don't count, they end with this process. Read from memory: who else
    /// uses the machine, and what runs in it, is the helper's to ask ([`super::at_close`]).
    pub fn free_at_close(&self) -> bool {
        self.idle.used() && self.driver.has_machine() && self.work.lock().is_ok_and(|w| w.job.is_none())
    }

    /// Is there a machine of Ducky's to stop? False on Linux, where the engine is the PC's own
    /// Podman: its state stays `Ready` for as long as Podman answers, idle or not, and no
    /// idle stop, lease end or app shutdown changes that.
    pub fn has_machine(&self) -> bool {
        self.driver.has_machine()
    }

    fn stop_if(&self, should: impl Fn(&Idle) -> bool) -> bool {
        // Nothing to stop: never report a stop (or mark the inventory asleep) that did not happen.
        if !self.driver.has_machine() {
            return false;
        }
        let mut w = self.work.lock().unwrap_or_else(|p| p.into_inner());
        if w.job.is_some() || !should(&self.idle) {
            return false;
        }
        if self.driver.others_use() {
            tracing::info!(target: "sandbox_vm", pid = std::process::id(), "another Ducky process uses the VM: it stays up");
            // Asked again one idle time later, as for a working container.
            self.idle.touch(Instant::now());
            return false;
        }
        w.job = Some(Job::Stopping);
        drop(w);
        self.run_stop().is_ok()
    }

    /// The person's stop (`sandbox_vm_stop`): stops Ducky's machine whatever this run did with
    /// it (no idle or "used" rule). A check or start in flight is waited out for the patience,
    /// then answered busy; a stop in flight is this stop. `Ok(false)`: no machine to stop.
    pub fn stop_for_person(&self) -> VmResult<bool> {
        if !self.driver.has_machine() {
            return Ok(false);
        }
        let until = Instant::now() + self.patience;
        let mut w = self.work.lock().unwrap_or_else(|p| p.into_inner());
        while let Some(job) = w.job {
            if job == Job::Stopping {
                return Ok(true);
            }
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(self.busy(job));
            }
            let round = w.round;
            w = self.done.wait_timeout_while(w, left.min(WAIT_SLICE), |w| w.round == round).unwrap_or_else(|p| p.into_inner()).0;
        }
        w.job = Some(Job::Stopping);
        drop(w);
        self.run_stop().map(|()| true)
    }

    /// The stop job (its `Job::Stopping` already set): the driver's stop, then the idle
    /// timer and the inventory told, and the job ended.
    fn run_stop(&self) -> VmResult<()> {
        // When the stop was asked and how long it took: the idle soak judges the VM's exit
        // against the last use, and a log without these could not tell a late ask from a slow stop.
        let began = Instant::now();
        // While it still answers: nobody starts a stopped machine to look what it holds.
        self.driver.note_volumes();
        tracing::info!(target: "sandbox_vm", pid = std::process::id(), "stopping the VM");
        let out = self.driver.stop();
        tracing::info!(target: "sandbox_vm", pid = std::process::id(), took_s = began.elapsed().as_secs_f64(), ok = out.is_ok(), "the VM stop ended");
        if out.is_ok() {
            self.idle.mark_stopped();
            self.driver.let_go();
            self.inventory_sleeping();
            if self.os == Os::Windows {
                // WSL's distros share one control-group tree: the end of one can take the engine
                // of another down with it. Their next job looks before it runs.
                every_started().iter().filter(|(_, other)| !std::ptr::eq(Arc::as_ptr(other), self)).for_each(|(_, other)| other.look_again());
            }
        } else {
            // It may still run, and get new volumes.
            self.driver.forget_volumes();
            // Try again one idle time later, not every look.
            self.idle.touch(Instant::now());
        }
        let mut w = self.work.lock().unwrap_or_else(|p| p.into_inner());
        if out.is_ok() {
            w.sure(MachineState::Stopped);
        }
        self.finish(&mut w, out.clone());
        out
    }
}

impl VmEngine {
    /// The waiting engine update, now, on the person's word. Refused while containers run,
    /// naming them. The old client and the data stay until the new one answered; a failure
    /// answers the kept version. Blocks for the stop, the start and the checks.
    pub fn migrate(&self) -> Result<Value, String> {
        let versions = self.driver.upgrade_target().and_then(|to| Some((upgrade::read_record(&to.record)?.current.version, to.pinned.version)));
        let Some((from, to)) = versions.filter(|(from, to)| from != to) else {
            return Err(NO_UPDATE.into());
        };
        let until = Instant::now() + self.patience;
        let mut w = self.work.lock().unwrap_or_else(|p| p.into_inner());
        while let Some(job) = w.job {
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(self.busy(job).to_string());
            }
            let round = w.round;
            w = self.done.wait_timeout_while(w, left.min(WAIT_SLICE), |w| w.round == round).unwrap_or_else(|p| p.into_inner()).0;
        }
        w.job = Some(Job::Checking);
        drop(w);
        let out = self.migrate_held(&from, &to);
        let mut w = self.work.lock().unwrap_or_else(|p| p.into_inner());
        self.finish(&mut w, Ok(()));
        out
    }

    /// [`VmEngine::migrate`] with the one-caller slot held.
    fn migrate_held(&self, from: &str, to: &str) -> Result<Value, String> {
        self.note_use();
        // A stopped machine can't say whether its data is safe: up first, with the old client.
        match self.machine_state() {
            MachineState::Stopped | MachineState::EngineDown => {
                self.set_progress("starting the sandbox VM");
                self.driver.start().map_err(|e| e.to_string())?;
            }
            MachineState::Unknown => return Err(Self::not_answering().to_string()),
            _ => {}
        }
        match self.driver.containers() {
            Ok(ps) => {
                if let Some(refusal) = stop_first(&ps) {
                    return Err(refusal);
                }
            }
            Err(VmError::TimedOut { .. }) => return Err(Self::not_answering().to_string()),
            Err(_) => {}
        }
        self.set_progress("updating the engine");
        self.show_upgrade(Some(serde_json::json!({"state": "upgrading", "from_version": from, "to_version": to})));
        // Its end replaces what is shown.
        let out = self.move_to_pin(true);
        let up = match &out {
            Some(out) if out.touched() => {
                self.set_progress("checking the sandbox VM");
                self.driver.start().map_err(|e| e.to_string())
            }
            _ => Ok(()),
        };
        self.idle.touch(Instant::now());
        match out {
            Some(upgrade::Outcome::Switched { from, to }) => {
                up.map_err(|e| format!("The sandbox VM now has engine {to}, but it did not come up: {e}"))?;
                self.inventory_awake();
                Ok(serde_json::json!({"ok": true, "from_version": from, "to_version": to}))
            }
            Some(upgrade::Outcome::KeptOld { reason, recovery }) => Err(format!("{reason}. {recovery}")),
            Some(upgrade::Outcome::Waiting(why)) => Err(why),
            Some(upgrade::Outcome::Current | upgrade::Outcome::Adopted) | None => Err(NO_UPDATE.into()),
        }
    }

    /// What was read of the machine a moment ago counts no more.
    fn look_again(&self) {
        let mut w = self.work.lock().unwrap_or_else(|p| p.into_inner());
        w.ready_at = None;
        w.off_at = None;
    }

    /// This engine is stopping its machine right now.
    pub fn stopping(&self) -> bool {
        self.work.lock().is_ok_and(|w| w.job == Some(Job::Stopping))
    }
}

impl Health for VmEngine {
    fn state(&self) -> EngineState {
        match self.work.lock().ok().and_then(|w| w.job) {
            Some(Job::Starting | Job::SettingUp) => return EngineState::Starting,
            // On its way to asleep, said without a look ([`Here::looking`]): a job waits the stop out,
            // then wakes the machine.
            Some(Job::Stopping) => return EngineState::Sleeping,
            _ => {}
        }
        // Every job asks this first (the gate, the tab's checks, the inventory): one probe each
        // was 4-5 s on Windows.
        if self.ready_lately() {
            return EngineState::Ready;
        }
        if self.off_lately() {
            return EngineState::Sleeping;
        }
        // No clear answer is not asleep: the last sure state stays until the next one.
        self.as_known(self.state_looked()).engine_state()
    }
}

/// How long [`Health::state`] waits for a look at the machine before it answers with the last
/// look's state.
const STATE_LOOK: Duration = Duration::from_secs(8);

impl VmEngine {
    /// The machine's state for [`Health::state`]. The look is up to three programs of
    /// [`CALL_LIMIT`] each, and a busy engine answers them slowly, while the tab's calls that
    /// ask this are cut at 30 s: past [`STATE_LOOK`] the answer is the last look's state, and
    /// the look goes on for the next caller. The first look of a run is waited out, as before.
    /// A look begun before this engine's last start or stop ended is never the answer
    /// ([`look_this_round`]). ponytail: a machine stopped or started outside Ducky while a
    /// look is slow reads as it was one look ago; the job that follows says so. Only this
    /// Ducky's own engines (those a thread can reach); any other looks directly.
    fn state_looked(&self) -> MachineState {
        static LOOK: super::pod_stats::Look<(u64, MachineState)> = super::pod_stats::Look::new();
        let own = own_engines().values().copied().find(|own| std::ptr::eq(Arc::as_ptr(&own.engine), self));
        if let Some(own) = own {
            return look_this_round(&own.look, [STATE_LOOK, CALL_LIMIT * 3], move || own.engine.round(), move || own.engine.machine_state())
                .unwrap_or_else(|| self.machine_state());
        }
        let Some(me) = started().filter(|global| std::ptr::eq(Arc::as_ptr(global), self)) else {
            return self.machine_state();
        };
        look_this_round(&LOOK, [STATE_LOOK, CALL_LIMIT * 3], move || me.round(), move || me.machine_state())
            .unwrap_or_else(|| self.machine_state())
    }

    /// How many jobs (starts, stops, checks) have ended: [`VmEngine::finish`] counts each.
    fn round(&self) -> u64 {
        self.work.lock().unwrap_or_else(|p| p.into_inner()).round
    }
}

/// `look`'s answer within each limit in turn, kept only when no job ended since that look
/// began (`round` unchanged). A look that began while the machine was up and ended after
/// Ducky's own idle stop held Ready: answered later as the last look, the stopped machine
/// read as started again (walls soak-x64: `idle restart at 714.6998976s`).
fn look_this_round<T: Clone + Send + 'static>(
    look: &'static super::pod_stats::Look<(u64, T)>,
    limits: [Duration; 2],
    round: impl Fn() -> u64 + Copy + Send + 'static,
    probe: impl Fn() -> T + Copy + Send + 'static,
) -> Option<T> {
    let tagged = move || (round(), probe());
    let current = |seen: Option<(u64, T)>| seen.filter(|(began, _)| *began == round()).map(|(_, answer)| answer);
    current(look.within(limits[0], tagged)).or_else(|| current(look.within(limits[1], tagged)))
}
impl Commands for VmEngine {
    // The port's hold is the idle hold: on an `Arc<VmEngine>` with `Commands` in scope,
    // `engine.hold()` picks this method over the inherent one, and the default held nothing.
    fn hold(&self) -> Option<Box<dyn std::any::Any + Send>> {
        Some(Box::new(self.idle.hold()))
    }
}
impl Storage for VmEngine {}
impl Capacity for VmEngine {}
impl Services for VmEngine {}
impl Recovery for VmEngine {}
impl Installer for VmEngine {}

static GLOBAL: OnceLock<Arc<VmEngine>> = OnceLock::new();

/// This Ducky's engine; the first call starts its idle watch.
pub fn global() -> &'static Arc<VmEngine> {
    GLOBAL.get_or_init(|| {
        let driver = PodmanDriver::for_this_ducky();
        let engine = VmEngine::new(driver.os, driver.machine.clone(), Box::new(driver), PATIENCE, super::idle::setting());
        super::idle::watch(Arc::clone(&engine), Machine::Shared);
        engine
    })
}

/// The engine of a chat's own machine.
struct OwnEngine {
    engine: Arc<VmEngine>,
    look: super::pod_stats::Look<(u64, MachineState)>,
}

/// The own machines this run has made an engine for, by chat.
// ponytail: each entry is leaked (a look's thread needs it for good), a few hundred bytes per
// chat that ever used a machine of its own in this run.
fn own_engines() -> std::sync::MutexGuard<'static, BTreeMap<String, &'static OwnEngine>> {
    static OWN: Mutex<BTreeMap<String, &'static OwnEngine>> = Mutex::new(BTreeMap::new());
    OWN.lock().unwrap_or_else(|p| p.into_inner())
}

/// `machine`'s engine; the first call for a machine starts its idle watch, never the machine.
pub fn engine_of(machine: &Machine) -> Arc<VmEngine> {
    let Machine::Own(chat) = machine else { return Arc::clone(global()) };
    let mut own = own_engines();
    if let Some(kept) = own.get(chat) {
        return Arc::clone(&kept.engine);
    }
    let driver = PodmanDriver::for_machine(machine);
    let engine = VmEngine::new(driver.os, driver.machine.clone(), Box::new(driver), PATIENCE, super::idle::setting());
    // The inventory's one state word is the shared machine's; it looks at this one itself with each
    // listing (`inventory::Machines`).
    let _ = engine.inventory_source.set(Box::new(|| None));
    own.insert(chat.clone(), Box::leak(Box::new(OwnEngine { engine: Arc::clone(&engine), look: super::pod_stats::Look::new() })));
    drop(own);
    super::idle::watch(Arc::clone(&engine), machine.clone());
    engine
}

/// `engine` is the one this run uses for `machine`: false once the machine was removed.
pub(super) fn is_current(machine: &Machine, engine: &Arc<VmEngine>) -> bool {
    match machine {
        Machine::Shared => true,
        Machine::Own(chat) => own_engines().get(chat).is_some_and(|own| Arc::ptr_eq(&own.engine, engine)),
    }
}

/// `machine` was removed: its engine is no longer handed out and its idle watch ends.
pub(super) fn forget(machine: &Machine) {
    if let Machine::Own(chat) = machine {
        own_engines().remove(chat);
    }
}

/// The engines this run has made, the shared one first. Makes none.
pub fn every_started() -> Vec<(Machine, Arc<VmEngine>)> {
    let shared = started().map(|engine| (Machine::Shared, Arc::clone(engine)));
    shared.into_iter().chain(own_engines().iter().map(|(chat, own)| (Machine::Own(chat.clone()), Arc::clone(&own.engine)))).collect()
}

/// The shared machine's engine when this run made one (never makes it). For what a chat runs ask
/// [`started_of`].
pub fn started() -> Option<&'static Arc<VmEngine>> {
    GLOBAL.get()
}

/// [`started`] for one machine.
pub fn started_of(machine: &Machine) -> Option<Arc<VmEngine>> {
    match machine {
        Machine::Shared => started().cloned(),
        Machine::Own(chat) => own_engines().get(chat).map(|own| Arc::clone(&own.engine)),
    }
}

pub const NO_UPDATE: &str = "The sandbox VM already runs on the newest engine this Ducky has.";

/// What must stop before the engine can be changed (a `podman ps --format json` answer), by
/// name; None when nothing runs.
fn stop_first(ps_json: &str) -> Option<String> {
    let names: Vec<String> = working(ps_json).iter().map(|c| c["Names"][0].as_str().unwrap_or("a container").to_string()).collect();
    match names.as_slice() {
        [] if running_containers(ps_json) == 0 => None,
        // Only boxes: no row of the tab stops one, the VM's own Stop does.
        [] => Some("A sandbox's Linux box still runs. Stop the VM, then migrate.".into()),
        [one] => Some(format!("Stop {one} first.")),
        [first @ .., last] => Some(format!("Stop {} and {last} first.", first.join(", "))),
    }
}

/// [`VmEngine::migrate`] on this Ducky's engine. Blocks: call from `spawn_blocking`.
pub fn migrate_now() -> Result<Value, String> {
    global().migrate()
}

#[cfg(test)]
pub(crate) mod tests {
    #[test]
    fn every_engine_program_starts_without_a_console_window() {
        for (file, source) in [("engine.rs", include_str!("engine.rs")), ("windows.rs", include_str!("windows.rs"))] {
            let code = &source[..source.find("#[cfg(test)]").unwrap()];
            let lines: Vec<&str> = code.lines().collect();
            for (i, line) in lines.iter().enumerate().filter(|(_, l)| l.contains("Command::new(") && !l.trim_start().starts_with("//")) {
                let near = lines[i..(i + 8).min(lines.len())].join("\n");
                assert!(near.contains("no_window("), "{file}:{}: a program started without no_window: {line}", i + 1);
            }
        }
        // `EngineCmd::command` (every podman.exe and limactl, `image_archive`'s runner too) and
        // `run_limited`'s `run_with_code` (whatever it is handed) both apply it.
        let body = include_str!("engine.rs");
        let command = &body[body.find("pub fn command<S").unwrap()..];
        assert!(command[..command.find("\n    }\n").unwrap()].contains("no_window(&mut cmd)"));
        let run = &body[body.find("pub fn run_with_code(").unwrap()..];
        assert!(run[..run.find("\n}\n").unwrap()].contains("no_window(&mut cmd)"));
    }

    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    /// A look that began with the machine up and ended after a stop finished is not the state:
    /// the next read waits for a look of this round and answers Stopped, never the old Ready.
    /// The probe runs only when the test opens it (no timing: a slow runner can't reorder it).
    #[test]
    fn a_look_from_before_a_stop_is_never_the_state_after_it() {
        use std::sync::atomic::{AtomicBool, AtomicU64};
        static LOOK: super::super::pod_stats::Look<(u64, MachineState)> = super::super::pod_stats::Look::new();
        static ROUND: AtomicU64 = AtomicU64::new(0);
        static UP: AtomicBool = AtomicBool::new(true);
        static OPEN: AtomicBool = AtomicBool::new(false);
        static BEGUN: AtomicU32 = AtomicU32::new(0);
        let round = || ROUND.load(Ordering::SeqCst);
        // Reads the machine when it begins, answers once the test opens it (a slow engine).
        let probe = || {
            let up = UP.load(Ordering::SeqCst);
            BEGUN.fetch_add(1, Ordering::SeqCst);
            let began = std::time::Instant::now();
            while !OPEN.load(Ordering::SeqCst) {
                assert!(began.elapsed() < Duration::from_secs(30), "nobody let the look go in 30 s");
                std::thread::sleep(Duration::from_millis(1));
            }
            if up { MachineState::Ready } else { MachineState::Stopped }
        };
        let wait = |done: &dyn Fn() -> bool| {
            let end = std::time::Instant::now() + Duration::from_secs(30);
            while !done() {
                assert!(std::time::Instant::now() < end, "the look never got there");
                std::thread::sleep(Duration::from_millis(1));
            }
        };
        let short = Duration::from_millis(20);
        assert_eq!(look_this_round(&LOOK, [short, short], round, probe), None, "no look has ended yet");
        // That look has read the machine up (and its round) before the stop below.
        wait(&|| BEGUN.load(Ordering::SeqCst) == 1);
        // The stop ends while that look still runs: its Ready is from the round before.
        UP.store(false, Ordering::SeqCst);
        ROUND.fetch_add(1, Ordering::SeqCst);
        OPEN.store(true, Ordering::SeqCst);
        wait(&|| !LOOK.in_flight());
        assert_eq!(look_this_round(&LOOK, [short, Duration::from_secs(10)], round, probe), Some(MachineState::Stopped));
        // A look of this round stands as the last look while the next one is slow.
        OPEN.store(false, Ordering::SeqCst);
        assert_eq!(look_this_round(&LOOK, [short, short], round, probe), Some(MachineState::Stopped));
        OPEN.store(true, Ordering::SeqCst);
        wait(&|| !LOOK.in_flight());
    }

    #[test]
    fn the_ready_threads_wait_needs_no_runtime() {
        // As the `sandbox-vm-ready` thread runs it: a plain thread, no Tokio runtime entered.
        let done = std::thread::spawn(|| {
            assert!(tokio::runtime::Handle::try_current().is_err(), "this thread has no runtime");
            block_limited(Duration::from_secs(5), async {
                tokio::time::sleep(Duration::from_millis(1)).await;
                7
            })
        })
        .join()
        .expect("the wait panicked on a thread with no runtime");
        assert_eq!(done.ok(), Some(7));
        let late = std::thread::spawn(|| block_limited(Duration::from_millis(20), std::future::pending::<()>())).join().expect("no panic");
        assert!(matches!(late, Err(VmError::TimedOut { after }) if after == Duration::from_millis(20)), "a wait past its limit is TimedOut");
        assert!(include_str!("engine.rs").contains("let answer = block_limited(SETUP_LIMIT, super::windows::at(self.paths.options(), super::windows::ensure_ready()))?;"), "windows_ready waits through block_limited");
    }

    fn paths() -> Paths {
        Paths { tools_root: PathBuf::from("/d/tools/sandbox"), app_data: PathBuf::from("/d/data"), lima_home: PathBuf::from("/u/.ducky-lima") }
    }

    #[test]
    fn a_lima_pc_file_goes_into_the_guest_over_stdin_never_argv() {
        let dir = std::env::temp_dir().join(format!("ducky-guest-file-{}", crate::api::uuid4()));
        std::fs::create_dir_all(&dir).unwrap();
        let host = dir.join("auth.json");
        std::fs::write(&host, "{\"auths\":{\"r\":{\"auth\":\"c2VjcmV0\"}}}").unwrap();
        let args: Vec<String> = ["pull", "--authfile", &host.to_string_lossy(), "busybox"].map(String::from).to_vec();
        for os in [Os::Linux, Os::MacOs] {
            let (cmd, out, stdin) = podman_with_host_file(os, &paths(), "ducky-x", &args, "--authfile").unwrap();
            assert_eq!(cmd.first_args, ["shell", "ducky-x"], "{os:?}: limactl shell runs the script, not podman");
            assert_eq!(&out[..4], ["sh", "-c", GUEST_FILE_SCRIPT, "ducky"], "{os:?}");
            assert_eq!(&out[4..], ["pull", "--authfile", GUEST_FILE, "busybox"], "{os:?}");
            assert!(!out.iter().any(|a| a.contains(&*host.to_string_lossy()) || a.contains("c2VjcmV0")), "{os:?}: {out:?}");
            assert_eq!(stdin.unwrap(), std::fs::read(&host).unwrap(), "{os:?}");
            // A call that names no file (inspect) is plain podman.
            let plain: Vec<String> = ["image", "inspect", "busybox"].map(String::from).to_vec();
            assert_eq!(podman_with_host_file(os, &paths(), "ducky-x", &plain, "--authfile").unwrap().1, plain, "{os:?}");
        }
        assert!(GUEST_FILE_SCRIPT.contains(&format!("= {GUEST_FILE} ]")));
        // Windows' remote client reads the PC's file: unchanged.
        let (cmd, out, stdin) = podman_with_host_file(Os::Windows, &paths(), "ducky-x", &args, "--authfile").unwrap();
        assert_eq!((cmd, out, stdin), (podman(Os::Windows, &paths(), "ducky-x"), args.clone(), None));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The guest script, run here with a fake `podman`: the file is there, private, while
    /// Podman runs, carries the bytes from stdin, and is gone after success and failure.
    #[cfg(unix)]
    #[test]
    fn the_guest_copy_is_private_while_podman_runs_and_gone_after_success_and_failure() {
        use std::io::Write as _;
        use std::os::unix::fs::PermissionsExt as _;
        let dir = std::env::temp_dir().join(format!("ducky-guest-run-{}", crate::api::uuid4()));
        let (bin, run) = (dir.join("bin"), dir.join("run"));
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&run).unwrap();
        let fake = bin.join("podman");
        let seen = dir.join("seen");
        // The mode as GNU `stat` (Linux) prints it, else as BSD `stat` (macOS) does.
        let mode = "{ stat -c %a \"$f\" 2>/dev/null || stat -f %Lp \"$f\"; }";
        std::fs::write(&fake, format!("#!/bin/sh\nf=$2\n{mode} > '{0}'\ncat \"$f\" >> '{0}'\n[ \"$1\" = ok ]\n", seen.display())).unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        for (verb, succeeds) in [("ok", true), ("fail", false)] {
            let mut child = std::process::Command::new("sh")
                .args(["-c", GUEST_FILE_SCRIPT, "ducky", verb, GUEST_FILE])
                .env("PATH", format!("{}:{}", bin.display(), std::env::var("PATH").unwrap_or_default()))
                .env("XDG_RUNTIME_DIR", &run)
                .stdin(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            child.stdin.take().unwrap().write_all(b"secret-bytes").unwrap();
            assert_eq!(child.wait().unwrap().success(), succeeds, "{verb}: podman's own status");
            assert_eq!(std::fs::read_to_string(&seen).unwrap(), "600\nsecret-bytes", "{verb}");
            assert_eq!(std::fs::read_dir(&run).unwrap().count(), 0, "{verb}: the guest copy is removed");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn podman_is_called_the_right_way_per_os() {
        let p = paths();
        let win = podman(Os::Windows, &p, "uefn-ducky-1a2b3c4d");
        assert_eq!(win.program, p.tools_root.join("podman").join("podman.exe"), "no saved podman-exe: the tools folder's");
        assert!(win.first_args.is_empty());
        let home = path_str(&windows_data(&p).join("home"));
        assert!(win.env.contains(&("USERPROFILE".into(), home)));
        assert!(!win.env.iter().any(|(k, _)| k == "XDG_CONFIG_HOME"), "Podman ignores it on Windows");
        assert!(win.env.contains(&("CONTAINER_CONNECTION".into(), "uefn-ducky-1a2b3c4d".into())));

        // Linux: inside Ducky's Lima VM, as on the Mac; never the PC's own `podman`.
        assert_eq!(podman(Os::Linux, &p, "ducky-1"), podman(Os::MacOs, &p, "ducky-1"));
        assert_eq!(machine_tool(Os::Linux, &p), limactl(&p));

        let mac = podman(Os::MacOs, &p, "ducky-1");
        assert_eq!(mac.program, p.tools_root.join(format!("lima-{}", super::super::macos::LIMA_VERSION)).join("bin").join("limactl"), "the folder the pinned download unpacks into");
        assert_eq!(mac.first_args, ["shell", "ducky-1", "podman"]);
        assert_eq!(mac.env, [("LIMA_HOME".to_string(), "/u/.ducky-lima".to_string())]);

        let cmd = mac.command(&["ps", "--all"]);
        let args: Vec<_> = cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        assert_eq!(args, ["shell", "ducky-1", "podman", "ps", "--all"]);
        // `podman machine ...` must not name a connection.
        assert!(!machine_tool(Os::Windows, &p).env.iter().any(|(k, _)| k == "CONTAINER_CONNECTION"));
    }

    #[test]
    fn podman_never_gets_a_sandbox_environment() {
        let p = paths();
        // Windows: the moved profile `windows::machine_env` builds (PATH is Ducky's own plus
        // Podman, OpenSSH and System32).
        // `PODMAN_COMPOSE_PROVIDER`: Ducky's pinned compose in its tools folder, never the PC's.
        let allowed = ["USERPROFILE", "HOME", "APPDATA", "XDG_DATA_HOME", "TEMP", "TMP", "PATH", "CONTAINER_CONNECTION", "LIMA_HOME", "PODMAN_COMPOSE_PROVIDER"];
        for os in [Os::Windows, Os::Linux, Os::MacOs] {
            let cmd = podman(os, &p, "ducky-1").command(&["info"]);
            for (k, v) in cmd.get_envs() {
                let k = k.to_string_lossy();
                assert!(allowed.contains(&k.as_ref()), "{os:?} sets {k}");
                let v = v.map(|v| v.to_string_lossy().into_owned()).unwrap_or_default();
                if k != "PATH" && k != "PODMAN_COMPOSE_PROVIDER" {
                    assert!(!v.contains("sandboxes"), "{os:?} {k} points into a sandbox: {v}");
                }
            }
            assert!(cmd.get_current_dir().is_none());
        }
    }

    #[test]
    fn a_test_ducky_gets_its_own_machine_name() {
        let person = machine_name(Path::new("C:/Users/a/AppData/Local/UEFN-Ducky"));
        let test = machine_name(Path::new("C:/Temp/ducky-tests-1234"));
        assert_ne!(person, test);
        assert!(person.starts_with("ducky-") && person.len() == "ducky-".len() + 12);
        assert_eq!(person, machine_name(Path::new("C:/Users/a/AppData/Local/UEFN-Ducky/")));
        assert_eq!(person, machine_name(Path::new("C:\\Users\\a\\AppData\\Local\\UEFN-Ducky")));
    }

    #[test]
    fn on_windows_the_engine_uses_the_machine_windows_rs_made() {
        let root = std::env::temp_dir().join(format!("ducky-engine-win-{}", crate::api::uuid4()));
        let p = Paths { tools_root: root.join("tools"), app_data: root.join("data"), lima_home: root.join("lima") };
        let data = windows_data(&p);
        // windows.rs names the machine once per install and saves where its podman.exe is.
        let name = super::super::windows::machine_name(&data);
        let exe = root.join("zip").join("usr").join("bin").join("podman.exe");
        std::fs::write(data.join("podman-exe"), exe.to_string_lossy().as_bytes()).unwrap();

        let driver = PodmanDriver::new(Os::Windows, p.clone());
        assert_eq!(driver.machine, name);
        assert!(name.starts_with("uefn-ducky-"));
        let bin = exe.parent().unwrap();
        let tool = machine_tool(Os::Windows, &p);
        assert_eq!(tool.program, exe);
        assert_eq!(tool.env, super::super::windows::machine_env(&data, bin));
        let run = podman(Os::Windows, &p, &driver.machine);
        assert_eq!(run.program, exe);
        let args = vec!["ps".to_string()];
        assert_eq!(run.env, super::super::windows::call_env(&super::super::windows::machine_env(&data, bin), &name, &args));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_chats_own_machine_has_its_own_name_folder_and_locks_and_the_shared_one_keeps_its_own() {
        let shared = Paths::this_ducky();
        // The shared one: exactly the names and folders of a Ducky without own machines.
        assert_eq!(Paths::of(&Machine::Shared), shared);
        assert_eq!(shared.app_data, crate::app_data_dir());
        assert_eq!(shared.options(), MachineOptions::this_ducky());
        let one = |chat: &str| Machine::own(chat).unwrap();
        let (a, b) = (Paths::of(&one("chat-a")), Paths::of(&one("chat-b")));
        assert_eq!(a.app_data, shared.app_data.join("machines").join("chat-a"));
        assert_eq!((&a.tools_root, &a.lima_home), (&shared.tools_root, &shared.lima_home), "one download, one Lima home");
        for os in [Os::Linux, Os::MacOs] {
            let names: HashSet<String> = [&shared, &a, &b].map(|paths| machine_for(os, paths)).into();
            assert_eq!(names.len(), 3, "{names:?}");
            assert!(names.contains(&machine_name(&crate::app_data_dir())));
            assert!(names.iter().all(|name| super::super::uninstall::is_duckys_machine(name)), "a removal knows them: {names:?}");
            let locks: HashSet<PathBuf> = [&shared, &a, &b].map(|paths| PodmanDriver::new(os, paths.clone()).bring_up_dir()).into();
            assert_eq!(locks.len(), 3, "{locks:?}");
        }
        // An id names a folder: never one outside `machines`.
        for bad in ["", "..", "a/b", r"a\b", "a.b", "C:", "a b", &"x".repeat(65)] {
            assert_eq!(Machine::own(bad), None, "{bad:?}");
        }
        assert_eq!((Machine::Shared.chat(), one("chat-a").chat()), (None, Some("chat-a")));
    }

    #[test]
    #[allow(clippy::disallowed_methods)] // the test's own temp folder
    fn own_machines_are_found_again_by_their_folders() {
        let data = lock_dir("kept");
        assert!(own_machines_in(&data).is_empty());
        for dir in ["chat-b", "chat-a", "not a chat"] {
            std::fs::create_dir_all(data.join("machines").join(dir)).unwrap();
        }
        std::fs::write(data.join("machines").join("file"), "").unwrap();
        assert_eq!(own_machines_in(&data), [Machine::Own("chat-a".into()), Machine::Own("chat-b".into())]);
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    #[allow(clippy::disallowed_methods)] // the test's own temp folder
    fn one_machine_stops_while_the_other_runs() {
        let ((a, first), (b, second)) = (engine(Duration::ZERO, Duration::from_secs(10)), engine(Duration::ZERO, Duration::from_secs(10)));
        no_inventory(&a);
        no_inventory(&b);
        assert_eq!((a.ensure_ready(), b.ensure_ready()), (Ok(()), Ok(())));
        let _busy = b.hold();
        let later = Instant::now() + Duration::from_secs(3600);
        assert!(a.stop_if_idle(later) && !b.stop_if_idle(later), "each has its own idle time and holds");
        assert_eq!((first.stops.load(Ordering::SeqCst), second.stops.load(Ordering::SeqCst)), (1, 0));
        assert_eq!((a.machine_state(), b.machine_state()), (MachineState::Stopped, MachineState::Ready));
        // The share of the machine that says who uses it is per machine too.
        let (one, two) = (lock_dir("one"), lock_dir("two"));
        note_user_in(&here(one.clone()).user, &one);
        assert!(here(one.clone()).user.lock().unwrap().is_some() && here(two).user.lock().unwrap().is_none());
        drop(here(one.clone()).user.lock().unwrap().take());
        let _ = std::fs::remove_dir_all(&one);
    }

    #[test]
    fn a_pc_without_room_starts_no_further_machine_and_keeps_the_one_that_runs() {
        let (e, fake) = engine(Duration::ZERO, Duration::from_secs(10));
        no_inventory(&e);
        fake.no_room.store(true, Ordering::SeqCst);
        for made in [false, true] {
            *fake.state.lock().unwrap() = (made, false);
            assert!(matches!(e.ensure_ready(), Err(VmError::Refused { reason, .. }) if reason == "too little memory"), "{made}");
        }
        assert_eq!((fake.set_up.load(Ordering::SeqCst), fake.starts.load(Ordering::SeqCst)), (0, 0));
        // One that runs is used as it is; with room again the next try starts it.
        *fake.state.lock().unwrap() = (true, true);
        assert_eq!(e.ensure_ready(), Ok(()));
        *fake.state.lock().unwrap() = (true, false);
        fake.no_room.store(false, Ordering::SeqCst);
        assert_eq!(e.ensure_ready(), Ok(()));
        assert_eq!(fake.starts.load(Ordering::SeqCst), 1);
        // The shared machine is never asked.
        assert_eq!(PodmanDriver::for_this_ducky().room(), Ok(()));
    }

    #[test]
    fn a_read_from_before_another_machines_stop_is_looked_at_again() {
        let (e, _fake) = engine(Duration::ZERO, Duration::from_secs(10));
        no_inventory(&e);
        assert_eq!(e.ensure_ready(), Ok(()));
        assert_eq!(e.ensure_ready(), Ok(()));
        assert!(e.ready_lately());
        e.look_again();
        assert!(!e.ready_lately());
    }

    #[test]
    fn windows_ready_records_the_safety_flags() {
        let source = include_str!("engine.rs");
        let start = source.find("fn windows_ready(&self)").expect("windows_ready");
        let body = &source[start..start + source[start..].find("\n    }\n").expect("end of windows_ready")];
        let recorded = body.find("super::record_safety_of(&self.which, &answer)").expect("the answer is recorded");
        assert!(recorded > body.find("super::windows::ensure_ready()").expect("Windows' ensure_ready"));
        assert!(recorded < body.find("match answer").expect("the match on the answer"), "before ok and refusal split");
        assert_eq!(body.matches("ensure_ready()").count(), 1, "no extra start");
    }

    #[test]
    fn linux_and_macos_were_set_up_when_their_lima_vm_folder_is_there() {
        let dir = std::env::temp_dir().join(format!("ducky-engine-lima-{}", crate::api::uuid4()));
        let mut p = paths();
        p.lima_home = dir.join("lima");
        for os in [Os::Linux, Os::MacOs] {
            // A Podman on PATH is no engine: only Ducky's own Lima VM folder counts.
            let driver = PodmanDriver::new(os, p.clone());
            assert!(!driver.set_up_before(), "{os:?}");
            std::fs::create_dir_all(p.lima_home.join(&driver.machine)).unwrap();
            assert!(driver.set_up_before(), "{os:?}");
            let _ = std::fs::remove_dir_all(&p.lima_home);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn linux_set_up_checks_kvm_and_qemu_before_anything_is_downloaded() {
        let source = include_str!("engine.rs");
        let body = &source[source.find("fn lima_ready(&self)").unwrap()..];
        let body = &body[..body.find("\n    }\n").unwrap()];
        let check = body.find("state_from(self.os, &self.machine, &self.probe())").expect("the KVM and QEMU check");
        assert!(check < body.find("setup_lima").unwrap(), "checked before Lima is downloaded");
        // The probe looks at KVM and QEMU before any limactl call.
        let probe = &source[source.find("impl Driver for PodmanDriver").unwrap()..];
        let linux = &probe[probe.find("Os::Linux => {").unwrap()..probe.find("Os::MacOs => {").unwrap()];
        assert!(linux.find("kvm::kvm()").unwrap() < linux.find("run_tool").unwrap());
    }

    #[test]
    fn linux_and_macos_names_are_unchanged() {
        let p = paths();
        for os in [Os::Linux, Os::MacOs] {
            let driver = PodmanDriver::new(os, p.clone());
            assert_eq!(driver.machine, machine_name(&p.app_data));
            assert!(driver.machine.starts_with("ducky-"));
        }
    }

    fn win(machines: &str, info_ok: bool) -> Probes {
        Probes { tool: true, machines: Some(machines.into()), info_ok, wsl: Some(Wsl::Ready), distro_word: Some(DistroWord::Stopped), ..Probes::default() }
    }

    fn said(ok: bool, stdout: &str, stderr: &str) -> VmResult<Ran> {
        Ok(Ran { ok, stdout: stdout.into(), stderr: stderr.into() })
    }

    fn late() -> VmResult<Ran> {
        Err(VmError::TimedOut { after: CALL_LIMIT })
    }

    #[test]
    fn only_wsls_own_word_says_that_the_distro_is_stopped() {
        use DistroWord::{Running, Stopped, Unread};
        let word = |list: VmResult<Ran>| distro_word("podman-ducky-1", &list);
        let head = "  NAME              STATE           VERSION\n";
        assert_eq!(word(said(true, &format!("{head}* Ubuntu            Stopped         2\n  podman-ducky-1    Running         2\n"), "")), Some(Running));
        assert_eq!(word(said(true, &format!("{head}* podman-ducky-1    Stopped         2\n"), "")), Some(Stopped));
        assert_eq!(word(said(true, &format!("{head}* podman-ducky-10   Running         2\n  podman-ducky-1    Stopped         2\n"), "")), Some(Stopped), "another Ducky's name");
        // As WSL writes it: UTF-16.
        let utf16: Vec<u8> = format!("{head}* podman-ducky-1    Stopped         2\r\n").encode_utf16().flat_map(u16::to_le_bytes).collect();
        assert_eq!(word(said(true, &text_of(&utf16), "")), Some(Stopped));
        // No answer, a late one, a cut-off one, an error.
        for unread in [
            said(true, "", ""),
            late(),
            said(true, &format!("{head}* podman-ducky-1    Stop"), ""),
            said(true, &format!("{head}* podman-ducky-1"), ""),
            said(true, &format!("{head}* Ubu"), ""),
            said(true, head, ""),
            said(false, "", "Not enough memory resources are available.\nError code: Wsl/Service/0x8007000e"),
            said(true, &format!("{head}* podman-ducky-1    Installing      2\n"), ""),
        ] {
            assert_eq!(word(unread.clone()), Some(Unread), "{unread:?}");
        }
        // A distro that is really gone is noticed.
        assert_eq!(word(said(true, &format!("{head}* Ubuntu            Running         2\n"), "")), Some(Stopped));
        assert_eq!(word(said(false, "", "Error code: Wsl/WSL_E_DEFAULT_DISTRO_NOT_FOUND")), Some(Stopped));
        // A PC in another language: the state isn't read there, the names of the running ones are.
        assert_eq!(word(said(true, "  NAME            STATUS         VERSION\n* podman-ducky-1  Wird\u{a0}beendet  2\n", "")), None);
        let running = |list: VmResult<Ran>| running_word("podman-ducky-1", &list);
        assert_eq!(running(said(true, "Ubuntu\npodman-ducky-1\n", "")), Running);
        assert_eq!(running(said(true, "Ubuntu\n", "")), Stopped);
        assert_eq!(running(said(false, "Es werden keine Distributionen ausgef\u{fc}hrt.", "")), Stopped);
        for unread in [said(true, "", ""), said(false, "", ""), late(), said(false, "", "Fehlercode: Wsl/Service/0x8007274c")] {
            assert_eq!(running(unread.clone()), Unread, "{unread:?}");
        }
    }

    #[test]
    fn a_wsl_that_gives_no_answer_is_not_a_missing_one() {
        assert_eq!(wsl_from(&said(true, "Default Version: 2", ""), true), Some(Wsl::Ready));
        assert_eq!(wsl_from(&late(), true), Some(Wsl::NoAnswer));
        assert_eq!(wsl_from(&said(false, "", ""), true), None);
        assert_eq!(wsl_from(&said(false, "", "Error code: Wsl/Service/0x8007000e"), true), Some(Wsl::NoAnswer));
        assert_eq!(wsl_from(&said(false, "Klasse nicht registriert (0x80040154)", ""), true), Some(Wsl::NoAnswer));
        let no_start = Err(VmError::Refused { reason: "wsl.exe did not start".into(), fix: "f".into() });
        assert_eq!((wsl_from(&no_start, true), wsl_from(&no_start, false)), (Some(Wsl::NoAnswer), Some(Wsl::Missing)));
        for no_wsl in wsl::tests::NO_WSL {
            assert_eq!(wsl_from(&said(false, no_wsl, ""), true), Some(Wsl::Missing), "{no_wsl}");
        }
        assert_eq!(wsl_from(&said(false, "The service is stopping.", ""), true), None);
        assert_eq!(wsl_from(&said(false, "Please enable the Virtual Machine Platform", ""), true), Some(Wsl::VirtualizationOff));
    }

    #[test]
    fn one_unclear_answer_of_wsl_is_not_a_missing_wsl() {
        // What each ask hears (the last one again and again): the word and how often it asked.
        let heard = |answers: &[VmResult<Ran>]| {
            let mut asked = 0;
            let word = wsl_asked(
                |limit| {
                    assert!(limit <= CALL_LIMIT && limit > CALL_LIMIT / 2, "{limit:?}");
                    asked += 1;
                    answers[(asked - 1).min(answers.len() - 1)].clone().map(|ran| (ran, Some(1)))
                },
                true,
                Duration::ZERO,
            );
            (word, asked)
        };
        let odd = said(false, "The service is stopping.", "");
        let fine = said(true, "Default Version: 2", "");
        assert_eq!(heard(std::slice::from_ref(&fine)), (Wsl::Ready, 1), "a clear answer is asked for once");
        assert_eq!(heard(&[odd.clone(), fine.clone()]), (Wsl::Ready, 2));
        assert_eq!(heard(&[odd.clone(), odd.clone(), fine]), (Wsl::Ready, 3));
        assert_eq!(heard(std::slice::from_ref(&odd)), (Wsl::Missing, 3), "a WSL that doesn't know --status");
        assert_eq!(heard(&[said(false, "", "")]), (Wsl::NoAnswer, 3));
        assert_eq!(heard(&[odd.clone(), late()]), (Wsl::NoAnswer, 2));
        assert_eq!(heard(&[odd, said(false, "", "Fehlercode: Wsl/Service/0x8007000e")]), (Wsl::NoAnswer, 2));
        assert_eq!(heard(&[said(false, wsl::tests::NO_WSL[1], "")]), (Wsl::Missing, 1));
    }

    #[test]
    fn an_unclear_answer_is_unknown_never_stopped_or_not_set_up() {
        let up = r#"[{"Name":"ducky-1","Running":true,"VMType":"wsl"}]"#;
        let down = r#"[{"Name":"ducky-1","Running":false,"VMType":"wsl"}]"#;
        let state = |probes: Probes| state_from(Os::Windows, "ducky-1", &probes);
        assert_eq!(state(Probes { machines: None, ..win("", false) }), MachineState::Unknown, "the list never came");
        for cut in ["", r#"[{"Name":"ducky-1","Runn"#, "Error: something", r#"[{"Name":"ducky-1","VMType":"wsl"}]"#] {
            assert_eq!(state(win(cut, false)), MachineState::Unknown, "{cut}");
        }
        assert_eq!(state(Probes { wsl: Some(Wsl::NoAnswer), ..Probes::default() }), MachineState::Unknown);
        assert_eq!(state(win("[]", false)), MachineState::NotSetUp, "a list without it is clear");
        // Podman says off: only WSL's word counts.
        assert_eq!(state(win(down, false)), MachineState::Stopped);
        for word in [Some(DistroWord::Unread), None] {
            assert_eq!(state(Probes { distro_word: word, ..win(down, false) }), MachineState::Unknown);
        }
        assert_eq!(state(Probes { distro_word: Some(DistroWord::Running), ..win(down, false) }), MachineState::EngineDown);
        // On: an engine that says nothing is not one that refuses.
        assert_eq!(state(win(up, false)), MachineState::Unknown);
        assert_eq!(state(Probes { info_refused: true, ..win(up, false) }), MachineState::EngineDown);
        // Lima prints one object a line, and nothing at all when it has no machine.
        let mac = |list: Option<&str>| state_from(Os::MacOs, "ducky-1", &Probes { macos_major: Some(14), tool: true, machines: list.map(String::from), ..Probes::default() });
        assert_eq!(mac(Some("")), MachineState::NotSetUp);
        for cut in [None, Some("{\"name\":\"default\",\"status\":\"Running\"}\n{\"name\":\"duc"), Some(r#"{"name":"ducky-1","status":""}"#)] {
            assert_eq!(mac(cut), MachineState::Unknown, "{cut:?}");
        }
        assert!(matches!(MachineState::Unknown.engine_state(), EngineState::Refused { reason, .. } if reason == NOT_ANSWERING));
    }

    #[test]
    fn no_answer_starts_nothing_stops_nothing_and_keeps_the_last_state() {
        let (e, fake) = engine(Duration::ZERO, Duration::from_millis(100));
        no_inventory(&e);
        let touched = || (fake.set_up.load(Ordering::SeqCst), fake.starts.load(Ordering::SeqCst), fake.stops.load(Ordering::SeqCst));
        let silent = |on: bool| fake.silent.store(on, Ordering::SeqCst);
        *fake.state.lock().unwrap() = (true, true);
        // Never seen before: the tools say so.
        silent(true);
        assert!(matches!(e.state(), EngineState::Refused { reason, .. } if reason == NOT_ANSWERING));
        match e.ensure_ready() {
            Err(VmError::Refused { reason, fix }) => assert!(reason.starts_with(NOT_ANSWERING) && fix == TRY_AGAIN, "{reason} {fix}"),
            other => panic!("{other:?}"),
        }
        assert!(fake.probes.load(Ordering::SeqCst) > 2, "asked again before it gave up");
        // Seen running, then silent: it stays running.
        silent(false);
        assert_eq!(e.ensure_ready(), Ok(()));
        silent(true);
        e.work.lock().unwrap().ready_at = None;
        assert_eq!((e.state(), e.machine_state(), e.known_state()), (EngineState::Ready, MachineState::Unknown, MachineState::Ready));
        assert!(e.migrate_held("1", "2").unwrap_err().contains(NOT_ANSWERING));
        // The idle stop: what runs in it can't be read.
        *fake.ps.lock().unwrap() = r#"[{"Names":["db"],"Sta"#.into();
        assert!(!e.stop_if_idle(later(3600)));
        assert_eq!(touched(), (0, 0, 0));
        // A job waits for the clear answer.
        let asker = {
            let e = Arc::clone(&e);
            std::thread::spawn(move || e.ensure_ready_for_job(Duration::from_secs(20), &|| true))
        };
        std::thread::sleep(Duration::from_millis(100));
        silent(false);
        assert_eq!(asker.join().unwrap(), Ok(()));
        assert_eq!(touched(), (0, 0, 0));
        // Really gone: the next clear answer says it, and the stop needs no list then.
        fake.state.lock().unwrap().1 = false;
        e.work.lock().unwrap().ready_at = None;
        assert_eq!(e.state(), EngineState::Sleeping);
        silent(true);
        assert_eq!(e.state(), EngineState::Sleeping, "and stays the last sure one");
        silent(false);
        assert_eq!(e.ensure_ready_for_job(Duration::from_secs(20), &|| true), Ok(()));
        assert_eq!(touched(), (0, 1, 0), "a clear Stopped starts it, once");
    }

    #[test]
    fn an_engine_that_goes_on_refusing_is_repaired_by_one_start() {
        let (e, fake) = engine(Duration::ZERO, Duration::from_millis(100));
        no_inventory(&e);
        *fake.state.lock().unwrap() = (true, true);
        assert_eq!(e.ensure_ready(), Ok(()));
        fake.refuses.store(true, Ordering::SeqCst);
        e.work.lock().unwrap().ready_at = None;
        assert_eq!(e.state(), EngineState::Ready, "one refusal is a busy PC");
        assert!(matches!(e.ensure_ready(), Err(VmError::Refused { fix, .. }) if fix == TRY_AGAIN));
        assert_eq!(fake.starts.load(Ordering::SeqCst), 0);
        // The fake's start brings the engine back.
        assert_eq!(e.ensure_ready_for_job(Duration::from_secs(20), &|| true), Ok(()));
        assert_eq!((fake.starts.load(Ordering::SeqCst), fake.stops.load(Ordering::SeqCst)), (1, 0));
        assert_eq!(e.state(), EngineState::Ready);
    }

    #[test]
    fn state_reads_ready_stopped_not_set_up_and_cannot() {
        let up = r#"[{"Name":"ducky-1","Running":true,"VMType":"wsl"}]"#;
        let down = r#"[{"Name":"ducky-1","Running":false,"VMType":"wsl"}]"#;
        let other = r#"[{"Name":"podman-machine-default","Running":true,"VMType":"wsl"},{"Name":"ducky-10","Running":true}]"#;
        assert_eq!(state_from(Os::Windows, "ducky-1", &win(up, true)), MachineState::Ready);
        assert_eq!(state_from(Os::Windows, "ducky-1", &win(up, false)), MachineState::Unknown);
        assert_eq!(state_from(Os::Windows, "ducky-1", &win(down, false)), MachineState::Stopped);
        assert_eq!(state_from(Os::Windows, "ducky-1", &win(other, true)), MachineState::NotSetUp);
        assert_eq!(state_from(Os::Windows, "ducky-1", &Probes { wsl: Some(Wsl::Ready), ..Probes::default() }), MachineState::NotSetUp);
        let hyperv = r#"[{"Name":"ducky-1","Running":true,"VMType":"hyperv"}]"#;
        assert!(matches!(state_from(Os::Windows, "ducky-1", &win(hyperv, true)), MachineState::Cannot { .. }));

        // Not the BIOS each time: what Windows says comes first.
        let feature = Probes { wsl: Some(Wsl::VirtualizationOff), no_vm: Some(("the feature is missing".into(), "Turn it on".into())), ..Probes::default() };
        assert_eq!(state_from(Os::Windows, "ducky-1", &feature), cannot("the feature is missing", "Turn it on"));

        let no_wsl = Probes { wsl: Some(Wsl::Missing), ..Probes::default() };
        match state_from(Os::Windows, "ducky-1", &no_wsl) {
            MachineState::Cannot { reason, fix } => {
                assert!(reason.contains("WSL 2"));
                assert!(fix.contains("wsl --install"));
            }
            other => panic!("{other:?}"),
        }
        let no_virt = Probes { wsl: Some(Wsl::VirtualizationOff), ..Probes::default() };
        assert!(matches!(state_from(Os::Windows, "ducky-1", &no_virt), MachineState::Cannot { fix, .. } if fix.contains("BIOS")));

        // Linux: KVM first, then QEMU, then Ducky's Lima VM as on the Mac.
        use super::super::kvm::{self, Kvm};
        let no_kvm = MachineState::Cannot { reason: kvm::KVM_MISSING.into(), fix: kvm::KVM_MISSING_FIX.into() };
        // A Podman on the PC changes nothing: no KVM is no VM, whatever else is there.
        for probes in [Probes::default(), Probes { kvm: Some(Kvm::Missing), tool: true, info_ok: true, ..Probes::default() }] {
            assert_eq!(state_from(Os::Linux, "x", &probes), no_kvm, "{probes:?}");
        }
        assert!(matches!(no_kvm.engine_state(), EngineState::Refused { .. }), "what a PC that can't use the VM reports");
        let closed = Probes { kvm: Some(Kvm::NoAccess), ..Probes::default() };
        assert!(matches!(state_from(Os::Linux, "x", &closed), MachineState::Cannot { fix, .. } if fix.contains("usermod -aG kvm")));
        let no_qemu = Probes { kvm: Some(Kvm::Ready), qemu_missing: vec!["qemu-system-x86_64".into()], distro: Some("ubuntu debian".into()), ..Probes::default() };
        assert_eq!(
            state_from(Os::Linux, "x", &no_qemu),
            MachineState::Cannot { reason: kvm::qemu_reason(&no_qemu.qemu_missing), fix: kvm::install_qemu_fix(Some("ubuntu debian"), false) }
        );
        let ready = |machines: Option<&str>, info_ok| Probes { kvm: Some(Kvm::Ready), tool: true, machines: machines.map(String::from), info_ok, ..Probes::default() };
        assert_eq!(state_from(Os::Linux, "ducky-1", &Probes { kvm: Some(Kvm::Ready), ..Probes::default() }), MachineState::NotSetUp, "no Lima yet");
        assert_eq!(state_from(Os::Linux, "ducky-1", &ready(Some("{\"name\":\"ducky-1\",\"status\":\"Stopped\"}\n"), false)), MachineState::Stopped);
        assert_eq!(state_from(Os::Linux, "ducky-1", &ready(Some("[{\"name\":\"ducky-1\",\"status\":\"Running\"}]"), true)), MachineState::Ready);
        assert_eq!(state_from(Os::Linux, "ducky-1", &ready(Some("[{\"name\":\"other\",\"status\":\"Running\"}]"), true)), MachineState::NotSetUp);

        // macOS: below 13 cannot; limactl prints one object per line.
        let old = Probes { macos_major: Some(12), tool: true, ..Probes::default() };
        assert!(matches!(state_from(Os::MacOs, "ducky-1", &old), MachineState::Cannot { fix, .. } if fix.contains("macOS 13")));
        let lima = "{\"name\":\"default\",\"status\":\"Running\"}\n{\"name\":\"ducky-1\",\"status\":\"Stopped\"}\n";
        let mac = Probes { macos_major: Some(14), tool: true, machines: Some(lima.into()), ..Probes::default() };
        assert_eq!(state_from(Os::MacOs, "ducky-1", &mac), MachineState::Stopped);
        let lima_up = "[{\"name\":\"ducky-1\",\"status\":\"Running\"}]";
        let mac_up = Probes { macos_major: Some(14), tool: true, machines: Some(lima_up.into()), info_ok: true, ..Probes::default() };
        assert_eq!(state_from(Os::MacOs, "ducky-1", &mac_up), MachineState::Ready);
        assert_eq!(state_from(Os::MacOs, "ducky-1", &Probes { macos_major: Some(14), ..Probes::default() }), MachineState::NotSetUp);

        assert_eq!(MachineState::Stopped.engine_state(), EngineState::Sleeping);
        assert_eq!(MachineState::NotSetUp.engine_state(), EngineState::Absent);
    }

    #[test]
    fn where_the_engine_has_no_machine_nothing_is_stopped() {
        // Every real OS has a machine now: Linux's is its Lima VM.
        for os in [Os::Linux, Os::Windows, Os::MacOs] {
            assert!(PodmanDriver { which: Machine::Shared, os, paths: Paths::this_ducky(), machine: "x".into() }.has_machine(), "{os:?}");
        }
        let (e, fake) = tests::engine(Duration::ZERO, Duration::from_secs(10));
        *fake.state.lock().unwrap() = (true, true);
        fake.no_machine.store(true, Ordering::SeqCst);
        assert_eq!(e.ensure_ready(), Ok(()));
        assert!(!e.has_machine());
        let much_later = Instant::now() + Duration::from_secs(7200);
        assert!(!e.stop_if_idle(much_later), "idle for two hours: still nothing to stop");
        assert!(!e.stop_now(), "nor at app shutdown");
        assert_eq!(fake.stops.load(Ordering::SeqCst), 0);
        assert_eq!(e.state(), EngineState::Ready, "the state is Podman's own, never asleep");
        // A machine is stopped as before.
        fake.no_machine.store(false, Ordering::SeqCst);
        assert!(e.has_machine() && e.stop_if_idle(Instant::now() + Duration::from_secs(7200)));
        assert_eq!(fake.stops.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn wsl_text_is_read_as_utf16() {
        let bytes: Vec<u8> = "Default Version: 2".encode_utf16().flat_map(u16::to_le_bytes).collect();
        assert_eq!(text_of(&bytes), "Default Version: 2");
        assert_eq!(text_of(b"plain"), "plain");
    }

    /// A Windows machine in memory: set up, running, counted.
    #[derive(Default)]
    pub(crate) struct FakeDriver {
        /// `mounted_here` answers false once (another data root's mount), then true.
        pub unmounted: std::sync::atomic::AtomicBool,
        /// Another process uses the machine ([`Driver::others_use`]).
        pub others: std::sync::atomic::AtomicBool,
        /// This process holds its share ([`Driver::note_user`]).
        pub share: std::sync::atomic::AtomicBool,
        /// Another process holds the start lock ([`Driver::bringing_up_elsewhere`]) for this
        /// many more asks.
        pub elsewhere: Mutex<u32>,
        pub set_up: AtomicU32,
        pub starts: AtomicU32,
        pub stops: AtomicU32,
        pub probes: AtomicU32,
        pub ps_asked: AtomicU32,
        pub slow: Duration,
        /// How long a start and a stop take.
        pub slow_power: Mutex<Duration>,
        /// A start that fails with this reason.
        pub start_fails: Mutex<Option<String>>,
        pub state: Mutex<(bool, bool)>, // (exists, running)
        /// `podman ps --format json` answer.
        pub ps: Mutex<String>,
        /// Ducky's Podman folder exists.
        pub folder: std::sync::atomic::AtomicBool,
        /// Linux: the engine is the PC's own Podman, no machine.
        pub no_machine: std::sync::atomic::AtomicBool,
        /// The pinned client's version, and the folder holding `podman/engine.json`.
        pub pin: Mutex<Option<(String, PathBuf)>>,
        pub up_busy: std::sync::atomic::AtomicBool,
        pub up_volumes: std::sync::atomic::AtomicBool,
        pub up_bad: Mutex<Vec<String>>,
        pub up_log: Mutex<Vec<String>>,
        pub switches: AtomicU32,
        /// Set-up succeeds but the machine it made is not the one probed (the old stale name).
        pub set_up_elsewhere: std::sync::atomic::AtomicBool,
        /// What `note_volumes` kept and nothing dropped yet: did the machine still run then?
        pub note: Mutex<Option<bool>>,
        pub stop_fails: std::sync::atomic::AtomicBool,
        /// The machine list doesn't come (a busy PC).
        pub silent: std::sync::atomic::AtomicBool,
        /// The machine is on and its engine refuses, until a start.
        pub refuses: std::sync::atomic::AtomicBool,
        /// The PC has too little memory for this machine.
        pub no_room: std::sync::atomic::AtomicBool,
    }

    /// The fake machine as `upgrade::switch` drives it.
    struct FakeUp<'a>(&'a FakeDriver);

    impl upgrade::Machine for FakeUp<'_> {
        fn busy(&self) -> bool {
            self.0.up_busy.load(Ordering::SeqCst)
        }
        fn recovery_verified(&self) -> bool {
            recovery_ok(None, || Some(if self.0.up_volumes.load(Ordering::SeqCst) { vec!["ducky-vol-a".into()] } else { Vec::new() }))
        }
        fn stop(&mut self) -> Result<(), String> {
            self.0.up_log.lock().unwrap().push("stop".into());
            Ok(())
        }
        fn start_with(&mut self, c: &upgrade::Client) -> Result<(), String> {
            self.0.up_log.lock().unwrap().push(format!("start {}", c.version));
            if self.0.up_bad.lock().unwrap().contains(&c.version) { Err("exit 125".into()) } else { Ok(()) }
        }
        fn info_ok(&mut self, c: &upgrade::Client) -> bool {
            self.0.up_log.lock().unwrap().push(format!("info {}", c.version));
            true
        }
    }

    impl Driver for FakeDriver {
        fn probe(&self) -> Probes {
            self.probes.fetch_add(1, Ordering::SeqCst);
            let (exists, running) = *self.state.lock().unwrap();
            let json = if exists { format!(r#"[{{"Name":"ducky-1","Running":{running},"VMType":"wsl"}}]"#) } else { "[]".into() };
            let refused = running && self.refuses.load(Ordering::SeqCst);
            let probes = Probes { info_refused: refused, ..win(&json, running && !refused) };
            if self.silent.load(Ordering::SeqCst) { Probes { machines: None, ..probes } } else { probes }
        }
        fn set_up(&self, progress: &dyn Fn(&str)) -> VmResult<()> {
            progress("downloading Podman");
            std::thread::sleep(self.slow);
            self.set_up.fetch_add(1, Ordering::SeqCst);
            // Set-up leaves the machine running (or, `set_up_elsewhere`, makes one under another name).
            if !self.set_up_elsewhere.load(Ordering::SeqCst) {
                *self.state.lock().unwrap() = (true, true);
            }
            Ok(())
        }
        fn start(&self) -> VmResult<()> {
            self.starts.fetch_add(1, Ordering::SeqCst);
            let slow = *self.slow_power.lock().unwrap();
            std::thread::sleep(slow);
            if let Some(reason) = self.start_fails.lock().unwrap().clone() {
                return Err(VmError::Refused { reason, fix: "f".into() });
            }
            self.state.lock().unwrap().1 = true;
            self.refuses.store(false, Ordering::SeqCst);
            Ok(())
        }
        fn stop(&self) -> VmResult<()> {
            self.stops.fetch_add(1, Ordering::SeqCst);
            let slow = *self.slow_power.lock().unwrap();
            std::thread::sleep(slow);
            if self.stop_fails.load(Ordering::SeqCst) {
                return Err(VmError::Refused { reason: "busy".into(), fix: "f".into() });
            }
            self.state.lock().unwrap().1 = false;
            Ok(())
        }
        fn note_volumes(&self) {
            *self.note.lock().unwrap() = Some(self.state.lock().unwrap().1);
        }
        fn forget_volumes(&self) {
            *self.note.lock().unwrap() = None;
        }
        fn containers(&self) -> VmResult<String> {
            self.ps_asked.fetch_add(1, Ordering::SeqCst);
            Ok(self.ps.lock().unwrap().clone())
        }
        fn has_machine(&self) -> bool {
            !self.no_machine.load(Ordering::SeqCst)
        }
        fn set_up_before(&self) -> bool {
            self.folder.load(Ordering::SeqCst)
        }
        fn upgrade_target(&self) -> Option<Upgrade<'_>> {
            let (version, dir) = self.pin.lock().unwrap().clone()?;
            Some(Upgrade {
                pinned: upgrade::Client { dir: dir.join(format!("podman-{version}")), version },
                record: upgrade::record_path(&dir),
                machine: Box::new(FakeUp(self)),
            })
        }
        fn switched(&self, _record: &upgrade::Record) {
            self.switches.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// The fake's counters stay reachable after the engine owns it.
    pub(crate) struct Shared(pub Arc<FakeDriver>);
    impl Driver for Shared {
        fn probe(&self) -> Probes {
            self.0.probe()
        }
        fn set_up(&self, progress: &dyn Fn(&str)) -> VmResult<()> {
            self.0.set_up(progress)
        }
        fn start(&self) -> VmResult<()> {
            self.0.start()
        }
        fn stop(&self) -> VmResult<()> {
            self.0.stop()
        }
        fn note_volumes(&self) {
            self.0.note_volumes()
        }
        fn forget_volumes(&self) {
            self.0.forget_volumes()
        }
        fn containers(&self) -> VmResult<String> {
            self.0.containers()
        }
        fn set_up_before(&self) -> bool {
            self.0.set_up_before()
        }
        fn has_machine(&self) -> bool {
            self.0.has_machine()
        }
        fn room(&self) -> VmResult<()> {
            if self.0.no_room.load(Ordering::SeqCst) { Err(VmError::Refused { reason: "too little memory".into(), fix: "f".into() }) } else { Ok(()) }
        }
        fn mounted_here(&self) -> bool {
            !self.0.unmounted.swap(false, Ordering::SeqCst)
        }
        fn bringing_up_elsewhere(&self) -> bool {
            let mut left = self.0.elsewhere.lock().unwrap();
            let held = *left > 0;
            *left = left.saturating_sub(1);
            held
        }
        fn note_user(&self) {
            self.0.share.store(true, Ordering::SeqCst);
        }
        fn let_go(&self) {
            self.0.share.store(false, Ordering::SeqCst);
        }
        fn others_use(&self) -> bool {
            self.0.others.load(Ordering::SeqCst)
        }
        fn upgrade_target(&self) -> Option<Upgrade<'_>> {
            self.0.upgrade_target()
        }
        fn switched(&self, record: &upgrade::Record) {
            self.0.switched(record)
        }
    }

    /// A timing test's engine never reaches this PC's real inventory: on a PC where Ducky's
    /// VM was set up, building it the first time costs more than the test's margin.
    fn no_inventory(e: &VmEngine) {
        assert!(e.inventory_source.set(Box::new(|| None)).is_ok());
    }

    pub(crate) fn engine(slow: Duration, patience: Duration) -> (Arc<VmEngine>, Arc<FakeDriver>) {
        let fake = Arc::new(FakeDriver { slow, ps: Mutex::new("[]".into()), ..FakeDriver::default() });
        let e = VmEngine::new(Os::Windows, "ducky-1", Box::new(Shared(Arc::clone(&fake))), patience, Duration::from_secs(600));
        (e, fake)
    }

    /// A running machine started by client 5.4.0, with 5.5.1 newly pinned.
    pub(crate) fn pinned_engine(tag: &str) -> (Arc<VmEngine>, Arc<FakeDriver>, PathBuf) {
        let (e, fake) = engine(Duration::ZERO, Duration::from_secs(10));
        let dir = std::env::temp_dir().join(format!("ducky-engine-pin-{tag}-{}", crate::api::uuid4()));
        let old = upgrade::Client { version: "5.4.0".into(), dir: dir.join("podman-5.4.0") };
        upgrade::write_record(&upgrade::record_path(&dir), &upgrade::Record { current: old, rollback: None }).unwrap();
        *fake.state.lock().unwrap() = (true, true);
        *fake.pin.lock().unwrap() = Some(("5.5.1".into(), dir.clone()));
        (e, fake, dir)
    }

    fn recorded(dir: &Path) -> String {
        upgrade::read_record(&upgrade::record_path(dir)).unwrap().current.version
    }

    /// Every caller waits until the job in flight ends (the tab polling `sandbox_vm_start`).
    fn poll(e: &Arc<VmEngine>) -> VmResult<()> {
        let began = std::time::Instant::now();
        loop {
            match e.ensure_ready() {
                Err(VmError::Refused { fix, .. }) if fix == TRY_AGAIN => std::thread::sleep(Duration::from_millis(5)),
                done => return done,
            }
            assert!(began.elapsed() < Duration::from_secs(30), "the VM was still on its way after 30 s");
        }
    }

    #[test]
    fn a_start_that_never_returns_ends_at_its_limit_and_the_next_call_starts_it_again() {
        let (e, fake) = engine(Duration::ZERO, Duration::ZERO);
        no_inventory(&e);
        *fake.state.lock().unwrap() = (true, false);
        // The CI Mac: a start that doesn't come back (here 3 s, far past its 300 ms limit).
        *fake.slow_power.lock().unwrap() = Duration::from_secs(3);
        e.work.lock().unwrap().start_limit = Duration::from_millis(300);
        let asked = Instant::now();
        let behind = {
            let e = Arc::clone(&e);
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(50));
                e.ensure_ready_for_job(Duration::from_secs(30), &|| true)
            })
        };
        let err = e.ensure_ready_for_job(Duration::from_secs(30), &|| true).unwrap_err();
        assert!(asked.elapsed() < Duration::from_secs(2), "the wake ends at its limit, not the start's end: {:?}", asked.elapsed());
        assert!(err.to_string().contains("did not start within 0 s") && err.to_string().contains("stopped"), "{err}");
        assert_eq!(behind.join().unwrap(), Err(err.clone()), "a call waiting behind the wake hears the same error at once");
        assert!(asked.elapsed() < Duration::from_secs(2));
        // A plain call meanwhile (`sandbox_open`'s look) answers at once: the stop is under way.
        *fake.slow_power.lock().unwrap() = Duration::ZERO;
        let looked = Instant::now();
        let busy = e.ensure_ready();
        assert!(looked.elapsed() < Duration::from_secs(1), "{:?}", looked.elapsed());
        assert!(matches!(&busy, Err(VmError::Refused { fix, .. }) if fix == TRY_AGAIN), "busy (stopping, or already starting again), never stuck: {busy:?}");
        // The next wake starts the machine fresh, after the half-started one was stopped.
        assert_eq!(e.ensure_ready_for_job(Duration::from_secs(30), &|| true), Ok(()));
        assert_eq!((fake.starts.load(Ordering::SeqCst), fake.stops.load(Ordering::SeqCst)), (2, 1));
        // The stuck start's own late end changes nothing.
        std::thread::sleep(Duration::from_millis(3200).saturating_sub(asked.elapsed()));
        assert!(e.work.lock().unwrap().job.is_none());
        assert_eq!(e.ensure_ready(), Ok(()));
    }

    /// A machine this process stopped is no longer its machine to use: a start called over kept
    /// the share, and another Ducky's idle stop then waited on it for as long as this one ran.
    #[test]
    fn a_machine_stopped_here_leaves_no_share_and_the_next_use_takes_it_again() {
        let (e, fake) = engine(Duration::ZERO, Duration::from_secs(5));
        no_inventory(&e);
        let share = || fake.share.load(Ordering::SeqCst);
        let settled = || {
            let until = Instant::now() + Duration::from_secs(5);
            while e.work.lock().unwrap().job.is_some() {
                assert!(Instant::now() < until, "the job never ended");
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        *fake.state.lock().unwrap() = (true, false);
        *fake.slow_power.lock().unwrap() = Duration::from_millis(600);
        e.work.lock().unwrap().start_limit = Duration::from_millis(100);
        assert!(e.ensure_ready_for_job(Duration::from_secs(5), &|| true).is_err(), "the start is called over");
        // A caller that comes while the machine is being stopped waits, then uses it.
        *fake.slow_power.lock().unwrap() = Duration::ZERO;
        e.work.lock().unwrap().start_limit = Duration::from_secs(5);
        settled();
        assert!(!share(), "the overdue start's stop lets the share go");
        assert_eq!(e.ensure_ready_for_job(Duration::from_secs(5), &|| true), Ok(()));
        assert!(share(), "used again");
        assert_eq!(e.stop_for_person(), Ok(true));
        assert!(!share(), "the person's stop too");

        // One that asks during the stop holds the share once it runs.
        assert_eq!(e.ensure_ready_for_job(Duration::from_secs(5), &|| true), Ok(()));
        *fake.slow_power.lock().unwrap() = Duration::from_millis(300);
        let stopping = {
            let e = Arc::clone(&e);
            std::thread::spawn(move || e.stop_for_person())
        };
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(e.ensure_ready_for_job(Duration::from_secs(5), &|| true), Ok(()));
        assert_eq!(stopping.join().unwrap(), Ok(true));
        assert!(share(), "the caller that waited the stop out uses the machine");
    }

    #[test]
    fn a_lima_start_gets_twice_the_time_a_slow_mac_needs() {
        assert_eq!(start_limit(Os::Windows), START_LIMIT);
        for os in [Os::MacOs, Os::Linux] {
            assert_eq!(start_limit(os), LIMA_START_LIMIT);
        }
        // A job waits the start out: told "still starting" before the start's own end, it would
        // never hear why a start failed.
        assert!(LIMA_START_LIMIT >= Duration::from_secs(2 * 170) && crate::sandbox::vm::JOB_WAKE_WAIT > LIMA_START_LIMIT);
    }

    #[cfg(unix)]
    #[test]
    fn a_program_that_leaves_its_pipes_open_still_answers_within_its_limit() {
        // `limactl shell` making a new ssh ControlPersist master: the program ends, its pipes don't.
        let mut cmd = Command::new("sh");
        no_window(&mut cmd).args(["-c", "sleep 20 & echo started"]);
        let asked = Instant::now();
        let ran = run_limited(cmd, Duration::from_secs(2)).unwrap();
        assert!(asked.elapsed() < Duration::from_secs(5), "{:?}", asked.elapsed());
        assert!(ran.ok);
        assert_eq!(ran.stdout.trim(), "started");
    }

    #[test]
    fn a_machine_removed_outside_is_set_up_again_by_the_running_engine() {
        let (e, fake) = engine(Duration::from_millis(30), Duration::ZERO);
        no_inventory(&e);
        *fake.state.lock().unwrap() = (true, true);
        assert_eq!(e.ensure_ready(), Ok(()), "the machine this run remembers");
        // Another process removed it: the next look finds nothing and sets it up from scratch.
        *fake.state.lock().unwrap() = (false, false);
        assert_eq!(poll(&e), Ok(()));
        assert_eq!(fake.set_up.load(Ordering::SeqCst), 1, "one set-up, then Ready");
        assert_eq!(e.machine_state(), MachineState::Ready);
    }

    #[test]
    fn a_set_up_the_engine_cannot_see_refuses_instead_of_setting_up_forever() {
        let (e, fake) = engine(Duration::from_millis(30), Duration::ZERO);
        no_inventory(&e);
        // The F17 loop: each set-up made a machine under a new name, the probe looked for the old one.
        fake.set_up_elsewhere.store(true, Ordering::SeqCst);
        let err = poll(&e).unwrap_err();
        assert!(err.to_string().contains("did not come up"), "{err}");
        assert_eq!(fake.set_up.load(Ordering::SeqCst), 1, "never a second set-up behind the caller's back");
        // The refusal is one answer, not a lock: the next try sets up again.
        fake.set_up_elsewhere.store(false, Ordering::SeqCst);
        assert_eq!(poll(&e), Ok(()));
        assert_eq!(fake.set_up.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn a_machine_stopped_right_after_its_set_up_is_started_not_refused() {
        let (e, fake) = engine(Duration::from_millis(30), Duration::ZERO);
        no_inventory(&e);
        assert!(e.ensure_ready().is_err(), "busy: the set-up runs on");
        let began = std::time::Instant::now();
        while fake.set_up.load(Ordering::SeqCst) == 0 || e.work.lock().unwrap().job.is_some() {
            assert!(began.elapsed() < Duration::from_secs(30), "the set-up did not end in 30 s");
            std::thread::sleep(Duration::from_millis(5));
        }
        // Stopped (idle stop, or `podman info` not answering yet) before anyone looked.
        fake.state.lock().unwrap().1 = false;
        assert_eq!(poll(&e), Ok(()));
        assert_eq!(fake.starts.load(Ordering::SeqCst), 1, "started, as before the guard");
    }

    #[test]
    fn every_windows_set_up_keeps_the_engines_machine_name() {
        let source = include_str!("engine.rs");
        let ready = &source[source.find("fn windows_ready(&self)").unwrap()..];
        let ready = &ready[..ready.find("\n    }\n").unwrap()];
        let keep = ready.find("super::windows::keep_name(&windows_data(&self.paths), &self.machine);").expect("keep_name in windows_ready");
        assert!(keep < ready.find("super::windows::ensure_ready()").unwrap(), "the name is kept before set-up runs");
    }

    fn lock_dir(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!("ducky-bring-up-{tag}-{}", crate::api::uuid4()))
    }

    #[test]
    #[allow(clippy::disallowed_methods)] // the test's own temp folder
    fn the_start_lock_makes_a_second_holder_wait_and_says_so() {
        let dir = lock_dir("lock");
        let (first, waited) = hold_start_lock(&dir, Duration::ZERO).expect("a free lock is taken");
        assert!(!waited);
        let started = Instant::now();
        assert!(hold_start_lock(&dir, Duration::from_millis(500)).is_none(), "held by another: given up at the limit");
        assert!(started.elapsed() >= Duration::from_millis(400));
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            drop(first);
        });
        let (second, waited) = hold_start_lock(&dir, Duration::from_secs(10)).expect("taken once the first lets go");
        assert!(waited, "it waited for the first");
        release.join().unwrap();
        drop(second);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Two processes (here two threads, each with its own lock handle) find the VM down at the
    /// same moment, as the live tests' backends do on WSL and on Lima: one brings it up, the
    /// other waits and finds it up.
    #[test]
    #[allow(clippy::disallowed_methods)] // the test's own temp folder
    fn two_callers_at_once_make_one_bring_up() {
        let dir = lock_dir("two");
        let up = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let ran = Arc::new(AtomicU32::new(0));
        let both = Arc::new(std::sync::Barrier::new(2));
        let callers: Vec<_> = (0..2)
            .map(|_| {
                let (dir, up, ran, both) = (dir.clone(), up.clone(), ran.clone(), both.clone());
                std::thread::spawn(move || {
                    both.wait();
                    one_bring_up(&dir, Duration::from_secs(10), &|| up.load(Ordering::SeqCst), &|| {
                        ran.fetch_add(1, Ordering::SeqCst);
                        // Long enough that the other caller is already waiting on the lock.
                        std::thread::sleep(Duration::from_millis(500));
                        up.store(true, Ordering::SeqCst);
                        Ok(())
                    })
                })
            })
            .collect();
        let reused: Vec<bool> = callers.into_iter().map(|c| c.join().unwrap().unwrap()).collect();
        assert_eq!(ran.load(Ordering::SeqCst), 1, "one bring-up for both");
        assert_eq!(reused.iter().filter(|r| **r).count(), 1, "the second found it up: {reused:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[allow(clippy::disallowed_methods)] // the test's own temp folder
    fn after_taking_the_lock_the_machine_is_looked_at_again() {
        let dir = lock_dir("again");
        let ran = AtomicU32::new(0);
        let bring_up = || {
            ran.fetch_add(1, Ordering::SeqCst);
            Ok(())
        };
        // Already up for this folder (another process mounted it): nothing is redone.
        assert_eq!(one_bring_up(&dir, Duration::ZERO, &|| true, &bring_up), Ok(true));
        assert_eq!(ran.load(Ordering::SeqCst), 0);
        // Down, or another folder mounted: one bring-up, and its failure is the answer.
        assert_eq!(one_bring_up(&dir, Duration::ZERO, &|| false, &bring_up), Ok(false));
        assert_eq!(ran.load(Ordering::SeqCst), 1);
        let failed = || Err(VmError::Refused { reason: "no".into(), fix: "again".into() });
        assert!(one_bring_up(&dir, Duration::ZERO, &|| false, &failed).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// vm-fallback-x64: a caller after the machine stopped again must bring it up, whatever an
    /// earlier bring-up saved beside the lock; the saved answer gives safety flags only.
    #[test]
    #[allow(clippy::disallowed_methods)] // the test's own temp folder
    fn a_saved_bring_up_never_stands_for_a_machine_that_is_down_now() {
        let dir = lock_dir("saved");
        save_bring_up(&dir, &serde_json::json!({"ok": true, "drives_hidden": true}));
        let ran = AtomicU32::new(0);
        let bring_up = || {
            ran.fetch_add(1, Ordering::SeqCst);
            Ok(())
        };
        assert_eq!(one_bring_up(&dir, Duration::ZERO, &|| false, &bring_up), Ok(false), "down now: brought up");
        assert_eq!(ran.load(Ordering::SeqCst), 1);
        // `up_here` asks the machine first; the saved answer is read only once it is up.
        let source = include_str!("engine.rs");
        let body = &source[source.find("fn up_here(&self)").unwrap()..];
        let body = &body[..body.find("\n    }\n").unwrap()];
        let asked = body.find("self.probe()").expect("asks the machine");
        let saved = body.find("saved_bring_up(").expect("reads the saved flags");
        assert!(asked < saved && body[asked..saved].contains("if up {"), "{body}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// vm-fallback-x64: reading a stopped machine's state starts nothing, sets nothing up and
    /// never asks inside it for the mount.
    #[test]
    fn a_state_read_on_a_stopped_machine_runs_nothing_in_it() {
        let (e, fake) = engine(Duration::ZERO, Duration::from_secs(10));
        no_inventory(&e);
        *fake.state.lock().unwrap() = (true, false);
        fake.unmounted.store(true, Ordering::SeqCst);
        for _ in 0..5 {
            assert_eq!(e.state(), EngineState::Sleeping);
        }
        assert_eq!((fake.starts.load(Ordering::SeqCst), fake.set_up.load(Ordering::SeqCst)), (0, 0));
        assert!(fake.unmounted.load(Ordering::SeqCst), "the mount was never asked about");
    }

    #[test]
    fn every_os_brings_its_machine_up_through_the_one_lock() {
        let source = include_str!("engine.rs");
        let driver = &source[source.find("impl Driver for PodmanDriver").unwrap()..];
        for name in ["fn set_up(&self", "fn start(&self"] {
            let body = &driver[driver.find(name).unwrap()..];
            let body = &body[..body.find("\n    }\n").unwrap()];
            assert!(body.contains("one_bring_up(&self.bring_up_dir(), patience(BRING_UP_WAIT), &|| self.up_here(), &bring_up)"), "{name}: {body}");
            assert!(body.contains("self.windows_ready()") && (body.contains("self.lima_ready()") || body.contains("limactl start")), "{name} covers Windows and Lima");
        }
    }

    #[test]
    fn every_start_path_asks_the_disk_first() {
        let source = include_str!("engine.rs");
        let code = &source[..source.find("\npub(crate) mod tests {").unwrap()];
        let body = |from: &str, name: &str| {
            let at = &code[code.find(from).unwrap()..];
            let at = &at[at.find(name).unwrap_or_else(|| panic!("{name}"))..];
            &at[..at.find("\n    }\n").unwrap()]
        };
        // Set-up and start (the engine's worker and Migrate), and the update's own two calls.
        for (from, name, does) in [
            ("impl Driver for PodmanDriver", "fn set_up(&self", "SET_UP_HOOK"),
            ("impl Driver for PodmanDriver", "fn start(&self", "one_bring_up("),
            ("impl upgrade::Machine for WinMachine", "fn stop(&mut self", "self.driver.stop()"),
            ("impl upgrade::Machine for WinMachine", "fn start_with(&mut self", "run_limited("),
        ] {
            let body = body(from, name);
            assert!(body.find("may_start()").unwrap_or_else(|| panic!("{name} never asks")) < body.find(does).unwrap(), "{name}");
        }
        // Nothing else in here starts the machine.
        assert_eq!(code.matches("windows::start_args(").count(), 1);
        assert_eq!(code.matches("macos::start_args(").count(), 1);
        assert_eq!((code.matches("windows::ensure_ready()").count(), code.matches("macos::setup_lima(&").count()), (1, 1), "windows_ready and lima_ready");
        // The start after a WSL update is windows.rs' own.
        let windows = include_str!("windows.rs");
        let update = &windows[windows.find("pub async fn update_wsl").unwrap()..];
        assert!(update.find("engine::may_start").unwrap() < update.find("podman.start_again()").unwrap());
    }

    #[test]
    fn no_start_while_the_disk_is_being_changed() {
        let changing = "The Linux VM's disk is being changed; it starts again by itself in a few minutes.";
        let said = |out: VmResult<()>| match out {
            Err(VmError::Refused { reason, fix }) => {
                assert_ne!(fix, TRY_AGAIN, "nobody polls for hours");
                reason
            }
            other => panic!("{other:?}"),
        };
        assert_eq!(said(start_gate(None, false, || Err(changing.into()))), changing, "its own words");
        assert!(said(start_gate(None, true, || Ok(()))).contains("being moved"));
        // The drive is away: no repair is tried on a disk that is not there.
        assert_eq!(said(start_gate(Some("D: is not connected.".into()), false, || panic!("asked"))), "D: is not connected.");
        assert_eq!(start_gate(None, false, || Ok(())), Ok(()));
        // The person sees that text, and the machine is not started.
        let (e, fake) = engine(Duration::ZERO, Duration::from_secs(10));
        *fake.state.lock().unwrap() = (true, false);
        *fake.start_fails.lock().unwrap() = Some(changing.into());
        assert_eq!(said(e.ensure_ready()), changing);
        assert!(!fake.state.lock().unwrap().1);
    }

    #[test]
    fn a_changed_option_never_recreates_a_machine() {
        // Lima: a machine that exists is started by its name; the new template is not named.
        let (name, yaml) = ("ducky-1", Path::new("/home/a/.ducky-lima/ducky-1.yaml"));
        let again = super::super::macos::start_args(name, None);
        assert_eq!(again.last().map(String::as_str), Some(name));
        assert!(!again.iter().any(|arg| arg.contains("yaml") || arg.starts_with("--disk") || arg.starts_with("--name")), "{again:?}");
        assert!(super::super::macos::start_args(name, Some(yaml)).contains(&"--name=ducky-1".to_string()));
        // Windows: `machine init`, the one call that takes the options, only without a machine.
        let windows = include_str!("windows.rs");
        let code = &windows[..windows.find("\nmod tests {").unwrap()];
        let flat = code.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(flat.contains("let up = if made { podman.start().await } else { let init = init_run(podman.run(&init_args("));
        assert_eq!(code.matches("&init_args(").count(), 1);
        // Its name comes from the data root, which no option moves.
        assert_eq!(MachineOptions::this_ducky().data_dir, MachineOptions::default().data_dir);
        // The engine: a stopped machine is started, never set up.
        let (e, fake) = engine(Duration::ZERO, Duration::from_secs(10));
        *fake.state.lock().unwrap() = (true, false);
        assert_eq!(e.ensure_ready(), Ok(()));
        assert_eq!((fake.set_up.load(Ordering::SeqCst), fake.starts.load(Ordering::SeqCst)), (0, 1));
    }

    #[test]
    fn no_kvm_with_the_slow_vm_on_is_startable() {
        use super::super::kvm::{allowed, Kvm};
        let machines = Some(r#"{"name":"ducky-1","status":"Stopped"}"#.to_string());
        let state = |kvm: Kvm, on: bool| state_from(Os::Linux, "ducky-1", &Probes { tool: true, machines: machines.clone(), kvm: Some(allowed(kvm, on)), ..Default::default() });
        assert_eq!(state(Kvm::Missing, true), MachineState::Stopped, "the slow VM starts");
        assert!(matches!(state(Kvm::Missing, false), MachineState::Cannot { .. }), "never without the person's word");
        assert!(matches!(state(Kvm::NoAccess, true), MachineState::Cannot { .. }), "a closed /dev/kvm has its own fix");
        let source = include_str!("engine.rs");
        let probe = &source[source.find("impl Driver for PodmanDriver").unwrap()..];
        assert!(probe[..probe.find("\n    }\n").unwrap()].contains("kvm::allowed(super::kvm::kvm(), slow_vm::on())"));
        // Its limits are longer; with KVM they are what they were.
        if slow_vm::accelerated() {
            assert_eq!(patience(LIMA_START_LIMIT), LIMA_START_LIMIT);
        }
    }

    /// Two processes (two handles here: a lock on two handles conflicts inside one process
    /// too) share one machine, as the live tests' backends do.
    #[test]
    #[allow(clippy::disallowed_methods)] // the test's own temp folder
    fn a_process_sees_another_that_uses_the_machine() {
        let dir = lock_dir("users");
        let (a, b) = (Mutex::new(None), Mutex::new(None));
        // A program another test starts holds a copy of a lock's file until it runs. So a look that
        // must find nobody, and a share that must be free, are asked again: 20 times at most.
        let soon = |look: &dyn Fn() -> bool| {
            (0..20).any(|_| look() || {
                std::thread::sleep(Duration::from_millis(50));
                false
            })
        };
        let alone = |slot: &Mutex<Option<std::fs::File>>| soon(&|| !others_use_in(slot, &dir));
        let uses = |slot: &Mutex<Option<std::fs::File>>| {
            let shared = soon(&|| {
                note_user_in(slot, &dir);
                slot.lock().unwrap().is_some()
            });
            assert!(shared, "nobody holds it alone, so a user gets its share");
        };
        uses(&a);
        assert!(alone(&a), "alone: nobody else");
        assert!(a.lock().unwrap().is_none(), "alone: it let its share go before its stop");
        uses(&a);
        note_user_in(&a, &dir);
        uses(&b);
        assert!(others_use_in(&a, &dir), "b uses it");
        assert!(a.lock().unwrap().is_none(), "a is idle: it holds no share for b to wait on");
        // Both idle in turn: the second one's stop finds nobody and stops the machine.
        assert!(alone(&b), "a let go: b is alone");
        // A use takes a share again.
        uses(&a);
        uses(&b);
        assert!(others_use_in(&b, &dir), "a used it again: an owner alive holds the machine");
        // A killed process's handle is closed by the OS, and its share with it.
        drop(a.lock().unwrap().take());
        assert!(alone(&b), "an owner that is gone holds nothing");
        let c = Mutex::new(None);
        assert!(alone(&c), "one that never used it asks too");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A backend that quits (or goes idle) while another backend's boxes and stacks run in the
    /// machine leaves it up: its stop ended every case's box (`can only create exec sessions
    /// on running containers`, "box isn't running yet"). Alone, it stops it as before.
    #[test]
    fn the_idle_and_shutdown_stops_leave_a_machine_another_process_uses() {
        let (e, fake) = engine(Duration::ZERO, Duration::from_secs(10));
        no_inventory(&e);
        *fake.state.lock().unwrap() = (true, true);
        assert_eq!(e.ensure_ready(), Ok(()));
        fake.others.store(true, Ordering::SeqCst);
        assert!(!e.stop_now(), "another process uses it: the shutdown stop leaves it up");
        assert!(!e.stop_if_idle(Instant::now() + Duration::from_secs(3600)), "nor the idle stop");
        assert_eq!(fake.stops.load(Ordering::SeqCst), 0);
        assert!(fake.state.lock().unwrap().1, "still running");
        assert_eq!(e.stop_for_person(), Ok(true), "the person's stop is theirs to make");
        assert_eq!(fake.stops.load(Ordering::SeqCst), 1);
        *fake.state.lock().unwrap() = (true, true);
        assert_eq!(e.ensure_ready(), Ok(()));
        fake.others.store(false, Ordering::SeqCst);
        assert!(e.stop_now(), "alone: the shutdown stop stops it");
        assert_eq!(fake.stops.load(Ordering::SeqCst), 2);
    }

    /// fixtures-x64: a backend whose check read the machine Ready while another backend was
    /// still bringing it up made its box before the folder was mounted again (`statfs
    /// /ducky/data/<sandbox>/logs: no such file`). It waits at the start lock instead.
    #[test]
    fn a_ready_read_during_another_process_s_bring_up_waits_for_it() {
        let (e, fake) = engine(Duration::ZERO, Duration::from_secs(10));
        no_inventory(&e);
        *fake.state.lock().unwrap() = (true, true);
        *fake.elsewhere.lock().unwrap() = 1;
        assert_eq!(e.ensure_ready(), Ok(()));
        assert_eq!(fake.starts.load(Ordering::SeqCst), 1, "through the start, which waits at the lock");
        // A job's fast path (a Ready read a moment ago) asks too.
        assert_eq!(e.ensure_ready_for_job(Duration::ZERO, &|| true), Ok(()));
        assert_eq!(fake.starts.load(Ordering::SeqCst), 1, "no bring-up elsewhere: the fresh read stands");
        // Held for both asks: the fast path's and the check's.
        *fake.elsewhere.lock().unwrap() = 2;
        assert_eq!(e.ensure_ready_for_job(Duration::ZERO, &|| true), Ok(()));
        assert_eq!(fake.starts.load(Ordering::SeqCst), 2, "a bring-up elsewhere beats the fresh read");
    }

    #[test]
    #[allow(clippy::disallowed_methods)] // the test's own temp folder
    fn only_a_running_bring_up_reads_as_one_in_flight() {
        use std::sync::atomic::AtomicBool;
        let dir = lock_dir("running");
        assert!(!bring_up_running(&dir), "no lock file yet: nobody is bringing it up");
        let (held, _) = hold_start_lock(&dir, Duration::ZERO).expect("a free lock is taken");
        assert!(!bring_up_running(&dir), "a start-lock holder that only looks is no bring-up");
        drop(held);
        let (looking, running) = (AtomicBool::new(true), AtomicBool::new(false));
        // The look under the lock (found up): never a bring-up for the others.
        let reused = one_bring_up(&dir, Duration::ZERO, &|| {
            looking.store(bring_up_running(&dir), Ordering::SeqCst);
            true
        }, &|| unreachable!("up: nothing to bring up"));
        assert_eq!(reused, Ok(true));
        assert!(!looking.load(Ordering::SeqCst), "looking is not bringing up");
        // The bring-up itself is seen from another handle, and let go after.
        let fresh = one_bring_up(&dir, Duration::ZERO, &|| false, &|| {
            running.store(bring_up_running(&dir), Ordering::SeqCst);
            Ok(())
        });
        assert_eq!(fresh, Ok(false));
        assert!(running.load(Ordering::SeqCst), "a running bring-up is seen");
        assert!(!bring_up_running(&dir), "let go once it ended");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A stopped machine is never started to look what it holds, so each own stop lists that
    /// first; once the machine runs again the list says nothing any more.
    #[test]
    fn every_stop_notes_the_volumes_first_and_every_use_drops_the_note() {
        let (e, fake) = engine(Duration::ZERO, Duration::from_secs(10));
        no_inventory(&e);
        let note = || *fake.note.lock().unwrap();
        assert_eq!(e.ensure_ready(), Ok(()));
        assert_eq!(note(), None);
        assert!(e.stop_now());
        assert_eq!(note(), Some(true), "listed while it still ran");
        assert_eq!(e.ensure_ready(), Ok(()));
        assert_eq!(note(), None, "started again");
        assert!(e.stop_if_idle(Instant::now() + Duration::from_secs(3600)));
        assert_eq!(note(), Some(true), "the idle stop");
        assert_eq!(e.ensure_ready(), Ok(()));
        assert_eq!(e.stop_for_person(), Ok(true));
        assert_eq!(note(), Some(true), "the person's stop");
        // Up without a start from here (another Ducky's): this use drops it as well.
        fake.state.lock().unwrap().1 = true;
        assert_eq!(e.ensure_ready_for_job(Duration::from_secs(1), &|| true), Ok(()));
        assert_eq!(note(), None);
        // A failed stop leaves a machine that may still run and get new volumes.
        fake.stop_fails.store(true, Ordering::SeqCst);
        assert!(!e.stop_now());
        assert_eq!(note(), None);
    }

    #[test]
    fn a_start_or_a_failed_list_leaves_no_note_of_the_real_machine() {
        let dir = std::env::temp_dir().join(format!("ducky-engine-note-{}", crate::api::uuid4()));
        // A folder with no Lima in it: nothing can start or answer, on any OS this runs on.
        let driver = PodmanDriver::new(Os::MacOs, Paths { tools_root: dir.join("tools"), app_data: dir.join("data"), lima_home: dir.join("lima") });
        let file = super::super::at_stop::file(&driver.paths.app_data, &driver.machine);
        let note = || super::super::at_stop::write(&driver.paths.app_data, &driver.machine, &[]).unwrap();
        note();
        assert!(driver.start().is_err() && !file.exists(), "dropped before the start is tried");
        note();
        driver.note_volumes();
        assert!(!file.exists(), "no list, no note: the removal then refuses");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// What the close reads from memory; the helper asks the rest (`at_close`'s tests).
    #[test]
    fn a_close_hands_over_a_machine_this_run_used_and_asks_nobody() {
        let (e, fake) = engine(Duration::ZERO, Duration::from_secs(10));
        no_inventory(&e);
        assert!(!e.free_at_close(), "never used by this run");
        assert_eq!(e.ensure_ready(), Ok(()));
        let asked = fake.probes.load(Ordering::SeqCst);
        let hold = e.hold();
        assert!(e.free_at_close(), "a hold ends with this process");
        drop(hold);
        e.work.lock().unwrap().job = Some(Job::Checking);
        assert!(!e.free_at_close(), "a job runs");
        e.work.lock().unwrap().job = None;
        fake.no_machine.store(true, Ordering::SeqCst);
        assert!(!e.free_at_close(), "no machine of Ducky's to stop");
        fake.no_machine.store(false, Ordering::SeqCst);
        assert_eq!((fake.probes.load(Ordering::SeqCst), fake.ps_asked.load(Ordering::SeqCst)), (asked, 0), "a close waits for no program");
        assert!(e.stop_now());
        assert!(!e.free_at_close(), "stopped already");
    }

    /// The idle stop keeps the machine for a container of this run, and once it is gone stops it.
    #[test]
    fn an_idle_stop_leaves_a_machine_with_a_container_of_this_run() {
        let (e, fake) = engine(Duration::ZERO, Duration::from_secs(10));
        no_inventory(&e);
        assert_eq!(e.ensure_ready(), Ok(()));
        *fake.ps.lock().unwrap() = format!(r#"[{{"Id":"c1","Names":["ducky-chat-1-run-1"],"State":"running","StartedAt":{},"Labels":{{"ducky.run":"{}"}}}}]"#, born() + 5, run_id());
        assert!(!e.stop_if_idle(Instant::now() + Duration::from_secs(3600)));
        assert_eq!(fake.stops.load(Ordering::SeqCst), 0);
        *fake.ps.lock().unwrap() = "[]".into();
        assert!(e.stop_if_idle(Instant::now() + Duration::from_secs(3 * 3600)));
    }

    #[test]
    fn a_running_machine_without_this_folder_mounted_is_started_once() {
        let (e, fake) = engine(Duration::ZERO, Duration::from_secs(10));
        no_inventory(&e);
        // Running and answering, started by another process with its own data root.
        *fake.state.lock().unwrap() = (true, true);
        fake.unmounted.store(true, Ordering::SeqCst);
        assert_eq!(e.ensure_ready(), Ok(()));
        assert_eq!(fake.starts.load(Ordering::SeqCst), 1, "one start mounts this folder");
        assert_eq!(e.ensure_ready(), Ok(()));
        assert_eq!(fake.starts.load(Ordering::SeqCst), 1, "mounted: a ready machine is used as it is");
    }

    #[test]
    fn the_persons_stop_runs_even_when_this_run_never_used_the_machine() {
        let (e, fake) = engine(Duration::ZERO, Duration::from_millis(300));
        no_inventory(&e);
        *fake.state.lock().unwrap() = (true, true);
        assert!(!e.stop_now(), "the app's shutdown stop keeps its used-only rule");
        assert_eq!(fake.stops.load(Ordering::SeqCst), 0);
        assert_eq!(e.stop_for_person(), Ok(true), "a click stops it");
        assert_eq!(fake.stops.load(Ordering::SeqCst), 1);
        assert!(!fake.state.lock().unwrap().1, "the machine is down");
        assert_eq!(e.machine_state(), MachineState::Stopped);
        let no_machine = Arc::new(FakeDriver { no_machine: std::sync::atomic::AtomicBool::new(true), ..FakeDriver::default() });
        let none = VmEngine::new(Os::Windows, "ducky-1", Box::new(Shared(no_machine)), Duration::ZERO, Duration::from_secs(600));
        assert_eq!(none.stop_for_person(), Ok(false), "no machine: nothing stopped");
    }

    #[test]
    fn the_persons_stop_waits_out_a_check_and_answers_a_long_start_busy() {
        let (e, fake) = engine(Duration::ZERO, Duration::from_millis(200));
        no_inventory(&e);
        *fake.state.lock().unwrap() = (true, false);
        *fake.slow_power.lock().unwrap() = Duration::from_millis(1500);
        let starter = Arc::clone(&e);
        let start = std::thread::spawn(move || starter.ensure_ready());
        let began = std::time::Instant::now();
        while e.work.lock().unwrap().job != Some(Job::Starting) {
            assert!(began.elapsed() < Duration::from_secs(30), "the start did not begin in 30 s");
            std::thread::sleep(Duration::from_millis(5));
        }
        let asked = Instant::now();
        let busy = e.stop_for_person().unwrap_err();
        assert!(asked.elapsed() < Duration::from_millis(1000), "answered within the patience");
        assert!(busy.to_string().contains(STARTING), "{busy}");
        assert_eq!(fake.stops.load(Ordering::SeqCst), 0);
        let _ = start.join();
        *fake.slow_power.lock().unwrap() = Duration::ZERO;
        let began = std::time::Instant::now();
        while e.work.lock().unwrap().job.is_some() {
            assert!(began.elapsed() < Duration::from_secs(30), "the job did not end in 30 s");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(e.stop_for_person(), Ok(true));
    }

    /// WSL boots a stopped distro for `podman machine list`'s own command in it.
    #[test]
    fn a_look_and_a_stop_of_the_windows_machine_never_overlap() {
        let source = include_str!("engine.rs").replace("\r\n", "\n");
        let driver = &source[source.find("impl Driver for PodmanDriver {").unwrap()..];
        for (lock, call) in [("looking.read()", r#"&["machine", "list""#), ("looking.write()", r#"&["machine", "stop""#)] {
            let at = driver.find(lock).unwrap_or_else(|| panic!("{lock}"));
            let held = &driver[at..];
            // No block ends between the two, so the lock is still held at the call.
            assert!(held.find(call).is_some_and(|called| !held[..called].contains('}')), "{lock} is held for {call}");
        }
        // The lock itself: a stop waits for the look in flight, the next look for the stop.
        let (one, two) = (here(lock_dir("looking")), here(lock_dir("looking")));
        let look = one.looking.read().unwrap_or_else(|p| p.into_inner());
        assert!(one.looking.try_write().is_err(), "a stop waits for a look in flight");
        assert!(two.looking.try_write().is_ok(), "another machine's stop does not");
        drop(look);
    }

    /// A snapshot failed on it: the VM ran again while its disk was copied, and Ducky had not
    /// started it.
    #[test]
    fn a_distro_that_is_back_right_after_its_stop_is_ended_again() {
        // What each look finds, and how often the distro is ended for it.
        for (looks, ends) in [(&[false, false][..], 0), (&[true, false, false], 1), (&[false, true, false, false], 1), (&[true, true, false, false], 2)] {
            let (at, ended) = (std::cell::Cell::new(0), std::cell::Cell::new(0));
            let back = || {
                at.set(at.get() + 1);
                looks[at.get() - 1]
            };
            let end = || {
                ended.set(ended.get() + 1);
                true
            };
            assert_eq!(end_while_back(&back, &end, Duration::ZERO), ends > 0, "{looks:?}");
            assert_eq!((at.get(), ended.get()), (looks.len(), ends), "{looks:?}");
        }
        // One that comes back every time has an end too.
        let ended = std::cell::Cell::new(0);
        assert!(end_while_back(&|| true, &|| { ended.set(ended.get() + 1); false }, Duration::ZERO));
        assert_eq!(ended.get(), 10);
        // The Windows stop asks for it, and leaves a machine alone that another Ducky brings up.
        let source = include_str!("engine.rs").replace("\r\n", "\n");
        let stop = &source[source.find("    fn stop(&self) -> VmResult<()> {\n        match self.os").unwrap()..];
        let stop = &stop[..stop.find("Os::MacOs | Os::Linux").unwrap()];
        assert!(stop.contains("end_while_back(") && stop.contains("!self.bringing_up_elsewhere() &&"), "{stop}");
    }

    /// After its idle stop another program booted the VM: it read Ready, and Ducky took it for
    /// the one it had mounted its folder in.
    #[test]
    fn a_machine_that_was_off_is_asked_for_its_mount_again() {
        let source = include_str!("engine.rs").replace("\r\n", "\n");
        let driver = &source[source.find("impl Driver for PodmanDriver {").unwrap()..];
        let again = "mount_asked.store(false";
        for (from, to) in [("Some(false) if self.os == Os::Windows", "self.distro_word()"), ("looking.write()", "\"machine\", \"stop\"")] {
            let part = &driver[driver.find(from).unwrap()..];
            assert!(part[..part.find(to).unwrap()].contains(again), "{from}");
        }
        // A Ready machine that isn't mounted gets one start, which keeps it on (`windows::started`).
        let (e, fake) = engine(Duration::ZERO, Duration::from_secs(10));
        *fake.state.lock().unwrap() = (true, true);
        fake.unmounted.store(true, Ordering::SeqCst);
        assert_eq!((e.ensure_ready(), e.ensure_ready()), (Ok(()), Ok(())));
        assert_eq!(fake.starts.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn the_stop_fallback_ends_only_duckys_own_distro() {
        assert_eq!(own_distro_end_args("uefn-ducky-1a2b"), ["--terminate".to_string(), "podman-uefn-ducky-1a2b".to_string()]);
        let source = include_str!("engine.rs");
        let stop = &source[source.find("    fn stop(&self) -> VmResult<()> {\n        match self.os").unwrap()..];
        let stop = &stop[..stop.find("\n    }\n").unwrap()];
        assert!(stop.contains("own_distro_end_args(&self.machine)"), "{stop}");
        assert!(!["shutdown", "--unregister"].iter().any(|bad| stop.contains(bad)), "{stop}");
    }

    #[test]
    fn a_new_pin_switches_an_idle_machine_once() {
        let (e, fake, dir) = pinned_engine("idle");
        assert_eq!(e.ensure_ready(), Ok(()));
        assert_eq!(*fake.up_log.lock().unwrap(), ["stop", "start 5.5.1", "info 5.5.1"]);
        assert_eq!(recorded(&dir), "5.5.1");
        assert_eq!(fake.switches.load(Ordering::SeqCst), 1, "the new client is used from now on");
        assert_eq!(fake.starts.load(Ordering::SeqCst), 1, "one full start: the folder and the firewall are back");
        assert_eq!(e.engine_update(), "");
        // Already on the pin: the next call moves nothing.
        assert_eq!(e.ensure_ready(), Ok(()));
        assert_eq!(fake.up_log.lock().unwrap().len(), 3);
        assert_eq!(fake.switches.load(Ordering::SeqCst), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_busy_machine_keeps_its_client_and_says_why() {
        let (e, fake, dir) = pinned_engine("busy");
        fake.up_busy.store(true, Ordering::SeqCst);
        assert_eq!(e.ensure_ready(), Ok(()), "never an error that blocks work");
        assert!(fake.up_log.lock().unwrap().is_empty(), "the machine is not touched");
        assert_eq!(recorded(&dir), "5.4.0");
        assert!(e.engine_update().contains("Sandbox work is running"), "{}", e.engine_update());
        let shown = e.upgrade().expect("the tab hears of it");
        assert_eq!((shown["state"].as_str(), shown["from_version"].as_str(), shown["to_version"].as_str()), (Some("waiting"), Some("5.4.0"), Some("5.5.1")));
        *fake.ps.lock().unwrap() = r#"[{"Id":"a","Names":["web"],"State":"running"},{"Id":"b","Names":["db"],"State":"running"}]"#.into();
        assert_eq!(e.ensure_ready(), Ok(()));
        assert_eq!(e.upgrade().unwrap()["detail"], "2 containers run");
        // Once idle, the next call moves it and the note clears.
        fake.up_busy.store(false, Ordering::SeqCst);
        assert_eq!(e.ensure_ready(), Ok(()));
        assert_eq!(recorded(&dir), "5.5.1");
        assert_eq!(e.engine_update(), "");
        assert_eq!(e.upgrade(), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_failed_switch_goes_on_with_the_old_client() {
        let (e, fake, dir) = pinned_engine("failed");
        fake.up_bad.lock().unwrap().push("5.5.1".into());
        assert_eq!(e.ensure_ready(), Ok(()));
        assert_eq!(fake.up_log.lock().unwrap().last().unwrap(), "start 5.4.0", "back on the old client");
        assert_eq!(recorded(&dir), "5.4.0");
        assert_eq!(fake.switches.load(Ordering::SeqCst), 0);
        let note = e.engine_update();
        assert!(note.contains("5.5.1") && note.contains("kept engine 5.4.0"), "{note}");
        // The next checks leave the machine alone: a client that failed is not tried again.
        let tried = fake.up_log.lock().unwrap().len();
        assert_eq!(e.ensure_ready(), Ok(()));
        assert_eq!(fake.up_log.lock().unwrap().len(), tried);
        assert_eq!(e.engine_update(), note, "and still say why");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unconnected_recovery_waits_when_volumes_exist() {
        let one = || Some(vec!["ducky-vol-a".to_string()]);
        assert!(!recovery_ok(None, one));
        assert!(recovery_ok(None, || Some(Vec::new())));
        assert!(recovery_ok(Some(|names| names == ["ducky-vol-a"]), one), "a connected check decides, for these very volumes");
        assert!(!recovery_ok(Some(|_| false), one));
        assert!(recovery_ok(Some(|_| false), || Some(Vec::new())), "no data, nothing to risk");
        assert!(!recovery_ok(Some(|_| true), || None), "nobody could list them: the update waits");
        assert_eq!(ducky_volumes(r#"[{"Name":"ducky-vol-chat-a-db"},{"Name":"other"}]"#), Some(vec!["ducky-vol-chat-a-db".to_string()]));
        assert_eq!((ducky_volumes(r#"[{"Name":"other"}]"#), ducky_volumes(""), ducky_volumes("oops")), (Some(Vec::new()), Some(Vec::new()), None));

        let (e, fake, dir) = pinned_engine("volumes");
        fake.up_volumes.store(true, Ordering::SeqCst);
        assert_eq!(e.ensure_ready(), Ok(()));
        assert!(fake.up_log.lock().unwrap().is_empty());
        assert_eq!(recorded(&dir), "5.4.0");
        assert!(e.engine_update().contains("no verified recovery copy"), "{}", e.engine_update());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_engine_tells_the_inventory_on_start_and_stop() {
        let source = include_str!("engine.rs");
        let code = &source[..source.find("\npub(crate) mod tests {").expect("the tests module")];
        let between = |from: &str, to: &str| {
            let at = code.find(from).unwrap_or_else(|| panic!("{from}"));
            &code[at..at + code[at..].find(to).unwrap_or_else(|| panic!("{to} after {from}"))]
        };
        assert_eq!(code.matches("inv.restart()").count(), 1, "one restart call");
        assert_eq!(code.matches("inv.set_engine(EngineState::Sleeping)").count(), 1, "one sleeping call");
        // The start path: the ready worker, after a good set-up or start.
        let ready = between("pub fn ensure_ready", "pub fn stop_if_idle");
        let good = ready.find("if out.is_ok()").expect("a good start");
        assert!(ready[good..].find("me.inventory_restarted()").is_some(), "restart after the machine started");
        // Both stops go through stop_if, which marks the rows saved only after a real stop.
        let stop_if = between("fn stop_if(", "impl Health for VmEngine");
        let stopped = stop_if.find("let out = self.driver.stop();").expect("the stop");
        assert!(stop_if.find("self.inventory_sleeping()").is_some_and(|at| at > stopped));
        assert!(between("pub fn stop_if_idle", "pub fn check_left_running").contains("self.stop_if("));
        assert!(between("pub fn stop_now", "fn stop_if(").contains("self.stop_if("));
        // Never builds an engine or probes: only `shared()` and the two short calls.
        assert!(between("fn inventory(&self)", "fn inventory_restarted").contains("inventory::shared()"));
    }

    #[test]
    fn a_start_or_a_running_machine_shows_the_rows_awake() {
        let (e, _fake) = engine(Duration::ZERO, Duration::from_secs(10));
        let (inv, _probe, _t) = crate::sandbox::inventory::tests::setup(EngineState::Ready, 2);
        let shared = Arc::clone(&inv);
        assert!(e.inventory_source.set(Box::new(move || Some(Arc::clone(&shared)))).is_ok());
        // A new inventory knows nothing yet: sleeping, as the tab saw it after sandbox_vm_start.
        assert_eq!(inv.engine(), EngineState::Sleeping);
        // First set-up and start (the worker thread).
        assert_eq!(e.ensure_ready(), Ok(()));
        assert_eq!(inv.engine(), EngineState::Ready, "the start told the rows");
        // Already running (another Ducky or an earlier run started it): said too.
        inv.set_engine(EngineState::Sleeping);
        assert_eq!(e.ensure_ready(), Ok(()));
        assert_eq!(inv.engine(), EngineState::Ready, "a running machine told the rows");
    }

    #[test]
    fn a_stop_marks_the_rows_saved() {
        let (e, _fake) = engine(Duration::ZERO, Duration::from_secs(10));
        let (inv, _probe, _t) = crate::sandbox::inventory::tests::setup(EngineState::Ready, 2);
        inv.set_engine(EngineState::Ready);
        let shared = Arc::clone(&inv);
        assert!(e.inventory_source.set(Box::new(move || Some(Arc::clone(&shared)))).is_ok());
        assert_eq!(e.ensure_ready(), Ok(()));
        assert_eq!(inv.engine(), EngineState::Ready);
        // The tab's stop (shutdown path).
        assert!(e.stop_now());
        assert_eq!(inv.engine(), EngineState::Sleeping, "rows show as saved");
        // Started again, then the idle stop.
        inv.set_engine(EngineState::Ready);
        assert_eq!(e.ensure_ready(), Ok(()));
        assert!(e.stop_if_idle(later(601)));
        assert_eq!(inv.engine(), EngineState::Sleeping);
        // A stop that did not happen (still held) leaves the state alone.
        inv.set_engine(EngineState::Ready);
        assert_eq!(e.ensure_ready(), Ok(()));
        let _hold = e.hold();
        assert!(!e.stop_if_idle(later(3600)));
        assert_eq!(inv.engine(), EngineState::Ready);
    }

    fn later(secs: u64) -> Instant {
        Instant::now() + Duration::from_secs(secs)
    }

    const STACK: &str = r#"[{"Names":["web-1"],"State":"running","Labels":{"com.docker.compose.project":"shop"}}]"#;
    const BOXES: &str = r#"[{"Names":["ducky-box-chat-a"],"State":"running","Labels":{"ducky.box":"1"}},
                           {"Names":["other"],"State":"running","Labels":{"ducky.box":"1"}},
                           {"Names":["ducky-box-b"],"State":"running","Labels":null}]"#;

    #[test]
    fn two_callers_set_up_once() {
        let (e, fake) = engine(Duration::from_millis(200), Duration::from_secs(10));
        let callers: Vec<_> = (0..2)
            .map(|_| {
                let e = Arc::clone(&e);
                std::thread::spawn(move || e.ensure_ready())
            })
            .collect();
        for c in callers {
            assert_eq!(c.join().unwrap(), Ok(()));
        }
        assert_eq!(fake.set_up.load(Ordering::SeqCst), 1);
        assert_eq!(fake.starts.load(Ordering::SeqCst), 0, "set-up already started it");
        assert_eq!(e.ensure_ready(), Ok(()));
        assert_eq!(fake.set_up.load(Ordering::SeqCst), 1);
    }

    /// A stopped machine whose start and stop take `power`; callers have 30 ms of patience.
    fn slow_power(power: Duration) -> (Arc<VmEngine>, Arc<FakeDriver>) {
        let (e, fake) = engine(Duration::ZERO, Duration::from_millis(30));
        no_inventory(&e);
        *fake.state.lock().unwrap() = (true, false);
        *fake.slow_power.lock().unwrap() = power;
        (e, fake)
    }

    #[test]
    fn a_job_waits_for_the_wake_and_a_plain_caller_is_still_told_to_come_back() {
        let (e, fake) = slow_power(Duration::from_millis(400));
        // A plain caller (the Sandbox tab) keeps its short answer.
        assert!(matches!(e.ensure_ready(), Err(VmError::Refused { reason, .. }) if reason == STARTING));
        // A job joins that same start and runs when it ends.
        assert_eq!(e.ensure_ready_for_job(Duration::from_secs(20), &|| true), Ok(()));
        assert_eq!(fake.starts.load(Ordering::SeqCst), 1, "one start for both callers");
        // The wait is bounded: past it the job hears the same come-back answer.
        let (e, _fake) = slow_power(Duration::from_millis(600));
        assert!(matches!(e.ensure_ready_for_job(Duration::from_millis(100), &|| true), Err(VmError::Refused { reason, fix }) if reason == STARTING && fix == TRY_AGAIN));
        // A cancelled job stops waiting within a slice, long before the start ends.
        let (e, _fake) = slow_power(Duration::from_secs(3));
        let asked = Instant::now();
        assert!(matches!(e.ensure_ready_for_job(Duration::from_secs(20), &|| asked.elapsed() < Duration::from_millis(100)), Err(VmError::Refused { .. })));
        assert!(asked.elapsed() < Duration::from_secs(2), "{:?}", asked.elapsed());
    }

    #[test]
    fn only_the_job_that_makes_its_own_machine_waits_for_the_set_up() {
        let slow = || engine(Duration::from_millis(400), Duration::from_millis(30));
        let (shared, _fake) = slow();
        assert!(matches!(shared.ensure_ready_for_job(Duration::from_secs(20), &|| true), Err(VmError::Refused { fix, .. }) if fix == TRY_AGAIN));
        let (own, fake) = slow();
        assert_eq!(own.ensure_made_for_job(Duration::from_secs(20), &|| true), Ok(()));
        assert_eq!((fake.set_up.load(Ordering::SeqCst), own.state()), (1, EngineState::Ready));
        // Bounded, and over with the job.
        let (own, _fake) = slow();
        assert!(matches!(own.ensure_made_for_job(Duration::from_millis(100), &|| true), Err(VmError::Refused { fix, .. }) if fix == TRY_AGAIN));
        let (own, _fake) = slow();
        assert!(matches!(own.ensure_made_for_job(Duration::from_secs(20), &|| false), Err(VmError::Refused { .. })));
    }

    #[test]
    fn a_job_hears_why_the_wake_failed() {
        let (e, fake) = slow_power(Duration::from_millis(200));
        *fake.start_fails.lock().unwrap() = Some("WSL would not start".into());
        match e.ensure_ready_for_job(Duration::from_secs(20), &|| true) {
            Err(VmError::Refused { reason, .. }) => assert_eq!(reason, "WSL would not start"),
            other => panic!("{other:?}"),
        }
        assert_eq!(fake.starts.load(Ordering::SeqCst), 1, "a failed start is not tried again by the same job");
    }

    #[test]
    fn back_to_back_jobs_probe_a_ready_machine_once_and_a_stop_makes_the_next_look_again() {
        let (e, fake) = slow_power(Duration::ZERO);
        *fake.state.lock().unwrap() = (true, true);
        for _ in 0..4 {
            assert_eq!(e.ensure_ready_for_job(Duration::from_secs(20), &|| true), Ok(()));
        }
        assert_eq!(e.state(), EngineState::Ready);
        assert_eq!(fake.probes.load(Ordering::SeqCst), 1, "a Ready read moments ago stands");
        assert!(e.stop_now());
        let probed = fake.probes.load(Ordering::SeqCst);
        assert_eq!(e.ensure_ready_for_job(Duration::from_secs(20), &|| true), Ok(()));
        assert!(fake.probes.load(Ordering::SeqCst) > probed, "after a stop the machine is looked at again");
        assert_eq!(fake.starts.load(Ordering::SeqCst), 1, "and started");
    }

    /// The open Sandbox tab over a stopped VM ran `podman machine list` about once a second.
    #[test]
    fn a_machine_seen_off_moments_ago_is_not_looked_at_again_and_a_job_still_starts_it() {
        let (e, fake) = slow_power(Duration::ZERO);
        for _ in 0..5 {
            assert_eq!((e.state(), e.known_state()), (EngineState::Sleeping, MachineState::Stopped));
        }
        assert_eq!(fake.probes.load(Ordering::SeqCst), 1, "one look for all of them");
        // Older than that: looked at again.
        e.work.lock().unwrap().off_at = Instant::now().checked_sub(OFF_FRESH);
        assert_eq!(e.state(), EngineState::Sleeping);
        assert_eq!(fake.probes.load(Ordering::SeqCst), 2);
        // A job never takes that word for it, and a start ends it at once.
        assert_eq!(e.ensure_ready_for_job(Duration::from_secs(20), &|| true), Ok(()));
        assert_eq!((fake.starts.load(Ordering::SeqCst), e.state()), (1, EngineState::Ready));
        // A stop too: the machine is looked at, not remembered.
        assert!(e.stop_now());
        let looks = fake.probes.load(Ordering::SeqCst);
        assert_eq!(e.state(), EngineState::Sleeping);
        assert!(fake.probes.load(Ordering::SeqCst) > looks);
    }

    #[test]
    fn a_job_sent_during_a_stop_waits_for_it_and_wakes_the_machine() {
        let (e, fake) = slow_power(Duration::from_millis(300));
        *fake.state.lock().unwrap() = (true, true);
        assert_eq!(e.ensure_ready(), Ok(()));
        let stopper = {
            let e = Arc::clone(&e);
            std::thread::spawn(move || e.stop_now())
        };
        // Wait until the stop holds the engine.
        let asked = Instant::now();
        while e.work.lock().unwrap().job != Some(Job::Stopping) {
            assert!(asked.elapsed() < Duration::from_secs(5), "the stop never began");
            std::thread::sleep(Duration::from_millis(5));
        }
        let looks = fake.probes.load(Ordering::SeqCst);
        assert!(e.stopping() && e.state() == EngineState::Sleeping);
        assert_eq!(fake.probes.load(Ordering::SeqCst), looks, "a look during the stop can boot the machine again");
        assert!(matches!(e.ensure_ready(), Err(VmError::Refused { reason, .. }) if reason == STOPPING), "a plain caller comes back");
        assert_eq!(e.ensure_ready_for_job(Duration::from_secs(20), &|| true), Ok(()), "never 'did not come up' after a stop");
        assert!(stopper.join().unwrap(), "the stop itself finished");
        assert_eq!((fake.stops.load(Ordering::SeqCst), fake.starts.load(Ordering::SeqCst)), (1, 1));
        assert_eq!(e.state(), EngineState::Ready);
    }

    #[test]
    fn a_caller_past_its_patience_is_told_to_come_back() {
        let (e, fake) = engine(Duration::from_millis(400), Duration::from_millis(50));
        no_inventory(&e);
        match e.ensure_ready() {
            Err(VmError::Refused { reason, .. }) => assert!(reason.starts_with(SETTING_UP), "{reason}"),
            other => panic!("{other:?}"),
        }
        std::thread::sleep(Duration::from_millis(600));
        assert_eq!(e.ensure_ready(), Ok(()));
        assert_eq!(fake.set_up.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn progress_names_the_setup_step() {
        let (e, _fake) = engine(Duration::from_millis(400), Duration::from_millis(50));
        no_inventory(&e);
        assert_eq!(e.progress(), "");
        match e.ensure_ready() {
            Err(VmError::Refused { reason, .. }) => assert_eq!(reason, format!("{SETTING_UP} Now: downloading Podman.")),
            other => panic!("{other:?}"),
        }
        assert_eq!(e.progress(), "downloading Podman");
        std::thread::sleep(Duration::from_millis(600));
        assert_eq!(e.progress(), "", "cleared when setup ends");
    }

    #[test]
    fn a_stopped_machine_is_started_not_set_up() {
        let (e, fake) = engine(Duration::ZERO, Duration::from_secs(10));
        *fake.state.lock().unwrap() = (true, false);
        assert_eq!(e.state(), EngineState::Sleeping);
        assert_eq!(fake.starts.load(Ordering::SeqCst), 0, "reading the state starts nothing");
        assert_eq!(e.ensure_ready(), Ok(()));
        assert_eq!((fake.set_up.load(Ordering::SeqCst), fake.starts.load(Ordering::SeqCst)), (0, 1));
    }

    #[test]
    fn a_hold_through_the_engine_port_keeps_the_machine_up() {
        let (e, _fake) = engine(Duration::ZERO, Duration::from_secs(10));
        let held = Commands::hold(&e);
        assert_eq!(e.idle.holds(), 1, "Arc<VmEngine>'s port hold is a real idle hold");
        drop(held);
        assert_eq!(e.idle.holds(), 0);
    }

    #[test]
    fn a_held_machine_is_not_stopped_and_an_idle_one_is() {
        let (e, fake) = engine(Duration::ZERO, Duration::from_secs(10));
        assert!(!e.stop_now(), "never used: nothing to stop");
        assert_eq!(e.ensure_ready(), Ok(()));
        let hold = e.hold();
        assert!(!e.stop_if_idle(later(3600)), "held");
        assert_eq!(fake.stops.load(Ordering::SeqCst), 0);
        drop(hold);
        assert!(!e.stop_if_idle(later(60)), "only a minute idle");
        assert!(e.stop_if_idle(later(601)));
        assert_eq!(fake.stops.load(Ordering::SeqCst), 1);
        assert!(!e.stop_if_idle(later(1200)), "already stopped");
        assert_eq!(fake.stops.load(Ordering::SeqCst), 1);
        // Used again, then the app closes: shutdown stops it even while held.
        assert_eq!(e.ensure_ready(), Ok(()));
        let _held = e.hold();
        assert!(e.stop_now());
        assert_eq!(fake.stops.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn a_running_stack_keeps_the_machine_up() {
        let (e, fake) = engine(Duration::ZERO, Duration::from_secs(10));
        assert_eq!(e.ensure_ready(), Ok(()));
        *fake.ps.lock().unwrap() = STACK.into();
        assert!(!e.stop_if_idle(later(60)), "not idle yet");
        assert_eq!(fake.ps_asked.load(Ordering::SeqCst), 0, "ps is only asked once idle");
        assert!(!e.stop_if_idle(later(601)));
        assert_eq!(fake.ps_asked.load(Ordering::SeqCst), 1);
        assert!(!e.stop_if_idle(later(900)), "asked again only one idle time later");
        assert_eq!(fake.ps_asked.load(Ordering::SeqCst), 1);
        // The stack ends: the next idle time stops the machine.
        *fake.ps.lock().unwrap() = "[]".into();
        assert!(e.stop_if_idle(later(1202)));
        assert_eq!((fake.ps_asked.load(Ordering::SeqCst), fake.stops.load(Ordering::SeqCst)), (2, 1));
    }

    #[test]
    fn a_stack_call_holds_the_machine_while_its_containers_stop() {
        let (e, fake) = engine(Duration::ZERO, Duration::from_secs(10));
        assert_eq!(e.ensure_ready(), Ok(()));
        // `down` in progress: the stack's container is stopping, so it no longer holds.
        *fake.ps.lock().unwrap() = r#"[{"Names":["web-1"],"State":"stopping","Labels":{"com.docker.compose.project":"shop"}}]"#.into();
        let call = e.hold();
        assert!(!e.stop_if_idle(later(3600)), "the stack call holds the machine");
        assert_eq!(fake.stops.load(Ordering::SeqCst), 0);
        drop(call);
        assert!(e.stop_if_idle(later(3600) + Duration::from_secs(601)), "an idle time after the call it stops");
        // Every stack tool goes through `stack_call` (and its `stack_call_with`), and its runner has
        // the hold (stacks.rs `the_vm_stays_up_while_compose_is_on_its_way_into_it`) until it returns.
        let tools = include_str!("../tools.rs");
        let call = &tools[tools.find("fn stack_call_with(").unwrap()..tools.find("async fn stack_tool(").unwrap()];
        assert!(call.find("stacks::live_runner(&me.chat)").unwrap() < call.find("f(&ctx").unwrap() && call.contains("runner: &runner"));
    }

    #[test]
    fn held_by_reads_each_container_kind() {
        let none = HashSet::new();
        let (born, run) = (1000, "77-live");
        let held = |ps: &str| held_by(ps, born, run, &none);
        // A chat's box exactly as `guest::run_args` makes it (the CI row that held the VM).
        let real_box = r#"[{"Id":"b1","Names":["ducky-walls-live-chat"],"State":"running","StartedAt":2000,"Labels":{"ducky.chat":"walls-live-chat","ducky.image":"ducky-box:d66450a12fa0","ducky.mounts":"ae14","ducky.caps":"a320"}}]"#;
        assert!(held(real_box).is_empty(), "an idle box never holds the VM");
        let labelled_box = r#"[{"Id":"b2","Names":["ducky-chat"],"State":"running","StartedAt":2000,"Labels":{"ducky.box":"1"}}]"#;
        assert!(held(labelled_box).is_empty());
        // Work in an image built on the box has its label too, and still holds.
        for work in [r#""ducky.run":"77-live""#, r#""com.docker.compose.project":"shop""#, r#""ducky.container":"web""#] {
            let row = format!(r#"[{{"Id":"w","Names":["web-1"],"State":"running","StartedAt":2000,"Labels":{{"ducky.box":"1",{work}}}}}]"#);
            assert_eq!(held(&row).len(), 1, "{work}");
        }
        // A person's container whose name only starts like Ducky's is no box.
        assert_eq!(held(r#"[{"Id":"p","Names":["ducky-boxer"],"State":"running","StartedAt":2000}]"#).len(), 1);
        // This run's image run holds; a gone backend's does not.
        let run_row = |owner: &str| format!(r#"[{{"Id":"r1","Names":["ducky-chat-run-1"],"State":"running","StartedAt":2000,"Labels":{{"ducky.chat":"chat","ducky.run":"{owner}"}}}}]"#);
        assert_eq!(held(&run_row(run)).len(), 1);
        assert!(held(&run_row("9-gone")).is_empty());
        // A saved container or a stack service (no run label): by its start time.
        let saved = |started: u64| format!(r#"[{{"Id":"s1","Names":["ducky-chat-web"],"State":"running","StartedAt":{started},"Labels":{{"ducky.chat":"chat","ducky.container":"web"}}}}]"#);
        assert_eq!(held(&saved(2000)).len(), 1, "this run's");
        assert!(held(&saved(500)).is_empty(), "an earlier run's");
        // Stopped containers never hold.
        assert!(held(r#"[{"Id":"x","Names":["ducky-chat-run-2"],"State":"exited","StartedAt":2000}]"#).is_empty());
    }

    #[test]
    fn a_crashed_backends_labelled_run_is_an_orphan_whatever_its_start_time() {
        let row = |run: &str, started: u64| format!(r#"[{{"Id":"c1","Names":["ducky-chat-1-run-1"],"State":"running","StartedAt":{started},"Labels":{{"ducky.run":"{run}"}}}}]"#);
        let none = HashSet::new();
        // Started after this process reached for the VM (walls_live's long-lived process), by
        // another backend that was killed: an orphan, so the idle stop ends it with the machine.
        assert!(held_by(&row("4242-dead", 2000), 1000, "77-live", &none).is_empty());
        // This run's own image run holds, started before or after `born`.
        assert_eq!(held_by(&row("77-live", 2000), 1000, "77-live", &none), [("ducky-chat-1-run-1".to_string(), "started by this run")]);
        assert_eq!(held_by(&row("77-live", 10), 1000, "77-live", &none).len(), 1);
        // Adopted on purpose (Recovery): held even with another run's label.
        assert_eq!(held_by(&row("4242-dead", 10), 1000, "77-live", &HashSet::from(["c1".to_string()])).len(), 1);
        // Unlabelled (saved containers, stacks): the start-time rule as before.
        let plain = r#"[{"Id":"c2","Names":["ducky-x"],"State":"running","StartedAt":2000}]"#;
        assert_eq!(held_by(plain, 1000, "77-live", &none).len(), 1);
        assert!(held_by(plain, 3000, "77-live", &none).is_empty());
        assert!(run_id().starts_with(&format!("{}-", std::process::id())));

        // The engine: another run's container no longer keeps the machine up.
        let (e, fake) = engine(Duration::ZERO, Duration::from_secs(10));
        assert_eq!(e.ensure_ready(), Ok(()));
        *fake.ps.lock().unwrap() = row("4242-dead", born() + 5);
        assert!(e.stop_if_idle(later(601)), "a gone backend's run: the idle stop ends it");
        assert_eq!(fake.stops.load(Ordering::SeqCst), 1);
        let (e, fake) = engine(Duration::ZERO, Duration::from_secs(10));
        assert_eq!(e.ensure_ready(), Ok(()));
        *fake.ps.lock().unwrap() = row(run_id(), born() + 5);
        assert!(!e.stop_if_idle(later(601)), "this run's own keeps it up");
        assert_eq!(e.idle_report()["held"][0][1], "started by this run");
    }

    #[test]
    fn podmans_started_at_is_read_in_each_of_its_forms() {
        let t = 1_797_500_000u64; // 2026-12-17T09:33:20Z
        assert_eq!(started_at(&serde_json::json!(t)), Some(t));
        assert_eq!(started_at(&serde_json::json!(t * 1_000_000_000)), Some(t), "nanoseconds");
        assert_eq!(started_at(&serde_json::json!(t.to_string())), Some(t));
        assert_eq!(started_at(&serde_json::json!("2026-12-17T09:33:20Z")), Some(t));
        assert_eq!(started_at(&serde_json::json!("2026-12-17T09:33:20.123456789Z")), Some(t));
        assert_eq!(started_at(&serde_json::json!("2026-12-17T10:33:20+01:00")), Some(t));
        assert_eq!(started_at(&serde_json::json!("2026-12-17 09:33:20.5 +0000 UTC")), Some(t), "Go's time.String");
        assert_eq!(started_at(&serde_json::json!("1970-01-01T00:00:00Z")), Some(0));
        for unread in [serde_json::json!(null), serde_json::json!("soon"), serde_json::json!("2026-12-17T08:53:20 CET")] {
            assert_eq!(started_at(&unread), None, "{unread}");
        }
        // A date string from before `born` no longer reads as unknown (held forever).
        let row = |started: &str| format!(r#"[{{"Id":"c1","Names":["ducky-chat-1-run-1"],"State":"running","StartedAt":"{started}"}}]"#);
        let none = HashSet::new();
        assert_eq!(holding_containers(&row("2026-12-17T09:33:20Z"), t + 60, &none), 0, "an earlier run's");
        assert_eq!(holding_containers(&row("2026-12-17T09:33:20Z"), t - 60, &none), 1, "this run's");
        assert_eq!(holding_containers(&row("whenever"), t + 60, &none), 1, "unknown is still held");
    }

    #[test]
    fn a_container_an_earlier_run_left_behind_does_not_keep_the_machine_up() {
        // A killed backend's `sleep 3600` image run, and the same started by this run.
        let row = |started: u64| format!(r#"[{{"Id":"c1","Names":["ducky-chat-1-run-1"],"State":"running","StartedAt":{started},"Labels":{{"ducky.chat":"chat-1"}}}}]"#);
        let (left, live, none) = (row(999), row(1000), HashSet::new());
        assert_eq!((working_containers(&left), holding_containers(&left, 1000, &none)), (1, 0), "running, but nobody's");
        assert_eq!(holding_containers(&live, 1000, &none), 1);
        assert_eq!(holding_containers(STACK, 1000, &none), 1, "no start time: unknown is not orphaned");
        assert_eq!(holding_containers(&left, 1000, &HashSet::from(["c1".to_string()])), 1, "adopted by a chat of this run");
        assert_eq!(holding_containers(BOXES, 0, &none), 0);

        let (e, fake) = engine(Duration::ZERO, Duration::from_secs(10));
        assert_eq!(e.ensure_ready(), Ok(()));
        *fake.ps.lock().unwrap() = row(born() + 5);
        assert!(!e.stop_if_idle(later(601)), "a live owner's container keeps the machine up");
        *fake.ps.lock().unwrap() = row(born() - 60);
        assert!(e.stop_if_idle(later(1202)), "an earlier run's does not: the idle stop ends it");
        assert_eq!(fake.stops.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn idle_boxes_do_not() {
        assert_eq!(working_containers(BOXES), 0);
        assert_eq!(working_containers(STACK), 1);
        assert_eq!(working_containers(r#"[{"Names":["web"],"State":"exited"}]"#), 0);
        assert_eq!(working_containers("not json"), 0);
        let (e, fake) = engine(Duration::ZERO, Duration::from_secs(10));
        assert_eq!(e.ensure_ready(), Ok(()));
        *fake.ps.lock().unwrap() = BOXES.into();
        assert!(e.stop_if_idle(later(601)));
        assert_eq!(fake.stops.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_guard_restarts_the_idle_time() {
        let (e, fake) = engine(Duration::ZERO, Duration::from_secs(10));
        e.set_idle_time(Duration::from_millis(300));
        assert_eq!(e.ensure_ready(), Ok(()));
        // Two thirds idle, then a hold: the idle time counts again from its drop.
        std::thread::sleep(Duration::from_millis(200));
        drop(e.hold());
        let dropped = Instant::now();
        // Past the first use's idle time, inside the hold's.
        assert!(!e.stop_if_idle(dropped + Duration::from_millis(200)));
        assert!(e.stop_if_idle(dropped + Duration::from_millis(301)));
        assert_eq!(fake.stops.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn the_idle_time_comes_from_the_setting() {
        // `sandbox_idle_stop_minutes: 30`, as `settings::load(...).idle_stop` gives it.
        let (e, fake) = engine(Duration::ZERO, Duration::from_secs(10));
        e.set_idle_time(Duration::from_secs(30 * 60));
        assert_eq!(e.ensure_ready(), Ok(()));
        assert!(!e.stop_if_idle(later(11 * 60)), "ten minutes is not the setting");
        assert!(e.stop_if_idle(later(31 * 60)));
        assert_eq!(fake.stops.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_machine_left_running_gets_the_idle_timer() {
        let (e, fake) = engine(Duration::ZERO, Duration::from_secs(10));
        fake.folder.store(true, Ordering::SeqCst);
        *fake.state.lock().unwrap() = (true, true); // an earlier run left it up
        assert!(!e.stop_if_idle(later(3600)), "unknown to this run until checked");
        let t = later(0);
        assert!(e.check_left_running(t));
        assert!(!e.stop_if_idle(t + Duration::from_secs(300)));
        assert!(e.stop_if_idle(t + Duration::from_secs(601)));
        assert_eq!(fake.stops.load(Ordering::SeqCst), 1);
    }

    /// walls vm-soak-idle-24.04: used 11 s after start-up, looked at 60 s after it, gone 666 s
    /// after the last use (660 s allowed): the look had started its idle time again.
    #[test]
    fn a_machine_this_run_uses_is_not_a_left_running_one() {
        let (e, fake) = engine(Duration::ZERO, Duration::from_secs(10));
        fake.folder.store(true, Ordering::SeqCst);
        assert_eq!(e.ensure_ready(), Ok(()));
        let used = Instant::now();
        let probes = fake.probes.load(Ordering::SeqCst);
        assert!(!e.check_left_running(used + Duration::from_secs(50)), "this run's own machine");
        assert_eq!(fake.probes.load(Ordering::SeqCst), probes, "and not looked at");
        assert!(e.stop_if_idle(used + Duration::from_secs(600)), "idle counts from the last use");
        // Stopped by this run, then up again without it: left running, as at start-up.
        *fake.state.lock().unwrap() = (true, true);
        assert!(e.check_left_running(used + Duration::from_secs(700)));
        assert!(!e.stop_if_idle(used + Duration::from_secs(1299)));
        assert!(e.stop_if_idle(used + Duration::from_secs(1300)));
    }

    #[test]
    fn nothing_is_asked_when_podman_was_never_set_up() {
        let (e, fake) = engine(Duration::ZERO, Duration::from_secs(10));
        assert!(!e.check_left_running(Instant::now()));
        assert_eq!(fake.probes.load(Ordering::SeqCst), 0, "no state probe without Ducky's Podman folder");
        assert!(!e.stop_if_idle(later(3600)));
        assert_eq!((fake.ps_asked.load(Ordering::SeqCst), fake.stops.load(Ordering::SeqCst)), (0, 0));
    }
}
