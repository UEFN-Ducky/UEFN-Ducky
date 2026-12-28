//! Sandbox walls (`backend/sandbox/walls`): the OS-enforced fence around what a sandbox
//! starts. This file is the interface every wall author builds against: the versioned
//! [`Policy`], the [`CommandSpec`] / [`Inherit`] / [`GitGrant`] / [`Os`] input shapes, the
//! native self-test result ([`Probe`]), the chosen [`Level`], the launch shape
//! ([`WrapSpec`]) and the per-OS [`Adapter`].
//!
//! There is no unwalled fallback: a sandbox run with no registered adapter for this OS
//! is refused ([`adapter_for`]), and a failed native self-test picks Ducky's Linux VM only
//! when every VM requirement holds ([`select`]), else [`Level::Missing`] with the fix.
//!
//! [`connect`] plugs the walls into everything that starts a program in a sandbox folder
//! (programs, MCP sessions, terminals, the relay) and hands [`rules`] to the wrapper; call it
//! once at startup. Until then every sandbox path is refused with `wrapper::NO_RULES`.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

// Every file under `walls/` is one of these; `every_walls_file_is_a_declared_module` checks.
pub mod bwrap; // the AppImage's bubblewrap first on MXC's PATH (S5.3)
pub mod denials; // what a traced run's walls denied (S3.9)
pub mod drives; // a drive letter per walled Windows sandbox (S1.18b)
pub mod environment; // secrets out of the walled child's environment (S2.7)
pub mod git; // a sandbox's worktree grants (S3.2)
pub mod git_command; // Ducky's own git in a sandbox folder, walled or in the VM box (S3.8, S6.10)
pub mod handles; // only stdio passes into the walls (S2.10)
pub mod helper; // the `sandbox-exec` helper (S2.3)
pub mod level; // this machine's level and its self-test (S2.2)
pub mod linux; // Linux rules (S5.1)
pub mod macos; // macOS rules (S4.1)
pub mod policy; // rules JSON and the MXC request (S2.4)
pub mod quote; // MXC commandLine quoting (S2.6)
pub mod toolchains; // read-only toolchain grants (S2.8)
pub mod windows; // Windows rules (S3.1)
pub mod wrapper; // one wrapper decision for every start (S2.9)

/// The rules format this build reads and writes. A policy with any other `v` is refused.
pub const POLICY_VERSION: u32 = 1;

/// Whether walled code may reach the host's own loopback (S1.6).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Loopback {
    Closed,
    Open,
}

/// One sandbox's rules, as passed to the walled child in `DUCKY_WALLS_POLICY`.
/// Unknown fields are refused, so a newer Ducky's rules never half-apply.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Policy {
    pub v: u32,
    /// Collision-checked container ID bound to the full owner and engine.
    pub container: String,
    pub rw: Vec<PathBuf>,
    pub ro: Vec<PathBuf>,
    pub deny: Vec<PathBuf>,
    /// Folders that may be listed but not read.
    pub list: Vec<PathBuf>,
    /// Outbound network allowed by default.
    pub egress: bool,
    /// Inbound connections from the local network allowed.
    pub lan: bool,
    pub loopback: Loopback,
    pub deny_ports: Vec<u16>,
    /// The child may open windows (MXC `ui.disable = !windows`).
    pub windows: bool,
    pub env_keep: Vec<String>,
    pub pidfile: Option<PathBuf>,
    /// Record denials (MXC `processContainer.captureDenials`).
    pub trace: bool,
}

impl Policy {
    /// Fail closed on a rules version this build does not know.
    pub fn check_version(&self) -> Result<(), String> {
        if self.v == POLICY_VERSION {
            Ok(())
        } else {
            Err(format!(
                "sandbox rules version {} is not supported (this Ducky reads version {POLICY_VERSION}); update Ducky",
                self.v
            ))
        }
    }
}

/// What to start inside the walls.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandSpec {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    /// Passed as `KEY=VALUE`; nothing else is inherited (`inheritDefaultEnv: false`).
    pub env: Vec<(String, String)>,
}

/// What a wrapped child carries over from the launcher (S2.9 `Wrapper::wrap`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Inherit {
    pub env_keep: Vec<String>,
    pub pidfile: Option<PathBuf>,
    pub trace: bool,
}

/// A git repository a sandbox may use: its worktree read-write, the shared repo
/// read-only unless `write`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitGrant {
    pub repo: PathBuf,
    pub worktree: PathBuf,
    pub write: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Os {
    Windows,
    Mac,
    Linux,
}

impl Os {
    /// The OS this build runs on; `None` where Ducky has no walls at all.
    pub fn host() -> Option<Os> {
        if cfg!(target_os = "windows") {
            Some(Os::Windows)
        } else if cfg!(target_os = "macos") {
            Some(Os::Mac)
        } else if cfg!(target_os = "linux") {
            Some(Os::Linux)
        } else {
            None
        }
    }
}

/// What Ducky's Linux VM needs before it can stand in for native walls.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VmReq {
    pub virtualization: bool,
    pub installed: bool,
    pub image: bool,
}

impl VmReq {
    pub fn holds(&self) -> bool {
        self.missing().is_empty()
    }

    pub fn missing(&self) -> Vec<&'static str> {
        let mut out = Vec::new();
        if !self.virtualization {
            out.push("turn on virtualization (VT-x / AMD-V) in the PC's firmware");
        }
        if !self.installed {
            out.push("install Ducky's Linux VM");
        }
        if !self.image {
            out.push("download the VM's sandbox image");
        }
        out
    }
}

/// The request-aware native self-test's answer, plus what the VM fallback needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Probe {
    pub os: Os,
    /// `Err(why)` when the native walls failed their self-test for this policy.
    pub native: Result<(), String>,
    pub vm: VmReq,
}

/// How a sandbox run is fenced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Level {
    /// Walls are switched off: nothing is wrapped.
    Off,
    Native,
    Vm,
    /// No walls available: the run is refused with this fix.
    Missing(String),
}

/// Pick the level from a probe. Native first, the VM only if its requirements hold,
/// else refuse.
pub fn select(walls_on: bool, probe: &Probe) -> Level {
    if !walls_on {
        return Level::Off;
    }
    match &probe.native {
        Ok(()) => Level::Native,
        Err(_) if probe.vm.holds() => Level::Vm,
        Err(why) => Level::Missing(format!(
            "sandbox walls are not available: {why}. To fix: {}",
            probe.vm.missing().join("; ")
        )),
    }
}

/// The process to actually start: `program args…` with `env` added. Keep it (or what it was
/// turned into) until the process exits: on Windows it holds the sandbox's drive letters.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct WrapSpec {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub held: Leases,
}

impl WrapSpec {
    /// `key`'s value in `env` (the last one wins, as when it is started).
    pub fn var(&self, key: &str) -> Option<&str> {
        self.env.iter().rev().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
    }

    /// The folder the walled program starts in when it isn't the caller's: on the sandbox's letter.
    pub fn cwd(&self) -> Option<PathBuf> {
        self.var(wrapper::CWD_ENV).map(PathBuf::from)
    }

    /// [`REASSERT`]'s values, to set again inside the walls (empty off Windows letters).
    pub fn reassert(&self) -> Vec<(String, String)> {
        if self.held.letters().is_none() {
            return Vec::new();
        }
        REASSERT.iter().filter_map(|key| self.var(key).map(|value| (key.to_string(), value.to_string()))).collect()
    }
}

/// The drive letters a walled start holds (Windows). Clones share them; the last one dropped
/// gives them back.
#[derive(Clone, Default)]
pub struct Leases(Option<std::sync::Arc<Held>>);

impl Leases {
    pub fn letters(&self) -> Option<windows::Letters> {
        self.0.as_ref().and_then(|held| held.letters())
    }
}

impl std::fmt::Debug for Leases {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Leases({:?})", self.letters())
    }
}

/// Two starts are the same when they name the same letters.
impl PartialEq for Leases {
    fn eq(&self, other: &Self) -> bool {
        self.letters() == other.letters()
    }
}

impl Eq for Leases {}

/// S2.9's name for the launch shape.
pub type Wrap = WrapSpec;

/// One OS's walls.
pub trait Adapter: Send + Sync {
    fn os(&self) -> Os;
    /// The request-aware self-test: can this policy be enforced here right now?
    fn probe(&self, policy: &Policy) -> Result<(), String>;
    /// The launch that runs `cmd` inside `policy`'s walls.
    fn wrap(&self, cmd: &CommandSpec, inherit: &Inherit, policy: &Policy) -> Result<WrapSpec, String>;
}

/// The production adapters: this host's own walls only. Private: only the test harness can
/// fake one, and an OS with no entry refuses every sandbox run.
#[cfg(target_os = "windows")]
static REGISTERED: &[&dyn Adapter] = &[&Native(Os::Windows)];
#[cfg(target_os = "macos")]
static REGISTERED: &[&dyn Adapter] = &[&Native(Os::Mac)];
#[cfg(target_os = "linux")]
static REGISTERED: &[&dyn Adapter] = &[&Native(Os::Linux)];
#[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
static REGISTERED: &[&dyn Adapter] = &[];

/// The registered adapter for `os`, or a refusal.
pub fn adapter_for(os: Os) -> Result<&'static dyn Adapter, String> {
    adapter_in(REGISTERED, os)
}

fn adapter_in<'a>(registry: &[&'a dyn Adapter], os: Os) -> Result<&'a dyn Adapter, String> {
    registry
        .iter()
        .copied()
        .find(|a| a.os() == os)
        .ok_or_else(|| format!("no sandbox walls are registered for {os:?}; sandbox runs are refused"))
}

// ---- the production walls ------------------------------------------------------------------

/// The OS's own walls through MXC: Windows ProcessContainer, macOS Seatbelt, Linux bubblewrap.
struct Native(Os);

impl Adapter for Native {
    fn os(&self) -> Os {
        self.0
    }

    /// The request-aware probe: our real request for `policy` must build, and MXC must say
    /// this host can hold it. `level` then runs one walled no-op through the helper.
    fn probe(&self, policy: &Policy) -> Result<(), String> {
        let dir = policy.rw.first().cloned().unwrap_or_else(std::env::temp_dir);
        let req = policy::request(self.0, policy, &level::no_op(self.0, &dir))?;
        host_probe(self.0, &req)
    }

    /// `<this exe> sandbox-exec -- program args…` with the rules; a policy that won't load or
    /// build a request is refused here, before anything is spawned.
    fn wrap(&self, cmd: &CommandSpec, inherit: &Inherit, policy: &Policy) -> Result<WrapSpec, String> {
        policy::to_json(policy)?;
        policy::request(self.0, policy, cmd)?;
        let exe = std::env::current_exe().map_err(|e| format!("Ducky could not find its own program: {e}"))?;
        let mut argv = vec![cmd.program.display().to_string()];
        argv.extend(cmd.args.iter().cloned());
        let wrapper = wrapper::Wrapper::plain(exe, policy.clone());
        Ok(wrapper.wrap(&argv, &inherit.env_keep, inherit.pidfile.clone(), inherit.trace))
    }
}

#[cfg(target_os = "windows")]
fn host_probe(_os: Os, req: &mxc_sdk::v1::ContainerRequest) -> Result<(), String> {
    let out = mxc_sdk::v1::probe(Some(req)).map_err(|e| e.to_string())?;
    windows_verdict(out.tier, out.error.as_deref())
}

#[cfg(not(target_os = "windows"))]
#[allow(clippy::disallowed_methods)] // sync: the level probe runs on a blocking thread
fn host_probe(os: Os, _req: &mxc_sdk::v1::ContainerRequest) -> Result<(), String> {
    // MXC's request probe is ProcessContainer-only; elsewhere it lists the backends this host
    // runs and the self-test's real launch validates the request.
    let names: Vec<String> = mxc_sdk::v1::available_backends().into_iter().map(|b| b.backend).collect();
    let bundled = os == Os::Linux && bwrap::bundled().and_then(|b| bwrap::bwrap_dir(false, &b)).is_some();
    backend_verdict(os, &names, bundled, &std::fs::read_to_string("/etc/os-release").unwrap_or_default())
}

/// ProcessContainer serves the request when MXC names a tier and no error.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn windows_verdict(tier: Option<&str>, error: Option<&str>) -> Result<(), String> {
    match (tier, error.map(str::trim).filter(|e| !e.is_empty())) {
        (_, Some(error)) => Err(error.to_string()),
        (Some(_), None) => Ok(()),
        (None, None) => Err("ProcessContainer can't hold these rules on this PC".into()),
    }
}

/// The host runs `os`'s backend, or (Linux) the AppImage brings its own bwrap, which the
/// helper puts first on MXC's PATH (S5.3). Else the fix for that OS.
#[cfg_attr(target_os = "windows", allow(dead_code))]
fn backend_verdict(os: Os, available: &[String], bundled_bwrap: bool, os_release: &str) -> Result<(), String> {
    if available.iter().any(|b| b == level::backend(os)) || (os == Os::Linux && bundled_bwrap) {
        return Ok(());
    }
    Err(match os {
        Os::Linux => linux::linux_reason("bubblewrap (bwrap) is not installed", os_release),
        Os::Mac => macos::NEEDS_MACOS_15.to_string(),
        Os::Windows => level::WINDOWS_FIX.to_string(),
    })
}

// ---- one chat's rules ----------------------------------------------------------------------

/// The person's real profile, as Ducky itself sees it (never a sandbox's redirected one).
fn real_profile() -> Result<toolchains::Profile, String> {
    let var = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from);
    let home = var(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .ok_or("Ducky could not find your home folder, so sandbox runs are refused.")?;
    Ok(toolchains::Profile { home, appdata: var("APPDATA"), local_appdata: var("LOCALAPPDATA") })
}

/// `owner`'s rules on this host, without drive letters. Rebuilt on every call (a new worktree
/// changes them); starts no process.
pub fn rules(owner: &str) -> Result<Policy, String> {
    rules_on(owner, None)
}

/// [`rules`] on `owner`'s leased `letters` when set: what [`connect`] hands `wrapper::connect_rules`.
pub fn rules_on(owner: &str, letters: Option<windows::Letters>) -> Result<Policy, String> {
    let os = Os::host().ok_or_else(|| level::NO_WALLS_OS.to_string())?;
    let sandbox = super::paths::sandbox_dir(owner, false)?;
    rules_at(os, owner, &sandbox, letters)
}

/// `owner`'s rules for `sandbox`, on its leased drive letters when `letters` is set.
fn rules_at(os: Os, owner: &str, sandbox: &Path, letters: Option<windows::Letters>) -> Result<Policy, String> {
    let profile = real_profile()?;
    // On its letters a Windows sandbox reads its toolchains from the tools letter (S1.18), never
    // the profile; without them, PATH and the known homes.
    let tools = if letters.is_some() {
        Vec::new()
    } else {
        let path: Vec<PathBuf> = std::env::var_os("PATH").map(|p| std::env::split_paths(&p).collect()).unwrap_or_default();
        // ponytail: no `found` folders (MXC's available_tools_policy) yet; PATH and known homes cover the usual toolchains.
        // One found folder on macOS and Linux: the rustup home `sandbox_env` names for the walled
        // program, also when the person keeps it outside their home (`RUSTUP_HOME`).
        let found: Vec<PathBuf> = match os {
            Os::Windows => Vec::new(),
            _ => toolchains::rustup_home(std::env::var_os("RUSTUP_HOME").map(PathBuf::from), &profile.home, |dir| dir.is_dir()).into_iter().collect(),
        };
        toolchains::toolchain_grants(os, &path, &profile, &found, &[super::paths::root()], |p| p.exists())
    };
    // The person's Allow is the only switch (the same read as the badge, `sandbox::native_walls`).
    let local_servers = super::local_servers::allowed(owner);
    let mut more = git::git_paths(sandbox);
    // The one more folder the person let this project read, checked again now. One that fails the
    // check stays closed; the Extra folder card says why.
    match super::extra_folders::for_start(owner) {
        Ok(folder) => more.ro.extend(folder.map(|folder| PathBuf::from(folder.source))),
        Err(why) => tracing::warn!("{why}"),
    }
    let mut rules = rules_in(os, sandbox, &profile.home, &tools, owner, local_servers, more, letters)?;
    // The project's network rule 'None' closes programs outside a container too.
    rules.egress &= super::net_rules::native_internet(owner);
    Ok(match os {
        // On its letters Windows makes its own folders (`drives`).
        Os::Windows => rules,
        // bwrap binds every granted folder and stops on one that is missing; macOS takes the
        // same list. Makes nothing: `hold` makes Ducky's own folders before a start.
        Os::Mac | Os::Linux => linux::bindable(rules, sandbox, |dir| dir.exists()),
    })
}

/// [`rules`] with every input given: the OS branch, plus that sandbox's git grants. The build
/// folder grant is each branch's `paths::build_folder(sandbox)` (S3.11).
pub fn rules_in(
    os: Os,
    sandbox: &Path,
    home: &Path,
    toolchains: &[PathBuf],
    owner: &str,
    local_servers: bool,
    git: git::GitPaths,
    letters: Option<windows::Letters>,
) -> Result<Policy, String> {
    let container = policy::container_name(owner, level::backend(os));
    let mut p = match os {
        Os::Windows => windows::win_rules_on(sandbox, home, toolchains, &container, local_servers, letters),
        Os::Mac => macos::mac_rules(sandbox, home, toolchains, &container),
        Os::Linux => linux::linux_rules(sandbox, home, toolchains, &container),
    };
    for dir in git.rw {
        if !p.rw.contains(&dir) {
            p.rw.push(dir);
        }
    }
    for dir in git.ro {
        if !p.ro.contains(&dir) {
            p.ro.push(dir);
        }
    }
    if os == Os::Mac {
        // A repo under a denied socket folder (`/tmp/repo`) keeps its git grants.
        macos::keep_grants_open(&mut p);
    }
    // Too big for the rules variable: refuse now, not inside the helper.
    policy::to_json(&p)?;
    Ok(p)
}

// ---- one walled launch on its drive letters (S1.18f) ---------------------------------------

/// The variables Windows rewrites in a walled child to `<LOCALAPPDATA>\Packages\sandbox.{guid}\AC…`,
/// a folder it never makes: they must be set again at the start of the walled command.
pub const REASSERT: [&str; 3] = ["LOCALAPPDATA", "TEMP", "TMP"];

/// The drive letters one walled run holds: dropping it gives them back.
pub struct Held {
    letters: Option<windows::Letters>,
    #[allow(dead_code)] // held only so dropping it gives the letters back
    leases: Vec<drives::Lease>,
}

impl Held {
    pub fn letters(&self) -> Option<windows::Letters> {
        self.letters
    }
}

/// Lease `sandbox`'s letters on Windows: its own, the tools', and the shared build folder's when
/// it builds there. `take(path, shared)` leases one folder. Elsewhere nothing is leased. A refusal
/// (`drives::NO_LETTER`) comes back before anything starts; letters already taken go back.
pub fn hold_with(os: Os, sandbox: &Path, mut take: impl FnMut(&Path, bool) -> Result<drives::Lease, String>) -> Result<Held, String> {
    if os != Os::Windows {
        return Ok(Held { letters: None, leases: Vec::new() });
    }
    let own = take(sandbox, false)?;
    let tools = take(&super::paths::tools_root(), true)?;
    let target = super::paths::cargo_target_root();
    let build = if super::paths::build_folder(sandbox) == target { Some(take(&target, true)?) } else { None };
    let letters = match (own.letter(), tools.letter()) {
        (Some(sandbox), Some(tools)) => Some(windows::Letters { sandbox, tools, build: build.as_ref().and_then(|b| b.letter()) }),
        _ => None,
    };
    Ok(Held { letters, leases: [Some(own), Some(tools), build].into_iter().flatten().collect() })
}

/// [`hold_with`] on this PC's letters. Every walled start passes here before its rules are
/// built, so Ducky's shared tools folder is made here (empty, in Ducky's own data): the rules
/// of every OS name it, and until the first tool download nothing else makes it. On macOS and
/// Linux the sandbox's own granted folders are made here too (a fresh one has no build folder).
pub fn hold(os: Os, sandbox: &Path) -> Result<Held, String> {
    drives::made(&super::paths::tools_root(), "tools")?;
    if os != Os::Windows {
        linux::make_own(sandbox)?;
    }
    // All of this start's letters first, or none: then the ones below are there already.
    let _all = if os == Os::Windows { Some(drives::for_run(sandbox)?) } else { None };
    hold_with(os, sandbox, |path, shared| {
        if !shared {
            drives::lease(path)
        } else if path == super::paths::tools_root() {
            drives::tools()
        } else {
            drives::build()
        }
    })
}

type Extra = serde_json::Map<String, serde_json::Value>;

/// The one way a walled start is assembled: `policy` built for `held`'s letters, and on Windows
/// letters the sandbox's environment and the working folder (`wrapper::CWD_ENV`) spelled on
/// them. Off letters it adds nothing: macOS and Linux start as before.
pub fn wrapper_on(sandbox: &Path, policy: Policy, held: Held, exe: PathBuf, cwd: &Path, extra: &Extra) -> wrapper::Wrapper {
    let mut env = Vec::new();
    if let Some(letters) = held.letters() {
        env.extend(super::paths::sandbox_env_on(sandbox, extra, Some(letters)));
        // Windows rewrites these three in the walled child: the helper sets them again inside.
        let set: Vec<(String, String)> = env
            .iter()
            .filter(|(key, _)| REASSERT.contains(&key.as_str()))
            .map(|(key, value)| (format!("{}{key}", helper::SET_PREFIX), value.clone()))
            .collect();
        env.extend(set);
        env.push((helper::TOOLS_ENV.to_string(), letters.tools.to_string()));
        env.push((wrapper::CWD_ENV.to_string(), drives::spell(letters.sandbox, sandbox, cwd).display().to_string()));
    }
    wrapper::Wrapper { exe, policy, env, held: Leases(Some(std::sync::Arc::new(held))) }
}

/// The walls for a start in `cwd` inside `sandbox`: its letters leased by `hold` (Windows), then
/// `rules` built on them, then [`wrapper_on`]. `NO_LETTER` and every other refusal come back
/// before anything starts; letters already taken go back.
#[allow(clippy::too_many_arguments)]
pub fn start_on(
    os: Os,
    sandbox: &Path,
    owner: &str,
    cwd: &Path,
    extra: &Extra,
    hold: impl FnOnce(Os, &Path) -> Result<Held, String>,
    rules: impl FnOnce(&str, Option<windows::Letters>) -> Result<Policy, String>,
) -> Result<wrapper::Wrapper, String> {
    let held = hold(os, sandbox)?;
    let policy = rules(owner, held.letters())?;
    Ok(wrapper_on(sandbox, policy, held, wrapper::this_exe()?, cwd, extra))
}

/// [`start_on`] for `owner`'s sandbox on this PC's letters.
pub fn start(
    owner: &str,
    cwd: &Path,
    extra: &Extra,
    rules: impl FnOnce(&str, Option<windows::Letters>) -> Result<Policy, String>,
) -> Result<wrapper::Wrapper, String> {
    let os = Os::host().ok_or_else(|| level::NO_WALLS_OS.to_string())?;
    let sandbox = super::paths::sandbox_dir(owner, false)?;
    start_on(os, &sandbox, owner, cwd, extra, hold, rules)
}

/// `argv` started walled in `cwd` inside `owner`'s sandbox ([`start`]). Keep the result with the
/// child: it holds the letters.
pub fn launch(owner: &str, argv: &[String], cwd: &Path, extra: &Extra, inherit: &Inherit) -> Result<Wrap, String> {
    let w = start(owner, cwd, extra, rules_on)?;
    Ok(w.wrap(argv, &inherit.env_keep, inherit.pidfile.clone(), inherit.trace))
}

/// A sandbox is going away: remove the `Packages\sandbox.*` folders Windows left in it and
/// give its drive letter back.
pub fn teardown(sandbox: &Path) {
    drives::sweep(sandbox);
    drives::forget(sandbox);
}

/// Ducky is closing: unmap every drive letter it made.
pub fn shutdown() {
    drives::release_all();
}

// ---- connecting the walls at startup -------------------------------------------------------

/// Answered when the walls live in the VM but the launch has no way into the box (`launchers`).
pub const NO_VM_BOX: &str = "Ducky's Linux VM can't start this sandbox's box yet; sandbox runs are refused.";

/// Plug the walls into everything that starts a program in a sandbox folder. Call once at
/// startup, before any sandbox call; a second call changes nothing. Starts nothing itself: a
/// VM sandbox's box starts when its first terminal, git call, app or MCP server runs.
pub fn connect() {
    wrapper::connect_rules(rules_on);
    super::programs::connect_walls(programs_walls);
    super::vm::mcp_session::connect_walls(mcp_walls);
    super::relay::connect_walls(relay_walls);
    crate::terminals::manager::connect_walls(crate::terminals::manager::WallsLink {
        level: this_level,
        wrap: terminal_wrap,
        vm_box: super::vm::start_box,
        vm_podman: super::vm::box_podman,
    });
    // The same box starter for git as for terminals.
    git_command::connect_vm_box(super::vm::start_box);
    // Sandbox apps and MCP sessions find the running box through this one lookup.
    super::vm::apps::connect_vm(super::vm::box_for);
}

/// The PC's level: the terminals' hook names no chat (their wraps go through `for_path`, which
/// reads the sandbox's own level).
fn this_level() -> Level {
    level::level().to_select()
}

fn programs_walls(cwd: &Path, argv: &[String], env_keep: &[String], pidfile: &Path) -> Option<Result<Wrap, String>> {
    match wrapper::for_path(cwd) {
        Ok(None) => None,
        Ok(Some(w)) => Some(Ok(w.wrap(argv, env_keep, Some(pidfile.to_path_buf()), false))),
        Err(fix) => Some(Err(fix)),
    }
}

fn mcp_walls(
    workdir: &Path,
    launch: super::vm::mcp_session::Launch,
    env_keep: &[String],
) -> Option<Result<super::vm::mcp_session::Launch, String>> {
    let wrapped = wrapper::for_launch(workdir, &launch.program, &launch.args, env_keep)?;
    Some(wrapped.map(|w| mcp_launch(launch, w)))
}

/// The wrapped launch, keeping the variables the session already added, the folder on the
/// letter and the leases: the session holds them until the server exits.
fn mcp_launch(launch: super::vm::mcp_session::Launch, w: Wrap) -> super::vm::mcp_session::Launch {
    super::vm::mcp_session::wrapped_launch(launch, w)
}

fn terminal_wrap(workdir: &Path, argv: &[String], env_keep: &[String]) -> Result<Wrap, String> {
    let mut wrap = wrapper::for_path(workdir)?.map(|w| w.wrap(argv, env_keep, None, false)).ok_or_else(|| wrapper::NO_RULES.to_string())?;
    if let Some(helper) = console_helper(cfg!(windows), &wrap.program) {
        wrap.program = helper;
    }
    Ok(wrap)
}

/// The console build of the helper, beside the backend.
pub const CONSOLE_HELPER: &str = "Ducky-Sandbox-Exec.exe";

/// [`CONSOLE_HELPER`] beside `exe`, for a terminal on Windows: a terminal is a pseudo console,
/// and Windows gives the windowless backend no stdin or stdout on one (the walled shell then
/// can't start). None off Windows, or where the file is missing: the wrap stays as it is.
fn console_helper(windows: bool, exe: &Path) -> Option<PathBuf> {
    let helper = exe.with_file_name(CONSOLE_HELPER);
    (windows && helper.is_file()).then_some(helper)
}

fn relay_walls(conv_id: &str) -> Result<super::relay::Walls, String> {
    relay_walls_in(&level::level_for(conv_id), || rules(conv_id).map(|p| p.loopback))
}

/// The relay's view of a chat's walls for `level`; `loopback` reads its rules when native.
fn relay_walls_in(
    level: &level::Level,
    loopback: impl FnOnce() -> Result<Loopback, String>,
) -> Result<super::relay::Walls, String> {
    use super::relay::Walls;
    Ok(match level {
        level::Level::Off => Walls::Off,
        level::Level::Vm => Walls::Vm,
        level::Level::Missing(why) => return Err(why.clone()),
        level::Level::Native(_) => Walls::Native { loopback_open: loopback()? == Loopback::Open },
    })
}

/// Owned fixtures for every wall author's tests.
#[cfg(test)]
pub(crate) mod fixtures {
    use super::*;

    pub fn policy() -> Policy {
        Policy {
            v: POLICY_VERSION,
            container: "ducky-sbx-owner-0001".into(),
            rw: vec![PathBuf::from("/sbx/work")],
            ro: vec![PathBuf::from("/tools")],
            deny: vec![],
            list: vec![PathBuf::from("/sbx")],
            egress: true,
            lan: false,
            loopback: Loopback::Closed,
            deny_ports: vec![445],
            windows: false,
            env_keep: vec!["PATH".into()],
            pidfile: None,
            trace: false,
        }
    }

    /// The whole home denied, one folder inside it granted back.
    pub fn denied_root_nested_grant() -> Policy {
        Policy {
            deny: vec![PathBuf::from("/home/person")],
            rw: vec![PathBuf::from("/home/person/sbx/work")],
            ..policy()
        }
    }

    pub fn command() -> CommandSpec {
        CommandSpec {
            program: "git".into(),
            args: vec!["status".into()],
            cwd: "/sbx/work/repo".into(),
            env: vec![("PATH".into(), "/usr/bin".into())],
        }
    }

    pub fn failed_probe(vm: VmReq) -> Probe {
        Probe { os: Os::Linux, native: Err("user namespaces are disabled".into()), vm }
    }

    pub fn vm_ready() -> VmReq {
        VmReq { virtualization: true, installed: true, image: true }
    }

    /// Letters without `subst`: `used` are the PC's own, `maps` what was mapped.
    #[derive(Default)]
    pub struct FakeDos {
        used: Vec<char>,
        maps: std::collections::HashMap<char, PathBuf>,
    }

    impl drives::Dos for FakeDos {
        fn used(&self) -> Vec<char> {
            self.used.iter().copied().chain(self.maps.keys().copied()).collect()
        }
        fn target(&self, letter: char) -> Option<PathBuf> {
            self.maps.get(&letter).cloned()
        }
        fn map(&mut self, letter: char, path: &Path) -> Result<(), String> {
            self.maps.insert(letter, path.to_path_buf());
            Ok(())
        }
        fn unmap(&mut self, letter: char) {
            self.maps.remove(&letter);
        }
    }

    /// `pc` are the PC's own letters, `free` the ones Ducky may map; never waits.
    pub fn fake_drives(pc: &[char], free: &[char]) -> std::sync::Arc<drives::Drives> {
        drives::Drives::new(Box::new(FakeDos { used: pc.to_vec(), ..Default::default() }), free.to_vec(), std::time::Duration::ZERO)
    }

    pub fn letter_sandbox(chat: &str) -> PathBuf {
        super::super::paths::root().join(chat)
    }
}

#[cfg(test)]
mod tests {
    use super::fixtures::*;
    use super::*;

    /// Test-only backend: wraps as `<exe> sandbox-exec -- argv…` with the rules variable.
    struct Fake(Os, Result<(), String>);

    impl Adapter for Fake {
        fn os(&self) -> Os {
            self.0
        }
        fn probe(&self, policy: &Policy) -> Result<(), String> {
            policy.check_version()?;
            self.1.clone()
        }
        fn wrap(&self, cmd: &CommandSpec, _inherit: &Inherit, policy: &Policy) -> Result<WrapSpec, String> {
            self.probe(policy)?;
            let mut args = vec!["sandbox-exec".to_string(), "--".to_string(), cmd.program.display().to_string()];
            args.extend(cmd.args.iter().cloned());
            Ok(WrapSpec {
                program: "ducky".into(),
                args,
                env: vec![("DUCKY_WALLS_POLICY".into(), serde_json::to_string(policy).unwrap())],
                ..Default::default()
            })
        }
    }

    #[test]
    fn rules_survive_a_json_round_trip() {
        for p in [policy(), denied_root_nested_grant()] {
            let back: Policy = serde_json::from_str(&serde_json::to_string(&p).unwrap()).unwrap();
            assert_eq!(back, p);
        }
        let j = serde_json::to_value(policy()).unwrap();
        assert_eq!(j["loopback"], "closed");
        assert_eq!(j["v"], 1);
    }

    #[test]
    fn a_nested_grant_under_a_denied_root_is_kept() {
        let p = denied_root_nested_grant();
        let back: Policy = serde_json::from_str(&serde_json::to_string(&p).unwrap()).unwrap();
        assert!(back.rw[0].starts_with(&back.deny[0]));
    }

    #[test]
    fn another_rules_version_is_refused() {
        let p = Policy { v: 2, ..policy() };
        assert!(p.check_version().unwrap_err().contains("version 2"));
        assert!(Fake(Os::Linux, Ok(())).wrap(&command(), &Inherit::default(), &p).is_err());
    }

    #[test]
    fn unknown_rule_fields_are_refused() {
        let mut j = serde_json::to_value(policy()).unwrap();
        j["future_rule"] = serde_json::json!(true);
        assert!(serde_json::from_value::<Policy>(j).is_err());
    }

    #[test]
    fn each_host_registers_only_its_own_walls() {
        let host = Os::host();
        for os in [Os::Windows, Os::Mac, Os::Linux] {
            assert_eq!(adapter_for(os).is_ok(), host == Some(os), "{os:?} on {host:?}");
        }
        let linux = Fake(Os::Linux, Ok(()));
        let registry: [&dyn Adapter; 1] = [&linux];
        assert!(adapter_in(&registry, Os::Windows).is_err());
        assert_eq!(adapter_in(&registry, Os::Linux).unwrap().os(), Os::Linux);
    }

    #[test]
    fn a_failed_native_test_picks_the_vm_only_when_it_is_ready() {
        assert_eq!(select(true, &failed_probe(vm_ready())), Level::Vm);
        let no_vm = VmReq { installed: false, ..vm_ready() };
        match select(true, &failed_probe(no_vm)) {
            Level::Missing(why) => {
                assert!(why.contains("user namespaces"));
                assert!(why.contains("install Ducky's Linux VM"));
            }
            other => panic!("expected Missing, got {other:?}"),
        }
    }

    #[test]
    fn a_passing_native_test_is_native_and_walls_off_is_off() {
        let ok = Probe { os: Os::Windows, native: Ok(()), vm: VmReq::default() };
        assert_eq!(select(true, &ok), Level::Native);
        assert_eq!(select(false, &failed_probe(VmReq::default())), Level::Off);
    }

    #[test]
    fn each_os_adapter_meets_the_same_contract() {
        let fakes = [Fake(Os::Windows, Ok(())), Fake(Os::Mac, Ok(())), Fake(Os::Linux, Ok(()))];
        let registry: Vec<&dyn Adapter> = fakes.iter().map(|f| f as &dyn Adapter).collect();
        for os in [Os::Windows, Os::Mac, Os::Linux] {
            let w = adapter_in(&registry, os).unwrap().wrap(&command(), &Inherit::default(), &policy()).unwrap();
            assert_eq!(&w.args[..4], ["sandbox-exec", "--", "git", "status"]);
            let (k, v) = &w.env[0];
            assert_eq!(k, "DUCKY_WALLS_POLICY");
            assert_eq!(serde_json::from_str::<Policy>(v).unwrap(), policy());
        }
    }

    #[test]
    fn a_failed_probe_refuses_the_wrap() {
        let broken = Fake(Os::Mac, Err("seatbelt refused the profile".into()));
        assert!(broken.wrap(&command(), &Inherit::default(), &policy()).is_err());
    }

    // ---- wall-link: the production walls ----

    const OS_ALL: [Os; 3] = [Os::Windows, Os::Mac, Os::Linux];
    const UBUNTU: &str = "ID=ubuntu\nID_LIKE=debian\n";

    #[test]
    fn every_walls_file_is_a_declared_module() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/sandbox/walls");
        let source = include_str!("walls.rs");
        let mut seen = 0;
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().and_then(|e| e.to_str()) != Some("rs") {
                continue;
            }
            let stem = path.file_stem().unwrap().to_string_lossy().into_owned();
            assert!(source.contains(&format!("\npub mod {stem};")), "walls/{stem}.rs is never compiled: declare `pub mod {stem};`");
            seen += 1;
        }
        assert!(seen >= 15, "only {seen} files under walls/");
        assert!(!source.contains(&["#[cfg(", "any())]"].concat()), "no gated module is left");
    }

    #[test]
    fn a_terminal_on_windows_takes_the_console_helper_when_it_is_there() {
        let dir = std::env::temp_dir().join(format!("ducky-console-helper-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let backend = dir.join("Ducky-Backend.exe");
        assert_eq!(console_helper(true, &backend), None, "not shipped beside it: the wrap stays");
        std::fs::write(dir.join(CONSOLE_HELPER), b"x").unwrap();
        assert_eq!(console_helper(true, &backend), Some(dir.join(CONSOLE_HELPER)));
        assert_eq!(console_helper(false, &backend), None, "only Windows has the windowless backend");
        // Only the terminal's wrap takes it: apps and MCP sessions run on pipes.
        let source = include_str!("walls.rs");
        assert_eq!(source.matches(&["console_helper(", "cfg!(windows)"].concat()).count(), 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_native_wrap_goes_through_this_exe_and_the_helper() {
        let inherit = Inherit { env_keep: vec!["NODE_OPTIONS".into()], pidfile: Some("/sbx/logs/a.pid".into()), trace: true };
        for os in OS_ALL {
            let w = Native(os).wrap(&command(), &inherit, &policy()).unwrap();
            assert_eq!(w.program, std::env::current_exe().unwrap(), "{os:?}");
            assert_eq!(w.args, ["sandbox-exec", "--", "git", "status"]);
            assert_eq!(w.env[0].0, wrapper::POLICY_ENV);
            let carried = policy::from_json(&w.env[0].1).unwrap();
            assert!(carried.env_keep.contains(&"NODE_OPTIONS".to_string()));
            assert_eq!(carried.pidfile, Some(PathBuf::from("/sbx/logs/a.pid")));
            assert!(carried.trace);
        }
    }

    #[test]
    fn a_failed_policy_load_refuses_before_spawning() {
        for os in OS_ALL {
            let old = Policy { v: 2, ..policy() };
            assert!(Native(os).wrap(&command(), &Inherit::default(), &old).unwrap_err().contains("version 2"));
            let huge = Policy { ro: (0..3000).map(|i| PathBuf::from(format!("/tools/{i:05}"))).collect(), ..policy() };
            assert_eq!(Native(os).wrap(&command(), &Inherit::default(), &huge).unwrap_err(), "too many folders in the sandbox rules");
        }
        // Windows: open loopback with port blocks can't hold, so it is refused, never half-walled.
        let ports = Policy { loopback: Loopback::Open, deny_ports: vec![445], ..policy() };
        assert!(Native(Os::Windows).wrap(&command(), &Inherit::default(), &ports).is_err());
    }

    #[test]
    fn each_host_probe_names_its_fix() {
        assert_eq!(windows_verdict(Some("base-container"), None), Ok(()));
        assert_eq!(windows_verdict(Some("base-container"), Some("deniedPaths unsupported")), Err("deniedPaths unsupported".into()));
        assert!(windows_verdict(None, None).is_err());
        let names = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(backend_verdict(Os::Mac, &names(&["seatbelt"]), false, ""), Ok(()));
        assert_eq!(backend_verdict(Os::Linux, &names(&["bubblewrap", "lxc"]), false, UBUNTU), Ok(()));
        assert_eq!(backend_verdict(Os::Windows, &names(&["processcontainer"]), false, ""), Ok(()));
    }

    #[test]
    fn unsupported_containment_is_refused_with_the_fix() {
        let lxc = vec!["lxc".to_string()];
        assert_eq!(backend_verdict(Os::Mac, &[], false, ""), Err(macos::NEEDS_MACOS_15.into()));
        assert_eq!(backend_verdict(Os::Windows, &lxc, false, ""), Err(level::WINDOWS_FIX.into()));
        let linux = backend_verdict(Os::Linux, &lxc, false, UBUNTU).unwrap_err();
        assert!(linux.contains("sudo apt install bubblewrap"), "{linux}");
        // Another OS's backend never counts.
        assert!(backend_verdict(Os::Mac, &["bubblewrap".to_string()], true, "").is_err());
    }

    #[test]
    fn the_bundled_bwrap_goes_first_on_the_path() {
        // No system bwrap but the AppImage's: the probe passes and leaves it to the self-test.
        assert_eq!(backend_verdict(Os::Linux, &[], true, UBUNTU), Ok(()));
        let bundled = PathBuf::from("/app/bwrap");
        let path = bwrap::path_first(&bundled, Some(std::ffi::OsStr::new("/usr/bin:/bin")));
        assert_eq!(std::env::split_paths(&path).next(), Some(bundled.clone()));
        assert_eq!(bwrap::bwrap_dir(true, &bundled), None, "the PC's own bwrap wins");
        let helper = include_str!("walls/helper.rs");
        assert!(helper.contains("bundled_bwrap_first();"), "exec_main puts it first before MXC runs");
    }

    #[test]
    fn helper_failure_or_no_guest_refuses_the_run() {
        let failed = Err("sandbox walls: the helper exited with 125".to_string());
        for os in OS_ALL {
            let no_vm = level::level_in(true, os, &Ok(()), &failed, &VmReq::default(), None);
            assert!(matches!(no_vm, level::Level::Missing(ref why) if why.contains("125")), "{os:?}: {no_vm:?}");
            assert_eq!(level::level_in(true, os, &Ok(()), &failed, &vm_ready(), None), level::Level::Vm);
            let probe = level::level_in(true, os, &Err("no backend".into()), &Err("not run".into()), &VmReq::default(), None);
            assert!(matches!(probe, level::Level::Missing(_)));
        }
    }

    /// `connect()`'s own source, so the hooks it hands out can be read.
    fn connect_body() -> &'static str {
        let source = include_str!("walls.rs");
        let start = source.find("pub fn connect() {").expect("connect");
        &source[start..start + source[start..].find("\n}\n").expect("end of connect")]
    }

    #[test]
    fn connect_names_the_real_box_starter() {
        let body = connect_body();
        assert_eq!(body.matches("super::vm::start_box").count(), 2, "terminals and git get vm::start_box");
        assert!(!include_str!("walls.rs").contains(&["fn no_", "vm_box"].concat()), "the stub is gone");
        // The real starter has git_command's box-starter shape.
        let _: git_command::VmBox = super::super::vm::start_box;
    }

    #[test]
    fn connect_gives_apps_and_mcp_the_box_lookup() {
        assert!(connect_body().contains("super::vm::apps::connect_vm(super::vm::box_for);"));
        let _: super::super::vm::apps::VmFor = super::super::vm::box_for;
    }

    #[test]
    fn the_terminals_and_git_get_the_same_box_starter() {
        let body = connect_body();
        let terminals = body.split("vm_box: ").nth(1).and_then(|s| s.split(',').next()).expect("terminals' vm_box");
        let git = body.split("git_command::connect_vm_box(").nth(1).and_then(|s| s.split(')').next()).expect("git's box starter");
        assert_eq!(terminals.trim(), git.trim(), "terminals and git must get one box starter");
    }

    #[test]
    fn the_extra_folder_is_read_only_and_asked_for_at_each_start() {
        let source = include_str!("walls.rs");
        let body = &source[source.find("fn rules_at(").unwrap()..source.find("pub fn rules_in(").unwrap()];
        assert!(body.contains("extra_folders::for_start(owner)") && body.contains("more.ro.extend(") && !body.contains("more.rw"));
    }

    #[test]
    fn the_rules_are_connected_at_startup() {
        // `connect` hands `rules` to the wrapper; `rules_in` is all of it but the machine reads.
        let sandbox = super::super::paths::root().join("walls-link-chat");
        let home = PathBuf::from(if cfg!(windows) { r"C:\Users\p" } else { "/home/p" });
        let extra = git::GitPaths { rw: vec![PathBuf::from("/repo/.git/objects")], ro: vec![PathBuf::from("/repo/.git")] };
        for os in OS_ALL {
            let p = rules_in(os, &sandbox, &home, &[], "walls-link-chat", false, extra.clone(), None).unwrap();
            assert_eq!(p.container, policy::container_name("walls-link-chat", level::backend(os)));
            assert!(p.rw.contains(&super::super::paths::build_folder(&sandbox)), "{os:?}: S3.11 build folder");
            assert!(!p.rw.contains(&super::super::paths::cargo_target_root()), "{os:?}: never the shared target root");
            assert!(p.rw.contains(&extra.rw[0]) && p.ro.contains(&extra.ro[0]), "{os:?}: git grants");
            assert_eq!(p.windows, os == Os::Windows);
        }
        assert!(rules("not a chat id!").is_err(), "a bad owner is refused, never walled with empty rules");
        let source = include_str!("walls.rs");
        for hook in ["wrapper::connect_rules(rules_on)", "programs::connect_walls(", "mcp_session::connect_walls(", "relay::connect_walls(", "manager::connect_walls("] {
            assert!(source.contains(hook), "connect() misses {hook}");
        }
    }

    fn allow_rules(os: Os, allowed: bool) -> Policy {
        let sandbox = super::super::paths::root().join("walls-allow-chat");
        let home = PathBuf::from(if cfg!(windows) { r"C:\Users\p" } else { "/home/p" });
        rules_in(os, &sandbox, &home, &[], "walls-allow-chat", allowed, git::GitPaths::default(), None).unwrap()
    }

    #[test]
    fn an_allowed_sandbox_gets_open_loopback_on_windows() {
        assert_eq!(allow_rules(Os::Windows, true).loopback, Loopback::Open);
    }

    #[test]
    fn a_sandbox_nobody_allowed_keeps_loopback_closed() {
        assert_eq!(allow_rules(Os::Windows, false).loopback, Loopback::Closed);
        // `rules` reads only the person's Allow: a chat with no entry stays closed.
        assert!(!super::super::local_servers::allowed("walls-nobody-allowed-this"));
    }

    #[test]
    fn the_allow_changes_nothing_on_macos_or_linux() {
        for os in [Os::Mac, Os::Linux] {
            assert_eq!(allow_rules(os, true), allow_rules(os, false), "{os:?}");
        }
    }

    #[test]
    fn the_relay_and_mcp_hooks_follow_the_level() {
        use super::super::relay::Walls;
        let open = || Ok(Loopback::Open);
        assert_eq!(relay_walls_in(&level::Level::Native("seatbelt"), open), Ok(Walls::Native { loopback_open: true }));
        assert_eq!(relay_walls_in(&level::Level::Native("bubblewrap"), || Ok(Loopback::Closed)), Ok(Walls::Native { loopback_open: false }));
        assert_eq!(relay_walls_in(&level::Level::Vm, open), Ok(Walls::Vm));
        assert_eq!(relay_walls_in(&level::Level::Off, open), Ok(Walls::Off));
        assert_eq!(relay_walls_in(&level::Level::Missing("fix".into()), open), Err("fix".into()));
        assert!(relay_walls_in(&level::Level::Native("seatbelt"), || Err(wrapper::NO_RULES.into())).is_err());

        let launch = super::super::vm::mcp_session::Launch { program: "node".into(), args: vec!["s.js".into()], env: vec![("A".into(), "1".into())], ..Default::default() };
        let w = Wrap { program: "/ducky".into(), args: vec!["sandbox-exec".into(), "--".into(), "node".into(), "s.js".into()], env: vec![(wrapper::POLICY_ENV.into(), "{}".into())], ..Default::default() };
        let got = mcp_launch(launch, w);
        assert_eq!(got.program, PathBuf::from("/ducky"));
        assert_eq!(got.env.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(), ["A", wrapper::POLICY_ENV]);
    }

    // ---- S1.18f: a walled Windows launch on its drive letter ----

    fn walled(sandbox: &Path, held: Held) -> Wrap {
        let home = PathBuf::from(r"C:\Users\p");
        let policy = rules_in(Os::Windows, sandbox, &home, &[], "walls-letter-chat", false, git::GitPaths::default(), held.letters()).unwrap();
        let argv = vec!["npm".to_string(), "ci".to_string()];
        wrapper_on(sandbox, policy, held, "/ducky".into(), &sandbox.join("work"), &serde_json::Map::new()).wrap(&argv, &[], None, false)
    }

    #[test]
    fn a_walled_windows_launch_runs_on_its_letter() {
        let drives = fake_drives(&['C'], &['S', 'T', 'U']);
        let sandbox = letter_sandbox("walls-letter-chat");
        let held = hold_with(Os::Windows, &sandbox, |p, shared| drives.lease(p, None, shared)).unwrap();
        let letters = held.letters().expect("letters");
        assert_eq!((letters.sandbox, letters.tools), ('S', 'T'));
        let run = walled(&sandbox, held);
        let on_s = |p: &str| p.to_ascii_uppercase().starts_with("S:");
        let cwd = run.cwd().expect("a spelled folder");
        assert!(on_s(&cwd.to_string_lossy()), "folder {cwd:?}");
        for key in REASSERT {
            let value = run.var(key).expect(key);
            assert!(on_s(value), "{key}={value}");
        }
        assert_eq!(run.reassert().iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(), REASSERT, "set again in the child");
        for key in REASSERT {
            let handed = run.var(&format!("{}{key}", helper::SET_PREFIX)).expect("handed to the helper");
            assert_eq!(Some(handed), run.var(key), "{key}");
        }
        let rules = policy::from_json(&run.env[0].1).unwrap();
        assert!(rules.rw.iter().any(|p| on_s(&p.to_string_lossy())), "rules name the letter: {:?}", rules.rw);
        for listed in &rules.list {
            assert!(listed == &sandbox || !sandbox.starts_with(listed), "{listed:?} is a parent of the sandbox");
        }
        assert_eq!(run.args[..4], ["sandbox-exec", "--", "npm", "ci"]);
        assert_eq!(run.held.letters(), Some(letters), "the launch holds its letters");
    }

    #[test]
    fn no_free_letter_refuses_and_starts_nothing() {
        let drives = fake_drives(&['S'], &['S']);
        let mut asked = 0;
        let held = hold_with(Os::Windows, &letter_sandbox("walls-full-chat"), |p, shared| {
            asked += 1;
            drives.lease(p, None, shared)
        });
        assert!(held.err().expect("refused").starts_with(drives::NO_LETTER));
        assert_eq!(asked, 1, "nothing more is leased, built or started after the refusal");
    }

    #[test]
    fn the_lease_ends_with_the_process() {
        let drives = fake_drives(&[], &['S', 'T']);
        let (a, b) = (letter_sandbox("walls-lease-a"), letter_sandbox("walls-lease-b"));
        let take = |p: &Path, shared: bool| drives.lease(p, None, shared);
        let running = walled(&a, hold_with(Os::Windows, &a, take).unwrap());
        let copy = running.clone();
        drop(running);
        assert!(hold_with(Os::Windows, &b, take).is_err(), "A's letter is held while any copy of its launch lives");
        drop(copy);
        let next = hold_with(Os::Windows, &b, take).unwrap();
        assert_eq!(next.letters().map(|l| l.sandbox), Some('S'), "A's exit gave its letter back");
    }

    #[test]
    fn macos_and_linux_launches_are_unchanged() {
        let sandbox = letter_sandbox("walls-unix-chat");
        for os in [Os::Mac, Os::Linux] {
            let held = hold_with(os, &sandbox, |_, _| panic!("no letter off Windows")).unwrap();
            assert!(held.letters().is_none());
            let home = PathBuf::from("/home/p");
            let policy = rules_in(os, &sandbox, &home, &[], "walls-unix-chat", false, git::GitPaths::default(), None).unwrap();
            let run = wrapper_on(&sandbox, policy.clone(), held, "/ducky".into(), &sandbox.join("work"), &serde_json::Map::new())
                .wrap(&["ls".to_string()], &[], None, false);
            assert_eq!(run, wrapper::wrap(Path::new("/ducky"), &["ls".to_string()], &policy), "{os:?}: the plain wrap");
            assert_eq!(run.cwd(), None);
            assert!(run.reassert().is_empty());
        }
    }

    #[test]
    fn a_fresh_data_folder_gets_its_tools_folder_before_any_lease() {
        // Every launcher (terminals, programs, the relay, git, the check) starts through `hold`.
        let source = include_str!("walls.rs");
        let body = &source[source.find("pub fn hold(os: Os").unwrap()..];
        assert!(body.find("drives::made(&super::paths::tools_root(), \"tools\")?").unwrap() < body.find("hold_with(os, sandbox").unwrap());
        // macOS and Linux: the sandbox's own folders too, before the rules name them to bwrap.
        assert!(body.find("linux::make_own(sandbox)?").unwrap() < body.find("hold_with(os, sandbox").unwrap());
        // Every letter of the start is taken in one go before they are taken one by one.
        assert!(body.find("drives::for_run(sandbox)?").unwrap() < body.find("hold_with(os, sandbox").unwrap());
        let base = std::env::temp_dir().join(format!("ducky-tools-folder-{}", std::process::id()));
        let tools = base.join("fresh").join("tools").join("sandbox");
        drives::made(&tools, "tools").unwrap();
        assert!(tools.is_dir() && std::fs::read_dir(&tools).unwrap().next().is_none(), "made, empty");
        // One that can't be made is a refusal naming it, never a bare `subst` or bwrap line.
        std::fs::write(base.join("a-file"), "x").unwrap();
        let why = drives::made(&base.join("a-file").join("tools"), "tools").unwrap_err();
        assert!(why.starts_with("Ducky could not create its shared tools folder ") && why.contains("a-file"), "{why}");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn the_relay_reads_the_chats_own_level() {
        let source = include_str!("walls.rs");
        let body = &source[source.find("fn relay_walls(conv_id").unwrap()..source.find("fn relay_walls_in(").unwrap()];
        assert!(body.contains("level::level_for(conv_id)"), "a chat set to a Linux box is never treated as native");
    }

    // ---- S1.18u: an MCP launch holds its letter for the session ----

    fn mcp_on_letter(sandbox: &Path, held: Held) -> super::super::vm::mcp_session::Launch {
        let launch = super::super::vm::mcp_session::Launch { program: "node".into(), args: vec!["s.js".into()], ..Default::default() };
        mcp_launch(launch, walled(sandbox, held))
    }

    #[test]
    fn the_walled_mcp_launch_carries_its_letter() {
        let drives = fake_drives(&['C'], &['S', 'T', 'U']);
        let sandbox = letter_sandbox("walls-mcp-chat");
        let launch = mcp_on_letter(&sandbox, hold_with(Os::Windows, &sandbox, |p, shared| drives.lease(p, None, shared)).unwrap());
        assert_eq!(launch.held.letters().map(|l| l.sandbox), Some('S'), "the session holds the sandbox's lease");
        let cwd = launch.cwd.clone().expect("a folder on the letter");
        assert!(cwd.to_string_lossy().to_ascii_uppercase().starts_with("S:"), "{cwd:?}");
        assert_eq!(launch.args[..2], ["sandbox-exec", "--"]);
    }

    #[test]
    fn dropping_the_mcp_launch_frees_the_letter() {
        let drives = fake_drives(&[], &['S', 'T']);
        let take = |p: &Path, shared: bool| drives.lease(p, None, shared);
        let (a, b) = (letter_sandbox("walls-mcp-a"), letter_sandbox("walls-mcp-b"));
        let session = mcp_on_letter(&a, hold_with(Os::Windows, &a, take).unwrap());
        assert!(hold_with(Os::Windows, &b, take).is_err(), "A's letter is held while its server runs");
        drop(session);
        assert_eq!(hold_with(Os::Windows, &b, take).unwrap().letters().map(|l| l.sandbox), Some('S'), "the session ended: S is free");
    }
}
