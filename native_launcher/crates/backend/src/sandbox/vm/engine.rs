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

mod driver;
mod machine_state;
mod start_lock;

pub use driver::*;
pub use machine_state::*;
pub(super) use start_lock::*;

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
        let known = self.as_known(self.state_looked());
        // A Ducky opened while the last one's close still stops the machine has no sure state of
        // its own yet: the machine is on its way down, and a job waits the stop out under the
        // start lock, then wakes it. Said as refused, the person was told the VM is not ready.
        if matches!(known, MachineState::Unknown) && self.driver.bringing_up_elsewhere() {
            return EngineState::Sleeping;
        }
        known.engine_state()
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

/// This module's code without its tests, for the tests that read it.
#[cfg(test)]
pub(super) const SOURCE: &str =
    concat!(include_str!("engine/start_lock.rs"), include_str!("engine/machine_state.rs"), include_str!("engine/driver.rs"), include_str!("engine.rs"));

#[cfg(test)]
pub(crate) mod tests;
