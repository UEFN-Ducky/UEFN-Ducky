//! A chat's box in the machine: its limits, its start and the set-up inside it.

use super::*;

/// `walls::level::connect_vm(crate::sandbox::vm::level_check)`: can the VM stand in for
/// native walls here. Reads the engine's state only (a quick probe, never the machine
/// itself): it never sets up, starts or wakes anything.
pub fn level_check() -> super::super::walls::VmReq {
    req_from(connected().map(|vm| vm.state()))
}

// ---------------------------------------------------------------- a sandbox's box

/// Answered by [`start_box`] on a PC where Ducky's Linux VM was never set up.
pub const NO_ENGINE: &str =
    "Ducky's Linux VM isn't set up on this PC, so this sandbox's box can't start. Set it up in the Sandbox tab (Settings > Sandbox > Linux VM), then run this again.";

/// Settings' containers budget (0 = automatic) as last read.
pub(super) static CONTAINERS_ROW: Mutex<BudgetRow> = Mutex::new(BudgetRow { memory_gb: 0.0, cores: 0 });

/// Use Settings' containers budget for boxes made from now on: at start-up and after each
/// save (`sandbox::settings::load(api).await?.containers`), as `idle::apply_setting`.
pub fn apply_containers_budget(row: BudgetRow) {
    *CONTAINERS_ROW.lock().unwrap_or_else(|p| p.into_inner()) = row;
}

pub(super) fn caps_host(os: Os) -> Host {
    match os {
        Os::Windows => Host::Windows,
        // Both run Ducky's Lima VM: its own memory holds the total.
        Os::MacOs | Os::Linux => Host::Mac,
    }
}

/// What a box is sized and mounted from, read once per start.
#[derive(Clone, Debug)]
pub struct BoxInputs {
    /// Settings' containers row (0 = automatic).
    pub row: BudgetRow,
    pub pc_mb: u64,
    pub threads: u32,
    /// `mounts::git_mounts(sandbox)`.
    pub git: Vec<mounts::Mount>,
    pub host: Host,
    /// This machine boot (`Vm::boot_key`).
    pub boot: String,
    /// The Linux the sandbox chose ([`os_for`] of `walls::level::chosen_os`).
    pub os: &'static image::BoxOs,
}

/// The box OS for a saved choice: `""` or an id this Ducky doesn't know is debian, never an
/// error at start.
pub fn os_for(chosen: &str) -> &'static image::BoxOs {
    image::box_os(chosen).or_else(|| image::box_os("")).expect("image::BOX_OSES has debian")
}

/// The box's spec: the containers budget for this PC, its git mounts as `-v` values, its OS.
pub fn box_spec_for<'a>(conv_id: &'a str, sandbox: &'a Path, inputs: &BoxInputs, caps: CapsLevel) -> BoxSpec<'a> {
    let b = budget::budget(inputs.row, inputs.pc_mb, inputs.threads).budget;
    BoxSpec {
        conv_id,
        sandbox,
        memory_mb: b.memory_mb,
        cpus: f64::from(b.cpus),
        caps,
        os: inputs.os,
        git: inputs.git.iter().map(mounts::Mount::volume).collect(),
    }
}

/// `podman info` in the machine, read as caps facts. Unreadable reads as unknown, which
/// `caps_level` answers with `Watched`: the watchdog holds the caps, never nobody.
pub(super) fn probe_caps(engine: &dyn Commands, host: Host) -> CapsFacts {
    let job = JobSpec {
        program: "podman".into(),
        args: ["info", "--format", "json"].map(String::from).to_vec(),
        cwd: None,
        env: Vec::new(),
        timeout: engine::CALL_LIMIT,
    };
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let op = OperationKey(format!("caps:{}", SEQ.fetch_add(1, Ordering::Relaxed)));
    let info = engine
        .run(&op, &OwnerKey::new("ducky", "caps"), &job)
        .ok()
        .filter(|ran| ran.exit_code == 0)
        .map(|ran| String::from_utf8_lossy(&ran.stdout).into_owned())
        .unwrap_or_default();
    // ponytail: Linux's slice check (S6.16) isn't reachable here, so Linux tops out at `Each`.
    CapsFacts::from_podman_info(host, &info, false)
}

/// The caps level for `boot` of a machine that is up: one `podman info`, once per boot.
pub(super) fn decide_caps_with(engine: &dyn Commands, cache: &CapsCache, boot: &str, host: Host) -> CapsLevel {
    cache.get_or_decide(boot, || probe_caps(engine, host))
}

/// [`decide_caps_with`] for this Ducky's machine, kept for [`caps_level`] and handed to the
/// watchdog and the limits tools (`resource_control`), which hold what the OS does not.
pub(super) fn decide_caps(vm: &Arc<Vm>) -> CapsLevel {
    let boot = vm.boot_key();
    let level = decide_caps_with(vm.as_ref(), &vm.caps_cache, &boot, caps_host(vm.os));
    vm.remember_caps(&boot, level);
    // The watchdog has one word for all: the shared machine's. An own machine is made from the same
    // image on the same PC; one that holds less asks for its own (`caps_level`).
    if vm.which == Machine::Shared && super::super::resource_control::caps_level() != level {
        super::super::resource_control::set_caps_level(level);
    }
    level
}

/// The machine `chat` runs in, for work that may start it: the shared one only once it was set up
/// on this PC, a chat's own always (its first job sets it up).
pub(super) fn connected_for(chat: &str) -> Option<Arc<Vm>> {
    match machine_of(chat) {
        Machine::Shared => connected().cloned(),
        own => Some(vm_of(&own)),
    }
}

/// The caps level for a container run of `chat` about to start: wakes its machine as the run itself
/// would, so the level is decided before the run's arguments are built. A machine that can't
/// start answers what is known (`Watched`); the run then says why itself.
pub fn caps_for_run(chat: &str) -> CapsLevel {
    let Some(vm) = connected_for(chat) else { return CapsLevel::Watched };
    if vm.ready_blocking().is_err() {
        return vm.caps_level();
    }
    decide_caps(&vm)
}

/// [`start_box`] with everything passed in. `None` engine: the fix.
pub fn start_box_with(engine: Option<&dyn Commands>, cache: &CapsCache, conv_id: &str, sandbox: &Path, inputs: &BoxInputs) -> Result<BoxReady, String> {
    let engine = engine.ok_or_else(|| NO_ENGINE.to_string())?;
    let level = cache.get_or_decide(&inputs.boot, || probe_caps(engine, inputs.host));
    let mut spec = box_spec_for(conv_id, sandbox, inputs, level);
    // What its kit asked for, never above the budget of now.
    if let Some(wish) = super::super::kit::limits_for(conv_id) {
        let held = wish.within(super::super::kit::Limits { memory_mb: spec.memory_mb, cpus: spec.cpus });
        (spec.memory_mb, spec.cpus) = (held.memory_mb, held.cpus);
    }
    guest::ensure_box(engine, &spec)
}

/// Ducky's own Podman client for `chat`'s machine (its path, machine connection and profile), for
/// a sandbox terminal's `podman exec`.
pub fn box_podman(chat: &str) -> Result<engine::EngineCmd, String> {
    podman_of(&machine_of(chat)).ok_or_else(|| NO_ENGINE.to_string())
}

/// Make sure `conv_id`'s box runs (`ducky-<chat id>`), for a terminal or git about to run in
/// `sandbox`: the shape of `walls::git_command::VmBox`. Wakes the machine; a status read
/// never calls this. A second terminal reuses the running box (`ensure_box` keeps it).
pub fn start_box(conv_id: &str, sandbox: &Path) -> Result<BoxReady, String> {
    let vm = connected_for(conv_id).ok_or_else(|| NO_ENGINE.to_string())?;
    match vm.ready_blocking() {
        Ok(()) => {}
        // Setup or start still running past its patience: the box's "setting up" answer.
        Err(VmError::Refused { fix, .. }) if fix == engine::TRY_AGAIN => return Ok(BoxReady::SettingUp),
        Err(error) => return Err(error.to_string()),
    }
    let inputs = BoxInputs {
        row: *CONTAINERS_ROW.lock().unwrap_or_else(|p| p.into_inner()),
        pc_mb: crate::proc::memory().0 / (1024 * 1024),
        threads: budget::pc_threads(),
        git: mounts::git_mounts(sandbox),
        host: caps_host(vm.os),
        boot: vm.boot_key(),
        os: os_for(&super::super::walls::level::chosen_os(conv_id)),
    };
    // Decided here once per boot (start_box_with then reads it from the cache) and kept for caps_level().
    decide_caps(&vm);
    let began = Instant::now();
    let started = start_box_with(Some(vm.as_ref()), &vm.caps_cache, conv_id, sandbox, &inputs);
    if started != Ok(BoxReady::SettingUp) {
        crate::api::usage_events::sandbox_vm("box", started.is_ok(), began.elapsed());
    }
    started
}

/// How long a package install in a box may take.
pub const SETUP_LIMIT: Duration = Duration::from_secs(15 * 60);

/// [`setup_in_box`] with the engine, the box's package manager and its start passed in.
pub(super) fn setup_in_box_at(
    engine: Option<&dyn Commands>,
    conv_id: &str,
    sandbox: &Path,
    packages_kind: &str,
    runtime: &str,
    start: impl FnOnce() -> Result<BoxReady, String>,
) -> Result<Value, String> {
    let how = shell::in_box(runtime, packages_kind, sandbox)?;
    // Not for this box: it is not started for that.
    if let shell::InBox::Answer(said) = how {
        return Ok(said);
    }
    if start()? == BoxReady::SettingUp {
        return Err(shell::SETTING_UP.into());
    }
    let mut out = serde_json::json!({"ok": true, "runtime": runtime, "in_box": true});
    let argv = match how {
        shell::InBox::Answer(said) => return Ok(said),
        shell::InBox::Build(spec, note) => {
            out["version"] = spec.version.into();
            if let Some(note) = note {
                out["note"] = note.into();
            }
            shell::build_argv(conv_id, packages_kind, spec)
        }
        shell::InBox::Packages(names) => {
            let Some(argv) = shell::setup_argv(conv_id, packages_kind, &names) else {
                out["note"] = "already in the box".into();
                return Ok(out);
            };
            out["packages"] = serde_json::json!(names);
            if let Some(note) = shell::setup_note(packages_kind) {
                out["note"] = note.into();
            }
            argv
        }
    };
    let engine = engine.ok_or_else(|| NO_ENGINE.to_string())?;
    // A fresh key per call: a failed install runs again, never replays its answer.
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let op = OperationKey(format!("setup:{conv_id}:{}", SEQ.fetch_add(1, Ordering::Relaxed)));
    let job = JobSpec { program: argv[0].clone(), args: argv[1..].to_vec(), cwd: None, env: Vec::new(), timeout: SETUP_LIMIT };
    let ran = engine.run(&op, &OwnerKey::new(conv_id, conv_id), &job).map_err(|e| e.to_string())?;
    if ran.exit_code == 0 {
        return Ok(out);
    }
    let last = |bytes: &[u8]| String::from_utf8_lossy(bytes).lines().map(str::trim).rfind(|l| !l.is_empty()).map(String::from);
    Err(last(&ran.stderr).or_else(|| last(&ran.stdout)).unwrap_or_else(|| format!("the install exited with {}", ran.exit_code)))
}

/// `sandbox_setup(runtime)` for a sandbox that runs as a Linux box: install the runtime's
/// packages inside `ducky-<chat>` with its OS's package manager, or its publisher's pinned build
/// (`shell::in_box`). Refusals (`USE_PIP`, an
/// unknown runtime) come back unchanged and nothing runs. Blocks (it may start the machine
/// and the box, and the install takes minutes): call it off the async thread.
pub fn setup_in_box(conv_id: &str, sandbox: &Path, runtime: &str) -> Result<Value, String> {
    let vm = connected_for(conv_id);
    let engine = vm.as_ref().map(|vm| vm.as_ref() as &dyn Commands);
    setup_in_box_at(engine, conv_id, sandbox, shell::packages_kind(conv_id), runtime, || start_box(conv_id, sandbox))
}

/// The caps level for this boot of `machine` (what its boxes, runs and stacks get). On a machine
/// that is up it is decided now when nothing has decided it yet (one `podman info` per boot);
/// `Watched` while the machine is not up. Never wakes or starts the machine.
pub fn caps_level(machine: &Machine) -> CapsLevel {
    let vm = match machine {
        Machine::Shared => VM.get().cloned(),
        own => Some(vm_of(own)),
    };
    let Some(vm) = vm else { return CapsLevel::Watched };
    if vm.engine.state() == EngineState::Ready { decide_caps(&vm) } else { vm.caps_level() }
}

/// `podman <args>` on a machine that is already up; anything else answers a sentence and
/// stays as it is (the run's start rule never fires on a ready machine). Blocks.
// ponytail: a machine that falls asleep between the check and the run is woken by it; rare, the idle hold window.
pub(super) fn quiet_podman(engine: Option<&dyn Engine>, args: &[String]) -> Result<Vec<u8>, String> {
    let engine = engine.ok_or_else(|| "Ducky's Linux VM isn't set up on this PC.".to_string())?;
    match engine.state() {
        EngineState::Ready => {}
        EngineState::Sleeping | EngineState::Stopping => return Err("Ducky's Linux VM is asleep; it wakes for the next container start.".into()),
        EngineState::Starting => return Err("Ducky's Linux VM is still starting; try again shortly.".into()),
        other => return Err(format!("Ducky's Linux VM isn't ready ({other:?}).")),
    }
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let op = OperationKey(format!("quiet:{}", SEQ.fetch_add(1, Ordering::Relaxed)));
    let job = JobSpec { program: "podman".into(), args: args.to_vec(), cwd: None, env: Vec::new(), timeout: engine::CALL_LIMIT };
    let ran = engine.run(&op, &OwnerKey::new("ducky", "monitor"), &job).map_err(|e| e.to_string())?;
    if ran.exit_code != 0 {
        let why = String::from_utf8_lossy(&ran.stderr).trim().to_string();
        return Err(format!("podman {} failed: {why}", args.first().map_or("", String::as_str)));
    }
    Ok(ran.stdout)
}

/// `resource_control::Sources.podman`: `podman <args>` on one container, named last, in the
/// machine that has it. Blocks; a sleeping or absent machine answers a sentence and stays asleep.
pub fn podman_quiet_named(args: &[String]) -> Result<(), String> {
    podman_quiet(&machine_with(args.last().map_or("", String::as_str)), args)
}

/// `podman <args>` in `machine` when it is up. Blocks; one that sleeps stays asleep.
pub fn podman_quiet(machine: &Machine, args: &[String]) -> Result<(), String> {
    podman_quiet_output(machine, args).map(drop)
}

/// [`podman_quiet`] that answers podman's stdout (`podman top` for the process list).
/// Same rule: only a ready machine runs it; nothing wakes or starts.
pub fn podman_quiet_output(machine: &Machine, args: &[String]) -> Result<Vec<u8>, String> {
    let engine = production_of(machine);
    quiet_podman(engine.as_deref(), args)
}

/// [`cgroup_caps`] through `engine`.
pub(super) fn cgroup_caps_with(engine: Option<&dyn Engine>, container: &str) -> Result<(String, String), String> {
    if container.is_empty() || container.starts_with('-') {
        return Err(format!("{container:?} is not a container name."));
    }
    // The files from inside the container: its own cgroup, the truth.
    let args = ["exec", container, "cat", "/sys/fs/cgroup/memory.max", "/sys/fs/cgroup/cpu.max"].map(String::from);
    let inside = quiet_podman(engine, &args).and_then(|out| {
        let out = String::from_utf8_lossy(&out).into_owned();
        let mut lines = out.lines().map(str::trim).filter(|l| !l.is_empty());
        match (lines.next(), lines.next()) {
            (Some(memory), Some(cpu)) => Ok((memory.to_string(), cpu.to_string())),
            _ => Err(format!("{container}'s cgroup caps were unreadable.")),
        }
    });
    // An image without `cat` (a single static program) can't answer: what Podman set for it.
    inside.or_else(|why| {
        let args = ["inspect", "--type", "container", "--format", SET_CAPS, container].map(String::from);
        let out = quiet_podman(engine, &args).map_err(|_| why.clone())?;
        set_caps(&String::from_utf8_lossy(&out)).ok_or(why)
    })
}

/// A container's caps as Podman set them: bytes and billionths of a core; 0 is no cap.
pub(super) const SET_CAPS: &str = "{{.HostConfig.Memory}} {{.HostConfig.NanoCpus}}";

/// [`SET_CAPS`]' answer in the words of the cgroup's own files.
pub(super) fn set_caps(said: &str) -> Option<(String, String)> {
    let mut numbers = said.split_whitespace().map(|n| n.parse::<u64>().ok());
    let (memory, nano) = (numbers.next()??, numbers.next()??);
    let or_max = |n: u64, text: String| if n == 0 { "max".to_string() } else { text };
    Some((or_max(memory, memory.to_string()), or_max(nano, format!("{} 100000", nano / 10_000))))
}

/// `resource_control::Sources.cgroup`: `container`'s (`memory.max`, `cpu.max`), from the machine
/// that has it. Same rule: never wakes a sleeping machine.
pub fn cgroup_caps(container: &str) -> Result<(String, String), String> {
    let engine = production_of(&machine_with(container));
    cgroup_caps_with(engine.as_deref(), container)
}

impl Vm {
    /// How this engine calls Podman for its machine (the client path and its private profile).
    pub fn podman(&self) -> engine::EngineCmd {
        engine::podman(self.os, &self.paths(), self.engine.machine())
    }
}

/// A read-only listing (`podman ps …`, `podman image ls …`, the volume sizes' `system df`),
/// what the inventory's timer asks. The sizes run every ten minutes while the tab is open:
/// counted as a use, they kept an idle VM up for as long as anyone watched (S9 idle soak, Linux).
pub(super) fn is_listing(job: &JobSpec) -> bool {
    let args: Vec<&str> = job.args.iter().map(String::as_str).collect();
    job.program == "podman" && matches!(args.as_slice(), ["ps", ..] | ["image", "ls", ..] | ["system", "df", ..])
}

/// Where the sandbox folder sits inside a box.
pub const BOX_ROOT: &str = "/sandbox";

/// What a Windows program still needs once its environment was cleared: without `SystemRoot`
/// podman.exe loads neither Winsock nor WMI ("Could not initialize Wbem components", "The
/// requested service provider could not be loaded": the compose preview on a CI runner).
/// Other systems have none of them, so nothing is added there.
pub(super) const SYSTEM_BASICS: [&str; 3] = ["SystemRoot", "windir", "SystemDrive"];

pub(super) fn system_basics(env: &[(String, String)], lookup: impl Fn(&str) -> Option<String>) -> Vec<(String, String)> {
    SYSTEM_BASICS
        .iter()
        .filter(|name| !env.iter().any(|(set, _)| set.eq_ignore_ascii_case(name)))
        .filter_map(|name| lookup(name).map(|value| (name.to_string(), value)))
        .collect()
}

/// [`box_or_why`] with everything passed in: a box only on VM walls (the sandbox's own level,
/// `walls::level::level_for(chat)`: a sandbox set to Linux is on the VM even on a PC with
/// native walls), once `started` is ready,
/// through Ducky's podman client (macOS: `limactl shell <machine> podman`). `Err`: there should
/// be one, and this is why there is none now.
pub fn box_from(level: &super::super::walls::level::Level, sandbox: &Path, started: Result<BoxReady, String>, podman: Option<engine::EngineCmd>) -> Result<Option<apps::VmBox>, String> {
    if *level != super::super::walls::level::Level::Vm {
        return Ok(None);
    }
    let BoxReady::Ready(container) = started? else {
        return Err(shell::SETTING_UP.into());
    };
    let podman = podman.ok_or(NO_ENGINE)?;
    let mut env = podman.env;
    if !podman.first_args.is_empty() {
        // `limactl shell …` runs with the box's cleared environment: it still needs `ssh` on
        // PATH and the account's home.
        env.extend(lima_basics(&macos::lima_home()));
    } else {
        // Every box call (`apps::podman`) clears the environment first.
        let basics = system_basics(&env, |name| std::env::var(name).ok());
        env.extend(basics);
    }
    Ok(Some(apps::VmBox { podman: podman.program, podman_args: podman.first_args, podman_env: env, container, host_root: sandbox.to_path_buf(), box_root: BOX_ROOT.into() }))
}

/// What `limactl shell` needs beside `LIMA_HOME` when its environment was cleared: the
/// system's own `ssh` and the home its Lima folder sits in.
pub(super) fn lima_basics(lima_home: &Path) -> Vec<(String, String)> {
    let mut env = vec![("PATH".to_string(), "/usr/bin:/bin:/usr/sbin:/sbin".to_string())];
    env.extend(lima_home.parent().map(|home| ("HOME".to_string(), home.to_string_lossy().into_owned())));
    env
}

/// `apps::VmFor`: the running box for a program about to start in `cwd`, or `None` when `cwd`
/// is in no sandbox, that sandbox's walls are native, or the box isn't ready: the caller's
/// wrapper then refuses (`IN_THE_VM`) and nothing runs unwalled. Blocks (it may
/// start the machine and the box): `walls.rs` connects it with `apps::connect_vm(box_for)`.
pub fn box_for(cwd: &Path) -> Option<apps::VmBox> {
    box_or_why(cwd).ok().flatten()
}

/// [`box_for`], with the reason when a sandbox on VM walls has no box to give now.
pub fn box_or_why(cwd: &Path) -> Result<Option<apps::VmBox>, String> {
    let owner = super::super::paths::owner_of(cwd);
    if owner.is_empty() {
        return Ok(None);
    }
    let level = super::super::walls::level::level_for(&owner);
    if level != super::super::walls::level::Level::Vm {
        return Ok(None);
    }
    let sandbox = super::super::paths::sandbox_dir(&owner, false)?;
    let podman = podman_of(&machine_of(&owner));
    box_from(&level, &sandbox, start_box(&owner, &sandbox), podman)
}
