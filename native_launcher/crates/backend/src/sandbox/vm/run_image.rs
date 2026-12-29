//! One-off image runs (S7.1): `sandbox_run(command, image=…)` runs `sh -c <command>` in a
//! throwaway container inside Ducky's Linux VM. Walled code never talks to Podman: the
//! backend hands the engine one argv (never a shell string), with only the chat's `work`
//! folder mounted, the caps the OS can hold ([`super::caps::limit_flags`]: none on a
//! `Watched` machine, where crun refuses them and the watchdog holds them) and no new
//! privileges.
//!
//! The image is resolved through [`Resolver`] (S7.18's registry port) before anything
//! starts: a private image needs this project's grant, and an offline PC only runs what is
//! already cached. A missing pull runs first and counts against the run's timeout.

use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use super::caps::{limit_flags, CapsLevel};
use super::{Engine, EngineState, JobSpec, OperationKey, OwnerKey, VmError};

pub const PIDS_LIMIT: u32 = 2048;
/// How long `podman rm -f` may take after a run timed out.
pub const CLEANUP_TIMEOUT: Duration = Duration::from_secs(30);
pub const TIMED_OUT: &str = "command timed out";
/// A run `sandbox_stop` (the person or the agent) ended.
pub const STOPPED_BY_YOU: &str = "Stopped by you.";
/// A run the engine reports `OOMKilled`: never exit 137 alone, which a plain kill gives too.
pub const MEMORY_CAP: &str = "Stopped: container hit its memory cap.";
/// Containers [`stop`] ended, so their run answers [`STOPPED_BY_YOU`].
static STOPPED: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
const MAX_STOPPED: usize = 256;
/// Run names [`stop`] ended. No run wants one again, so a container under one is removed
/// whenever it shows up ([`reap_stopped`], on each inventory read), however late its create
/// landed. The oldest goes past [`MAX_STOPPED`].
static DEAD: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
/// A fresh key for each reaping `rm` (a key answers once).
static REAPS: AtomicU64 = AtomicU64::new(0);
const MAX_NAME: usize = 255;

/// `^[a-z0-9][a-z0-9._/:@-]{0,254}$`: a name never starts with `-`, so it can't be an option.
pub fn image_ok(name: &str) -> Result<(), String> {
    let mut chars = name.chars();
    let first_ok = chars.next().is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit());
    let rest_ok = chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "._/:@-".contains(c));
    if first_ok && rest_ok && name.len() <= MAX_NAME {
        Ok(())
    } else {
        Err(format!("Not an image name: {name}"))
    }
}

/// What the registry port (S7.18) found for an image this owner may use.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Resolved {
    /// The immutable local image id (or pinned digest) that runs: never the tag.
    pub id: String,
    /// Already in the VM's image store: no pull needed.
    pub cached: bool,
}

/// Why an image can't run for this owner.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Unresolved {
    /// Private image and no matching local grant for this project.
    NoGrant { registry: String },
    /// Not cached and Ducky is offline (or the policy says cache only).
    NotCached,
    Failed(String),
}

/// S7.18's registry port. Public by default; private pulls happen only on the backend with
/// a grant, never with credentials inside a sandbox.
pub trait Resolver {
    fn resolve(&self, owner: &OwnerKey, image: &str) -> Result<Resolved, Unresolved>;
    /// Pull `resolved` for `owner` within `timeout`.
    fn pull(&self, owner: &OwnerKey, image: &str, resolved: &Resolved, timeout: Duration) -> Result<(), Unresolved>;
    /// Whether the VM's store already has `image`, read without asking its registry
    /// ([`Self::resolve`] may fetch). Not known is `false`: a closed registry then stays closed.
    fn in_store(&self, _owner: &OwnerKey, _image: &str) -> bool {
        false
    }
}

/// The person's rules a run asks before it starts anything: the extra flags a project may
/// have, whether an image may run, and whether its registry may be reached. An error is the
/// sentence that stops the run.
#[derive(Clone, Copy)]
pub struct Rules {
    pub flags: fn(&str, &str) -> Result<Vec<String>, String>,
    /// By its name alone, before the image is looked up (that look may download it).
    pub listed: fn(&str, &str) -> Result<(), String>,
    pub allowed: fn(&str, &str, &str) -> Result<(), String>,
    pub may_reach: fn(&str, &str, &str) -> Result<(), String>,
}

/// The rules the person set.
pub const RULES: Rules =
    Rules { flags: crate::sandbox::extras::flags, listed: crate::sandbox::signatures::listed, allowed: crate::sandbox::signatures::allowed, may_reach: crate::sandbox::net_rules::may_reach };

/// `image` resolved, allowed and in the VM's store, ready to run for `owner` in `project` (the
/// rules are the project's; `owner` is whose registry login counts). The registry rule comes before the resolve, which may fetch; an image
/// built here or already in the store needs no registry. Refused: nothing is pulled.
pub fn ready_image(resolver: &dyn Resolver, rules: &Rules, owner: &OwnerKey, project: &str, image: &str, timeout: Duration) -> Result<Resolved, String> {
    (rules.listed)(&owner.chat, image)?;
    let r = crate::sandbox::registry::Reference::parse(image);
    if !r.is_local() {
        if let Err(why) = (rules.may_reach)(&owner.chat, project, &r.registry) {
            if !resolver.in_store(owner, image) {
                return Err(why);
            }
        }
    }
    let resolved = resolver.resolve(owner, image).map_err(|why| unresolved_message(image, &why))?;
    (rules.allowed)(&owner.chat, image, &resolved.id)?;
    if !resolved.cached {
        resolver.pull(owner, image, &resolved, timeout).map_err(|why| unresolved_message(image, &why))?;
    }
    Ok(resolved)
}

pub fn unresolved_message(image: &str, why: &Unresolved) -> String {
    match why {
        Unresolved::NoGrant { registry } => format!(
            "{image} is private and this project has no access to {registry}. Reconnect {registry} in the Sandbox tab's Images page; \
             Ducky never asks for a login inside a sandbox."
        ),
        Unresolved::NotCached => format!("{image} isn't on this PC and Ducky can't pull it now (offline). Pull it once online, or use an image that is."),
        Unresolved::Failed(why) => format!("Could not get {image}: {why}"),
    }
}

/// Whether images can run here, and why not (`images`, `images_why` in open_sandbox/status).
/// Reads the state only: a sleeping VM stays asleep.
pub fn availability(engine: Option<&dyn Engine>) -> (bool, String) {
    let Some(engine) = engine else {
        return (false, "Ducky's Linux VM is not set up on this PC yet, so images can't run.".into());
    };
    match engine.state() {
        EngineState::Ready | EngineState::Starting | EngineState::Sleeping => (true, String::new()),
        EngineState::Refused { reason, fix } => (false, format!("Images can't run here: {reason}. Fix: {fix}.")),
        EngineState::Absent => (false, "Ducky's Linux VM is not installed: install it from Settings to run images.".into()),
        EngineState::Stale => (false, "Ducky's Linux VM is out of date: update it in Settings to run images.".into()),
        EngineState::Stopping => (false, "Ducky's Linux VM is stopping: try again in a moment.".into()),
    }
}

/// The engine, ready to take a run (a sleeping one wakes on the run itself), or the fix.
pub fn ensure_ready(engine: Option<&dyn Engine>) -> Result<&dyn Engine, String> {
    match (engine, availability(engine)) {
        (Some(engine), (true, _)) => Ok(engine),
        (_, (_, why)) => Err(why),
    }
}

static RUNS: AtomicU64 = AtomicU64::new(0);

/// The chat id cut to what a container name takes (`chat` when nothing is left).
pub fn chat_key(chat: &str) -> String {
    let key: String = chat.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-').take(36).collect::<String>().to_ascii_lowercase();
    if key.is_empty() { "chat".into() } else { key }
}

/// `ducky-<ownerKey>-run-<n>`.
pub fn container_name(owner: &OwnerKey, n: u64) -> String {
    format!("ducky-{}-run-{n}", chat_key(&owner.chat))
}

/// Whether `name` is an image run's container ([`container_name`]): one-shot, removed when
/// it ends or is stopped, never started again.
pub fn is_run_name(name: &str) -> bool {
    name.starts_with("ducky-") && name.rsplit_once("-run-").is_some_and(|(_, n)| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()))
}

/// The caps a run asks the OS for.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Caps {
    pub level: CapsLevel,
    pub memory_mb: u64,
    pub cpus: f64,
}

/// The `podman run` argv: one item per argument. Only `work` is mounted, Podman's default
/// network, never `--privileged` or `--network host`.
#[cfg(test)]
pub fn run_args(name: &str, chat: &str, caps: Caps, work: &Path, image_id: &str, command: &str) -> Vec<String> {
    run_args_with(name, chat, caps, work, &[], image_id, command)
}

/// The `podman run` argv: one item per argument. Only `work` is mounted, on Podman's default
/// network, never `--privileged` or `--network host`. The project's own flags ([`Rules::flags`])
/// stand right before the image.
fn run_args_with(name: &str, chat: &str, caps: Caps, work: &Path, extra: &[String], image_id: &str, command: &str) -> Vec<String> {
    // The folder as the machine sees it (on Windows under `/ducky/data`, never `/mnt/c/Users/…`).
    let on_pc = work.to_string_lossy().into_owned();
    let (label, mount) = (format!("ducky.chat={chat}"), format!("{}:/work", super::paths::machine_path(&on_pc).unwrap_or(on_pc)));
    // No `--rm`: an ended run is inspected (`OOMKilled`) before [`run_named`] removes it.
    // `ducky.run`: this backend's run, so a later run knows the container as a gone backend's
    // orphan and the idle stop doesn't keep the VM up for it (`engine::held_by`).
    let run = format!("{}={}", super::engine::RUN_LABEL, super::engine::run_id());
    let mut args: Vec<String> = ["run", "--name", name, "--label", label.as_str(), "--label", run.as_str(), "--pull=never"].map(String::from).into();
    args.extend(limit_flags(caps.level, caps.memory_mb, caps.cpus, PIDS_LIMIT));
    args.extend(["--security-opt", "no-new-privileges", "-v", mount.as_str(), "-w", "/work"].map(String::from));
    args.extend(extra.iter().cloned());
    args.extend([image_id, "sh", "-c", command].map(String::from));
    args
}

/// What `podman run` is given for a resolved image. The resolved id is the image's manifest
/// digest (`registry::Resolver`), and a bare `sha256:<digest>` is read as an image only by
/// newer Podman: 4.9.3 on Ubuntu answered "image not known" (exit 125) for an image it had
/// just pulled. `<registry>/<repository>@<digest>` is the name the pull itself used and every
/// Podman reads it; still the checked digest, never the tag. An image built here (`localhost/…`)
/// was not pulled under such a name and keeps its digest.
pub fn run_reference(image: &str, digest: &str) -> String {
    let r = crate::sandbox::registry::Reference::parse(image);
    if r.is_local() { digest.to_string() } else { format!("{}@{digest}", r.scope()) }
}

pub struct Request<'a> {
    pub owner: &'a OwnerKey,
    pub image: &'a str,
    pub command: &'a str,
    /// The chat's own sandbox `work` folder, the only mount.
    pub work: &'a Path,
    pub caps: Caps,
    /// Covers the pull and the run together.
    pub timeout: Duration,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Outcome {
    pub container: String,
    pub image_id: String,
    pub output: String,
    /// None when the run timed out.
    pub exit_code: Option<i32>,
    pub error: Option<String>,
}

/// Next unique container name for an image run.
pub fn next_container_name(owner: &OwnerKey) -> String {
    container_name(owner, RUNS.fetch_add(1, Ordering::Relaxed) + 1)
}

/// Validate, refuse, resolve, pull if needed, run, and clean up on a timeout.
pub fn run(engine: Option<&dyn Engine>, resolver: &dyn Resolver, req: &Request) -> Result<Outcome, String> {
    run_named(engine, resolver, req, next_container_name(req.owner))
}

/// Like [`run`], using a caller-chosen container name (so `sandbox_stop` can stop it by name).
pub fn run_named(engine: Option<&dyn Engine>, resolver: &dyn Resolver, req: &Request, name: String) -> Result<Outcome, String> {
    run_ruled(engine, resolver, &RULES, req, name)
}

/// [`run_named`] with the rules given.
fn run_ruled(engine: Option<&dyn Engine>, resolver: &dyn Resolver, rules: &Rules, req: &Request, name: String) -> Result<Outcome, String> {
    image_ok(req.image)?;
    let why = crate::sandbox::policy::refusal(req.command);
    if !why.is_empty() {
        return Err(why.into());
    }
    let engine = ensure_ready(engine)?;
    let mut extra = (rules.flags)(&req.owner.chat, &req.owner.sandbox)?;
    // The chat's keys, by name alone: a value never stands in an argument.
    let keys = crate::sandbox::key_gate::for_run(&req.owner.chat).env;
    extra.extend(keys.iter().flat_map(|(name, _)| ["-e".to_string(), name.clone()]));
    // Held from before the wake until the run is answered: the image check, the pull and its
    // read-back are no job of the engine, so nothing else kept the machine up for them. On
    // macOS a five-minute pull outlived the idle time, the VM stopped, and the read-back
    // answered "was pulled but can't be read back" (vm-x64-guests, Dec 2026).
    let _held = engine.hold();
    // The image check asks the engine's own Podman, and a stopped machine answers it with a
    // failed dial that reads as "offline": wake first, as the run's job would. Before the
    // clock starts: the wake is not the run's time.
    engine.wake().map_err(|error| error.to_string())?;
    let started = Instant::now();
    let resolved = ready_image(resolver, rules, req.owner, &req.owner.sandbox, req.image, req.timeout)?;
    let left = req.timeout.saturating_sub(started.elapsed());
    let timed_out = |output: String| Outcome { container: name.clone(), image_id: resolved.id.clone(), output, exit_code: None, error: Some(TIMED_OUT.into()) };
    if left.is_zero() {
        return Ok(timed_out(format!("Pulling {} took the whole timeout; run it again to use the pulled image.", req.image)));
    }
    let job = JobSpec {
        program: "podman".into(),
        args: run_args_with(&name, &req.owner.chat, req.caps, req.work, &extra, &run_reference(req.image, &resolved.id), req.command),
        cwd: None,
        env: keys,
        timeout: left,
    };
    let stopped_first = |name: String| Outcome { container: name, image_id: resolved.id.clone(), output: String::new(), exit_code: Some(137), error: Some(STOPPED_BY_YOU.into()) };
    // A stop that came before the container (S9.26): never start it. Started anyway, it ran
    // `sleep 3600` on with its client holding a job place, and the places ran out.
    // ponytail: a stop landing between this look and the job's start is caught by its cancel.
    if take_stopped(&name) {
        return Ok(stopped_first(name));
    }
    let ran = engine.run(&OperationKey(format!("run-image-{name}")), req.owner, &job);
    // Stopped while its job ran and the job ended some other way than cancelled (its killed
    // client answered an exit or an error): the stop's own `rm` already answered under
    // `rm-<name>`, so `remove` here was that cached answer and never reached Podman (macOS
    // soak: two `created` containers outlived a stop answered `stopped:true`). One `rm` under
    // its own key now; a create landing later still is [`reap_stopped`]'s, at the next read.
    if !matches!(ran, Err(VmError::Cancelled(_))) && is_dead(&name) && take_stopped(&name) {
        let _ = rm(engine, req.owner, &name, &format!("rm-stopped-{name}"));
        return Ok(match ran {
            Ok(out) => {
                let mut output = String::from_utf8_lossy(&out.stdout).into_owned();
                output.push_str(&String::from_utf8_lossy(&out.stderr));
                Outcome { container: name, image_id: resolved.id.clone(), output, exit_code: Some(out.exit_code), error: Some(STOPPED_BY_YOU.into()) }
            }
            Err(_) => stopped_first(name),
        });
    }
    match ran {
        Err(VmError::Cancelled(_)) => {
            // [`stop`] cancelled it before its container was seen: one made late goes too.
            remove_late(engine, req.owner, &name);
            take_stopped(&name);
            Ok(stopped_first(name))
        }
        Ok(out) => {
            let mut output = String::from_utf8_lossy(&out.stdout).into_owned();
            output.push_str(&String::from_utf8_lossy(&out.stderr));
            let stopped = take_stopped(&name);
            let error = if stopped {
                Some(STOPPED_BY_YOU.to_string())
            } else if out.exit_code == 137 && oom_killed(engine, req.owner, &name) {
                Some(MEMORY_CAP.to_string())
            } else {
                None
            };
            remove(engine, req.owner, &name);
            Ok(Outcome { container: name, image_id: resolved.id, output, exit_code: Some(out.exit_code), error })
        }
        Err(VmError::TimedOut { .. }) => {
            remove(engine, req.owner, &name);
            Ok(timed_out(String::new()))
        }
        Err(error) => Err(error.to_string()),
    }
}

/// Whether the engine says memory killed the ended container `name`.
fn oom_killed(engine: &dyn Engine, owner: &OwnerKey, name: &str) -> bool {
    let job = JobSpec { program: "podman".into(), args: super::exit::inspect_args(name), cwd: None, env: Vec::new(), timeout: CLEANUP_TIMEOUT };
    let Ok(out) = engine.run(&OperationKey(format!("inspect-{name}")), owner, &job) else { return false };
    let inspect = String::from_utf8_lossy(&out.stdout);
    matches!(super::exit::why_it_ended(&super::exit::Seen { inspect: &inspect, ..Default::default() }), Some(super::exit::Ended::Cap { .. }))
}

/// `sandbox_stop` on a running image run: its answer says it was stopped, never a memory cap.
/// True when the container is gone.
pub fn stop(engine: &dyn Engine, owner: &OwnerKey, name: &str) -> bool {
    {
        let mut stopped = STOPPED.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        // A stop whose run never comes back to read it stays; past this many the oldest goes.
        if stopped.len() >= MAX_STOPPED {
            stopped.remove(0);
        }
        stopped.push(name.to_string());
    }
    mark_dead(name);
    match rm(engine, owner, name, &format!("rm-{name}")) {
        Some(Gone::Removed) => true,
        // Not made yet (the run is still resolving, waking or waiting for a job place): its
        // job is cancelled, or [`run_named`] sees the stop before it starts anything.
        Some(Gone::NeverMade) => {
            let _ = engine.cancel(&OperationKey(format!("run-image-{name}")), super::CancelReason::ByCaller);
            true
        }
        None => false,
    }
}

/// `podman rm -f -t 0 <name>`: an ended or timed-out run's container never outlives it. True
/// when it is gone (removed now, or already). `-t 0`: a stop is a kill, never Podman's 10 s
/// wait for a `sh` that ignores SIGTERM.
pub fn remove(engine: &dyn Engine, owner: &OwnerKey, name: &str) -> bool {
    // ponytail: best effort; the inventory sweep (S6.17 reconcile) catches a container this misses.
    rm(engine, owner, name, &format!("rm-{name}")).is_some()
}

#[derive(Debug, PartialEq)]
enum Gone {
    Removed,
    /// Podman has no container by that name.
    NeverMade,
}

/// One `rm` under `key` (a key answers once: a second removal needs its own). None: it failed.
fn rm(engine: &dyn Engine, owner: &OwnerKey, name: &str, key: &str) -> Option<Gone> {
    let job = JobSpec { program: "podman".into(), args: rm_args(name), cwd: None, env: Vec::new(), timeout: CLEANUP_TIMEOUT };
    let out = engine.run(&OperationKey(key.into()), owner, &job).ok()?;
    // `rm -f` names what it removed and is silent, exit 0, for a name it never had (Podman
    // 6.2.1 in Ducky's machine, S9.26); without `-f` semantics it says "no such container".
    if out.exit_code == 0 && String::from_utf8_lossy(&out.stdout).lines().any(|line| line.trim() == name) {
        return Some(Gone::Removed);
    }
    let never = out.exit_code == 0 || String::from_utf8_lossy(&out.stderr).to_lowercase().contains("no such container");
    never.then_some(Gone::NeverMade)
}

/// The waits before each look for a container a cancelled run made late, about
/// [`CLEANUP_TIMEOUT`] in all.
const LATE_LOOKS: [Duration; 5] = if cfg!(test) {
    [Duration::ZERO; 5]
} else {
    [Duration::ZERO, Duration::from_secs(1), Duration::from_secs(3), Duration::from_secs(8), Duration::from_secs(15)]
};

/// A run [`stop`] cancelled before its container was seen. Its `podman run` was killed, but a
/// create it had already sent still lands in the VM after that, as a `created` container no
/// run owns (macOS soak: four of them, each a run `sandbox_stop` had answered as removed).
/// So the name is removed again over [`LATE_LOOKS`] until a removal takes something or the
/// time is up. Each look has its own key: a key answers once. The number of `rm`s it ran.
#[allow(clippy::disallowed_methods)] // sync: the cancelled run's own blocking thread
fn remove_late(engine: &dyn Engine, owner: &OwnerKey, name: &str) -> usize {
    for (i, wait) in LATE_LOOKS.iter().enumerate() {
        std::thread::sleep(*wait);
        let key = if i == 0 { format!("rm-cancelled-{name}") } else { format!("rm-cancelled-{name}-{i}") };
        if rm(engine, owner, name, &key) == Some(Gone::Removed) {
            return i + 1;
        }
    }
    LATE_LOOKS.len()
}

fn rm_args(name: &str) -> Vec<String> {
    ["rm", "-f", "-t", "0", name].map(String::from).into()
}

fn mark_dead(name: &str) {
    let mut dead = DEAD.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if !dead.iter().any(|n| n == name) {
        if dead.len() >= MAX_STOPPED {
            dead.remove(0);
        }
        dead.push(name.to_string());
    }
}

fn is_dead(name: &str) -> bool {
    DEAD.lock().unwrap_or_else(std::sync::PoisonError::into_inner).iter().any(|n| n == name)
}

/// The containers among `listed` (an inventory's names) that runs [`stop`] ended, removed now:
/// a create that landed after every `rm` the cancelled run sent is still caught here, at the
/// next read. Returns the names removed (the read leaves them out); one that would not go
/// stays listed and is tried again at the next read.
pub fn reap_stopped<'a>(engine: &dyn Engine, owner: &OwnerKey, listed: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let dead: Vec<String> = listed.into_iter().filter(|n| is_dead(n)).map(String::from).collect();
    let mut removed = Vec::new();
    for name in dead {
        let key = format!("rm-dead-{name}-{}", REAPS.fetch_add(1, Ordering::Relaxed));
        // Gone either way (removed now, or by someone else since the listing).
        if rm(engine, owner, &name, &key).is_some() {
            DEAD.lock().unwrap_or_else(std::sync::PoisonError::into_inner).retain(|n| *n != name);
            removed.push(name);
        }
    }
    removed
}

/// Whether [`stop`] ended `name`; read once.
fn take_stopped(name: &str) -> bool {
    let mut stopped = STOPPED.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let at = stopped.iter().position(|n| n == name);
    at.map(|at| stopped.remove(at)).is_some()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::super::{Capacity, Commands, Health, Installer, JobResult, Recovery, Services, Storage, VmResult};
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::sync::{Arc, Mutex};

    type Answer = Box<dyn Fn(&JobSpec) -> VmResult<JobResult> + Send + Sync>;

    /// An engine that records every job and answers through `answer`.
    pub struct Recorder {
        pub state: EngineState,
        pub jobs: Mutex<Vec<JobSpec>>,
        /// Each job's operation key, in order.
        pub keys: Mutex<Vec<String>>,
        /// Operation keys cancelled.
        pub cancels: Mutex<Vec<String>>,
        answer: Answer,
    }

    pub fn said(exit_code: i32, stdout: &str) -> VmResult<JobResult> {
        Ok(JobResult { exit_code, stdout: stdout.as_bytes().to_vec(), stderr: Vec::new() })
    }

    impl Recorder {
        /// Every job exits 0 printing `x86_64`.
        pub fn new(state: EngineState) -> Self {
            Self::with(state, |_| said(0, "x86_64\n"))
        }
        pub fn with(state: EngineState, answer: impl Fn(&JobSpec) -> VmResult<JobResult> + Send + Sync + 'static) -> Self {
            Self { state, jobs: Mutex::default(), keys: Mutex::default(), cancels: Mutex::default(), answer: Box::new(answer) }
        }
        /// `podman run` times out; everything else exits 0.
        pub fn timing_out() -> Self {
            Self::with(EngineState::Ready, |job| if job.args[0] == "run" { Err(VmError::TimedOut { after: job.timeout }) } else { said(0, "") })
        }
        pub fn jobs(&self) -> Vec<JobSpec> {
            self.jobs.lock().unwrap().clone()
        }
        /// The argv of every job, first word first.
        pub fn argvs(&self) -> Vec<Vec<String>> {
            self.jobs().into_iter().map(|job| job.args).collect()
        }
    }

    impl Commands for Recorder {
        fn run(&self, op: &OperationKey, _owner: &OwnerKey, job: &JobSpec) -> VmResult<JobResult> {
            job.validate()?;
            self.jobs.lock().unwrap().push(job.clone());
            self.keys.lock().unwrap().push(op.0.clone());
            (self.answer)(job)
        }
        fn cancel(&self, op: &OperationKey, _reason: super::super::CancelReason) -> VmResult<()> {
            self.cancels.lock().unwrap().push(op.0.clone());
            Ok(())
        }
    }
    impl Health for Recorder {
        fn state(&self) -> EngineState {
            self.state.clone()
        }
    }
    impl Storage for Recorder {}
    impl Capacity for Recorder {}
    impl Services for Recorder {}
    impl Recovery for Recorder {}
    impl Installer for Recorder {}

    /// S7.18 fixture: public images resolve; `private/…` needs a grant; `offline` serves the cache only.
    pub struct Registry {
        pub cached: Vec<&'static str>,
        pub granted: bool,
        pub offline: bool,
        pub pulls: Mutex<u32>,
    }

    impl Registry {
        pub fn public() -> Self {
            Self { cached: Vec::new(), granted: false, offline: false, pulls: Mutex::new(0) }
        }
    }

    impl Resolver for Registry {
        fn resolve(&self, _owner: &OwnerKey, image: &str) -> Result<Resolved, Unresolved> {
            if image.starts_with("private/") && !self.granted {
                return Err(Unresolved::NoGrant { registry: "registry.example".into() });
            }
            let cached = self.cached.contains(&image);
            if self.offline && !cached {
                return Err(Unresolved::NotCached);
            }
            Ok(Resolved { id: format!("sha256:{}", image.len()), cached })
        }
        fn pull(&self, _owner: &OwnerKey, _image: &str, _resolved: &Resolved, _timeout: Duration) -> Result<(), Unresolved> {
            *self.pulls.lock().unwrap() += 1;
            Ok(())
        }
        fn in_store(&self, _owner: &OwnerKey, image: &str) -> bool {
            self.cached.contains(&image)
        }
    }

    /// Nothing allowed and nothing refused, whatever this PC's own rules say.
    pub const NO_RULES: Rules = Rules { flags: |_, _| Ok(Vec::new()), listed: |_, _| Ok(()), allowed: |_, _, _| Ok(()), may_reach: |_, _, _| Ok(()) };
    pub const UNSIGNED: Rules = Rules { allowed: |_, image, _| Err(format!("{image} is not signed by a name you allow; nothing ran.")), ..NO_RULES };
    pub const CLOSED: Rules = Rules { may_reach: |_, _, host| Err(format!("This project may not reach {host}; nothing was pulled.")), ..NO_RULES };
    pub const FUSE: Rules = Rules { flags: |_, _| Ok(vec!["--device".into(), "/dev/fuse".into()]), ..NO_RULES };

    fn owner() -> OwnerKey {
        OwnerKey::new("Chat-1_x", "box")
    }

    fn req<'a>(owner: &'a OwnerKey, image: &'a str, command: &'a str) -> Request<'a> {
        let caps = Caps { level: CapsLevel::Total, memory_mb: 1024, cpus: 2.0 };
        Request { owner, image, command, work: Path::new("/sandboxes/chat-1/work"), caps, timeout: Duration::from_secs(60) }
    }

    #[test]
    fn no_allowance_changes_no_argument() {
        let caps = Caps { level: CapsLevel::Total, memory_mb: 512, cpus: 1.0 };
        let plain = run_args("n", "c", caps, Path::new("/w"), "img", "ls");
        assert_eq!(plain[plain.len() - 8..], ["-v", "/w:/work", "-w", "/work", "img", "sh", "-c", "ls"], "nothing between the folder and the image");
        let run = |rules: &Rules| {
            let engine = Recorder::new(EngineState::Ready);
            run_ruled(Some(&engine), &Registry::public(), rules, &req(&owner(), "alpine", "ls"), "n".into()).unwrap();
            engine.argvs()[0].clone()
        };
        let (without, with) = (run(&NO_RULES), run(&FUSE));
        let at = with.iter().position(|a| a == "--device").expect("the allowed device is asked for");
        assert_eq!(with[at + 1], "/dev/fuse");
        assert!(with[at + 2].starts_with("docker.io/library/alpine@"), "before the image: {with:?}");
        assert_eq!([&with[..at], &with[at + 2..]].concat(), without, "the rest is the same");
    }

    #[test]
    fn a_refused_signature_starts_nothing() {
        let (engine, registry) = (Recorder::new(EngineState::Ready), Registry::public());
        let why = run_ruled(Some(&engine), &registry, &UNSIGNED, &req(&owner(), "alpine", "ls"), "n".into()).unwrap_err();
        assert_eq!(why, "alpine is not signed by a name you allow; nothing ran.");
        assert!(engine.jobs().is_empty());
        assert_eq!(*registry.pulls.lock().unwrap(), 0);
    }

    #[test]
    fn a_blocked_registry_pulls_nothing() {
        /// A registry nobody may ask: a resolve may fetch, so it is not reached either.
        struct Unasked;
        impl Resolver for Unasked {
            fn resolve(&self, _: &OwnerKey, _: &str) -> Result<Resolved, Unresolved> {
                panic!("asked a blocked registry")
            }
            fn pull(&self, _: &OwnerKey, _: &str, _: &Resolved, _: Duration) -> Result<(), Unresolved> {
                panic!("pulled from a blocked registry")
            }
        }
        let engine = Recorder::new(EngineState::Ready);
        let run = |resolver: &dyn Resolver, image: &str| run_ruled(Some(&engine), resolver, &CLOSED, &req(&owner(), image, "ls"), "n".into());
        assert_eq!(run(&Unasked, "ghcr.io/a/b:1").unwrap_err(), "This project may not reach ghcr.io; nothing was pulled.");
        assert!(engine.jobs().is_empty());
        // What is here already, or was built here, needs no registry.
        let here = Registry { cached: vec!["alpine", "localhost/ducky-ab/app:1"], ..Registry::public() };
        assert!(run(&here, "alpine").is_ok());
        assert!(run(&here, "localhost/ducky-ab/app:1").is_ok());
        assert_eq!(*here.pulls.lock().unwrap(), 0);
    }

    #[test]
    fn an_image_off_the_list_is_never_looked_up() {
        struct Unasked;
        impl Resolver for Unasked {
            fn resolve(&self, _: &OwnerKey, _: &str) -> Result<Resolved, Unresolved> {
                panic!("the look may download it")
            }
            fn pull(&self, _: &OwnerKey, _: &str, _: &Resolved, _: Duration) -> Result<(), Unresolved> {
                panic!("nothing is pulled")
            }
        }
        let rules = Rules { listed: |_, image| Err(format!("{image} is not on the list.")), ..NO_RULES };
        assert_eq!(ready_image(&Unasked, &rules, &owner(), "shop", "alpine", Duration::from_secs(1)).unwrap_err(), "alpine is not on the list.");
    }

    #[test]
    fn a_refused_flag_starts_nothing() {
        let engine = Recorder::new(EngineState::Ready);
        let rules = Rules { flags: |_, _| Err("The gate is not up.".into()), ..NO_RULES };
        assert_eq!(run_ruled(Some(&engine), &Registry::public(), &rules, &req(&owner(), "alpine", "ls"), "n".into()).unwrap_err(), "The gate is not up.");
        assert!(engine.jobs().is_empty());
    }

    #[test]
    fn image_names_follow_the_pattern() {
        for good in ["alpine", "alpine:latest", "docker.io/library/alpine:3.20", "ghcr.io/a/b@sha256:abc", "0x/y_z.v-1"] {
            assert!(image_ok(good).is_ok(), "{good}");
        }
        let long = "a".repeat(256);
        for bad in ["", "-v", "--privileged", "Alpine", "a b", "a;rm", "a\0b", long.as_str()] {
            assert_eq!(image_ok(bad), Err(format!("Not an image name: {bad}")));
        }
        assert!(image_ok(&"a".repeat(255)).is_ok());
    }

    #[test]
    fn a_run_mounts_only_work_with_caps_and_separate_argv() {
        let engine = Recorder::new(EngineState::Ready);
        let out = run(Some(&engine), &Registry::public(), &req(&owner(), "alpine:latest", "uname -m; echo 'a b'")).unwrap();
        assert_eq!(out.exit_code, Some(0));
        assert_eq!(out.output, "x86_64\n");
        let jobs = engine.jobs();
        assert_eq!(jobs.len(), 2, "the run, then its container is removed");
        assert_eq!(jobs[1].args, ["rm", "-f", "-t", "0", out.container.as_str()]);
        let args = &jobs[0].args;
        assert_eq!(jobs[0].program, "podman");
        assert_eq!(args.iter().filter(|a| *a == "-v").count(), 1);
        let mount = &args[args.iter().position(|a| a == "-v").unwrap() + 1];
        assert_eq!(mount, &format!("{}:/work", Path::new("/sandboxes/chat-1/work").display()));
        assert!(!args.iter().any(|a| a == "--rm"), "kept until its end is read: {args:?}");
        assert!(args.contains(&format!("ducky.run={}", super::super::engine::run_id())), "labelled with this backend's run: {args:?}");
        for want in ["--pull=never", "--memory=1024m", "--cpus=2", "--pids-limit=2048", "no-new-privileges", "ducky.chat=Chat-1_x"] {
            assert!(args.iter().any(|a| a.contains(want)), "{want} in {args:?}");
        }
        assert!(!args.iter().any(|a| a == "--privileged" || a == "--network" || a.contains("host")));
        assert_eq!(&args[args.len() - 3..], ["sh", "-c", "uname -m; echo 'a b'"]);
        assert_eq!(args[args.len() - 4], "docker.io/library/alpine@sha256:13", "the resolved digest runs, under the name it was pulled by, not the tag");
        assert_eq!(out.image_id, "sha256:13");
        // Never the bare digest for a pulled image (Podman 4.9.3: "image not known"), never a tag.
        assert_eq!(run_reference("busybox", "sha256:ab"), "docker.io/library/busybox@sha256:ab");
        assert_eq!(run_reference("ghcr.io/a/b:1.2", "sha256:ab"), "ghcr.io/a/b@sha256:ab");
        assert_eq!(run_reference("ghcr.io/a/b@sha256:ab", "sha256:ab"), "ghcr.io/a/b@sha256:ab");
        assert_eq!(run_reference("localhost/ducky-b2e65e88/app:dev", "sha256:cd"), "sha256:cd", "built here: no pulled name");
        assert!(out.container.starts_with("ducky-chat-1x-run-"), "{}", out.container);
    }

    #[test]
    fn bad_images_and_refused_commands_never_reach_the_engine() {
        let engine = Recorder::new(EngineState::Ready);
        assert_eq!(run(Some(&engine), &Registry::public(), &req(&owner(), "-v", "ls")).unwrap_err(), "Not an image name: -v");
        assert!(!run(Some(&engine), &Registry::public(), &req(&owner(), "alpine", "git push origin main")).unwrap_err().is_empty());
        assert!(engine.jobs().is_empty());
    }

    #[test]
    fn a_timed_out_run_removes_its_container() {
        let engine = Recorder::timing_out();
        let out = run(Some(&engine), &Registry::public(), &req(&owner(), "alpine", "sleep 999")).unwrap();
        assert_eq!(out.exit_code, None);
        assert_eq!(out.error.as_deref(), Some(TIMED_OUT));
        let jobs = engine.jobs();
        assert_eq!(jobs.len(), 2);
        assert_eq!(jobs[1].args, ["rm", "-f", "-t", "0", out.container.as_str()]);
    }

    /// S9.26: a stop that reaches Podman before the run's container is made.
    #[test]
    fn a_stop_before_the_container_is_made_never_starts_it() {
        let me = owner();
        let engine = Recorder::new(EngineState::Ready);
        let name = next_container_name(&me);
        // `rm -f` of a name Podman never had: silent, exit 0. The stop holds, and the run's job is cancelled.
        assert!(stop(&engine, &me, &name));
        assert_eq!(*engine.cancels.lock().unwrap(), [format!("run-image-{name}")]);
        let out = run_named(Some(&engine), &Registry::public(), &req(&me, "alpine", "sleep 3600"), name.clone()).unwrap();
        assert_eq!((out.exit_code, out.error.as_deref()), (Some(137), Some(STOPPED_BY_YOU)));
        assert!(!engine.argvs().iter().any(|a| a[0] == "run"), "never started: {:?}", engine.argvs());
        assert!(!STOPPED.lock().unwrap().contains(&name), "read once");
    }

    #[test]
    fn a_run_cancelled_by_a_stop_removes_a_container_made_late() {
        let me = owner();
        let engine = Recorder::with(EngineState::Ready, |job| match job.args[0].as_str() {
            "run" => Err(VmError::Cancelled(super::super::CancelReason::ByCaller)),
            _ => said(0, ""),
        });
        let name = next_container_name(&me);
        let out = run_named(Some(&engine), &Registry::public(), &req(&me, "alpine", "sleep 3600"), name.clone()).unwrap();
        assert_eq!((out.exit_code, out.error.as_deref()), (Some(137), Some(STOPPED_BY_YOU)));
        assert_eq!(engine.argvs().last().unwrap(), &rm_args(&name));
        // Nothing landed: every look ran, each under its own key (`rm-<name>` already answered the stop).
        let keys: Vec<String> = engine.keys.lock().unwrap().iter().filter(|k| k.starts_with("rm-cancelled-")).cloned().collect();
        assert_eq!(keys.len(), LATE_LOOKS.len());
        assert_eq!(keys[0], format!("rm-cancelled-{name}"));
        assert_eq!(keys.iter().collect::<std::collections::BTreeSet<_>>().len(), keys.len(), "{keys:?}");
    }

    /// macOS soak: the killed `podman run`'s create landed after the first removal looked.
    #[test]
    fn a_create_that_lands_after_the_cancel_is_still_removed() {
        let me = owner();
        let name = next_container_name(&me);
        let looks = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (seen, said_name) = (std::sync::Arc::clone(&looks), name.clone());
        // The first two looks find nothing; the third finds the late `created` container and removes it.
        let engine = Recorder::with(EngineState::Ready, move |job| match job.args[0].as_str() {
            "run" => Err(VmError::Cancelled(super::super::CancelReason::ByCaller)),
            "rm" if seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 2 => said(0, &format!("{said_name}\n")),
            _ => said(0, ""),
        });
        let out = run_named(Some(&engine), &Registry::public(), &req(&me, "alpine", "sleep 3600"), name.clone()).unwrap();
        assert_eq!(out.error.as_deref(), Some(STOPPED_BY_YOU));
        assert_eq!(looks.load(std::sync::atomic::Ordering::SeqCst), 3, "it stops looking once the late container is gone");
        // Called directly: a container already there goes at the first look.
        let there = Recorder::with(EngineState::Ready, move |_| said(0, &format!("{name}\n")));
        assert_eq!(remove_late(&there, &me, &out.container), 1);
        assert!(LATE_LOOKS.len() >= 3, "more than one look after the cancel");
    }

    /// A fake host with real containers: `ps` lists them, `rm -f` takes one and names it,
    /// `run` answers through `run` (the client the stop kills).
    fn host(containers: &Arc<Mutex<Vec<String>>>, chat: &str, run: impl Fn() -> VmResult<JobResult> + Send + Sync + 'static) -> Recorder {
        let (there, chat) = (Arc::clone(containers), chat.to_string());
        Recorder::with(EngineState::Ready, move |job| match job.args[0].as_str() {
            "run" => run(),
            "ps" => {
                let rows: Vec<_> = there.lock().unwrap().iter().map(|n| serde_json::json!({"Id": format!("id-{n}"), "Names": [n], "Image": "alpine", "State": "created", "Status": "Created", "Labels": {"ducky.chat": chat}})).collect();
                said(0, &serde_json::Value::Array(rows).to_string())
            }
            "rm" => {
                let name = job.args.last().unwrap().clone();
                let mut there = there.lock().unwrap();
                let had = there.contains(&name);
                there.retain(|n| *n != name);
                said(0, &if had { format!("{name}\n") } else { String::new() })
            }
            _ => said(0, ""),
        })
    }

    /// macOS soak (job 156149014548): `created` containers outlived a stop answered
    /// `stopped:true`. However late the create lands, the next inventory read removes it.
    #[test]
    fn a_create_landing_after_every_rm_is_gone_at_the_next_inventory_read() {
        use crate::sandbox::inventory::{PodmanProbe, Probe};
        let me = owner();
        let containers = Arc::new(Mutex::new(vec!["ducky-other-web".to_string()]));
        let name = next_container_name(&me);
        // The stop lands while the run's job is in the engine, its container not made yet: the
        // stop's own rm finds nothing (another engine here), and the job is cancelled.
        let stopping = name.clone();
        let engine = Arc::new(host(&containers, &me.chat, move || {
            assert!(stop(&Recorder::new(EngineState::Ready), &owner(), &stopping));
            Err(VmError::Cancelled(super::super::CancelReason::ByCaller))
        }));
        let out = run_named(Some(engine.as_ref()), &Registry::public(), &req(&me, "alpine", "sleep 3600"), name.clone()).unwrap();
        assert_eq!(out.error.as_deref(), Some(STOPPED_BY_YOU));
        let rms = engine.argvs().iter().filter(|a| a[0] == "rm").count();
        assert_eq!(rms, LATE_LOOKS.len(), "every late look ran and found nothing");
        // Then the killed client's create lands, after every rm it sent.
        containers.lock().unwrap().push(name.clone());
        let probe = PodmanProbe::new(Arc::clone(&engine) as Arc<dyn Engine>, me.clone());
        let listed: Vec<String> = probe.list("service").unwrap().into_iter().map(|r| r.name).collect();
        assert!(!listed.contains(&name), "the read leaves it out: {listed:?}");
        assert_eq!(*containers.lock().unwrap(), ["ducky-other-web"], "and the host has it no more; another container stays");
        // Still gone at the next read, and nothing more is removed.
        let again: Vec<String> = probe.list("service").unwrap().into_iter().map(|r| r.name).collect();
        assert_eq!(again, ["ducky-other-web"]);
        assert_eq!(engine.argvs().iter().filter(|a| a[0] == "rm").count(), rms + 1, "one reaping rm, under a key of its own");
        assert!(engine.keys.lock().unwrap().iter().any(|k| k.starts_with(&format!("rm-dead-{name}-"))));
        // A name no stop ended is never reaped.
        assert!(reap_stopped(engine.as_ref(), &me, ["ducky-other-web"]).is_empty());
    }

    /// The killed client answered an exit, not a cancel: the run's removal was the stop's cached
    /// `rm-<name>` answer and never reached Podman. Now it removes under its own key.
    #[test]
    fn a_stopped_run_whose_client_answers_an_exit_still_removes_its_container() {
        let me = owner();
        let containers = Arc::new(Mutex::new(Vec::new()));
        let name = next_container_name(&me);
        // The stop lands mid-run and finds nothing; the create lands while the client is
        // killed, and the client answers 143.
        let (stopping, landing) = (name.clone(), Arc::clone(&containers));
        let engine = host(&containers, &me.chat, move || {
            assert!(stop(&Recorder::new(EngineState::Ready), &owner(), &stopping));
            landing.lock().unwrap().push(stopping.clone());
            said(143, "")
        });
        let out = run_named(Some(&engine), &Registry::public(), &req(&me, "alpine", "sleep 3600"), name.clone()).unwrap();
        assert_eq!((out.exit_code, out.error.as_deref()), (Some(143), Some(STOPPED_BY_YOU)));
        assert!(containers.lock().unwrap().is_empty(), "removed: {:?}", engine.keys.lock().unwrap());
        assert!(engine.keys.lock().unwrap().contains(&format!("rm-stopped-{name}")));
    }

    #[test]
    fn a_stop_of_a_running_container_removes_it_and_cancels_nothing() {
        let me = owner();
        let name = next_container_name(&me);
        let said_name = name.clone();
        let engine = Recorder::with(EngineState::Ready, move |_| said(0, &format!("{said_name}\n")));
        assert!(stop(&engine, &me, &name));
        assert!(engine.cancels.lock().unwrap().is_empty(), "its run answers itself, its output kept");
        assert_eq!(engine.argvs(), [rm_args(&name)]);
        assert!(take_stopped(&name));
        // A failed rm is not gone; an old Podman's "no such container" is never made.
        let failed = Recorder::with(EngineState::Ready, |_| Ok(JobResult { exit_code: 125, stdout: Vec::new(), stderr: b"Error: lock timeout".to_vec() }));
        assert_eq!(rm(&failed, &me, &name, "k"), None);
        let old = Recorder::with(EngineState::Ready, |_| Ok(JobResult { exit_code: 1, stdout: Vec::new(), stderr: b"Error: no such container x".to_vec() }));
        assert_eq!(rm(&old, &me, &name, "k"), Some(Gone::NeverMade));
    }

    /// An engine that counts the holds alive, as the idle stop counts them.
    struct Holding {
        inner: Recorder,
        holds: Arc<AtomicUsize>,
        /// The holds alive at each wake.
        woke_held: Mutex<Vec<usize>>,
    }

    struct Guard(Arc<AtomicUsize>);

    impl Drop for Guard {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::SeqCst);
        }
    }

    impl Commands for Holding {
        fn run(&self, op: &OperationKey, owner: &OwnerKey, job: &JobSpec) -> VmResult<JobResult> {
            self.inner.run(op, owner, job)
        }
        fn wake(&self) -> VmResult<()> {
            self.woke_held.lock().unwrap().push(self.holds.load(Ordering::SeqCst));
            Ok(())
        }
        fn hold(&self) -> Option<Box<dyn std::any::Any + Send>> {
            self.holds.fetch_add(1, Ordering::SeqCst);
            Some(Box::new(Guard(Arc::clone(&self.holds))))
        }
    }
    impl Health for Holding {
        fn state(&self) -> EngineState {
            EngineState::Ready
        }
    }
    impl Storage for Holding {}
    impl Capacity for Holding {}
    impl Services for Holding {}
    impl Recovery for Holding {}
    impl Installer for Holding {}

    /// A registry whose image isn't cached; its pull (with the read-back) notes the holds alive.
    struct PullSees {
        holds: Arc<AtomicUsize>,
        seen: Mutex<Vec<usize>>,
    }

    impl Resolver for PullSees {
        fn resolve(&self, _owner: &OwnerKey, _image: &str) -> Result<Resolved, Unresolved> {
            Ok(Resolved { id: "sha256:60b3536c".into(), cached: false })
        }
        fn pull(&self, _owner: &OwnerKey, _image: &str, _resolved: &Resolved, _timeout: Duration) -> Result<(), Unresolved> {
            self.seen.lock().unwrap().push(self.holds.load(Ordering::SeqCst));
            Ok(())
        }
    }

    #[test]
    fn a_run_holds_the_vm_from_its_wake_through_the_pull_and_read_back() {
        // vm-x64-guests (macOS): wake, then a five-minute busybox pull that nothing held, the
        // idle stop in between, and "was pulled but can't be read back".
        let holds = Arc::new(AtomicUsize::new(0));
        let engine = Holding { inner: Recorder::new(EngineState::Ready), holds: Arc::clone(&holds), woke_held: Mutex::default() };
        let registry = PullSees { holds: Arc::clone(&holds), seen: Mutex::default() };
        let out = run(Some(&engine), &registry, &req(&owner(), "busybox", "true")).unwrap();
        assert_eq!(out.error, None, "{out:?}");
        assert_eq!(*engine.woke_held.lock().unwrap(), [1], "held before the wake");
        assert_eq!(*registry.seen.lock().unwrap(), [1], "held while it pulls and reads back");
        assert_eq!(holds.load(Ordering::SeqCst), 0, "given back once the run is answered");
        assert_eq!(engine.inner.argvs()[0][0], "run", "then the run's own job");
    }

    #[test]
    fn a_private_image_without_a_grant_asks_to_reconnect_and_pulls_nothing() {
        let engine = Recorder::new(EngineState::Ready);
        let registry = Registry::public();
        let err = run(Some(&engine), &registry, &req(&owner(), "private/api:1", "ls")).unwrap_err();
        assert!(err.contains("Reconnect registry.example"), "{err}");
        assert_eq!(*registry.pulls.lock().unwrap(), 0);
        assert!(engine.jobs().is_empty());
        let granted = Registry { granted: true, ..Registry::public() };
        assert!(run(Some(&engine), &granted, &req(&owner(), "private/api:1", "ls")).is_ok());
    }

    #[test]
    fn offline_runs_from_the_cache_only() {
        let engine = Recorder::new(EngineState::Ready);
        let registry = Registry { offline: true, cached: vec!["alpine"], ..Registry::public() };
        assert!(run(Some(&engine), &registry, &req(&owner(), "alpine", "ls")).is_ok());
        assert_eq!(*registry.pulls.lock().unwrap(), 0, "a cache hit pulls nothing");
        assert!(run(Some(&engine), &registry, &req(&owner(), "busybox", "ls")).unwrap_err().contains("offline"));
        let online = Registry::public();
        assert!(run(Some(&engine), &online, &req(&owner(), "busybox", "ls")).is_ok());
        assert_eq!(*online.pulls.lock().unwrap(), 1, "an uncached image is pulled first");
    }

    /// As `registry::PodmanClient`: the VM's image store is only read while the engine is up,
    /// and nothing can be pulled (the PC is offline).
    pub struct StoreInTheVm<'a>(pub &'a super::super::FakeEngine);

    impl Resolver for StoreInTheVm<'_> {
        fn resolve(&self, _owner: &OwnerKey, _image: &str) -> Result<Resolved, Unresolved> {
            if self.0.state() != EngineState::Ready {
                return Err(Unresolved::NotCached);
            }
            Ok(Resolved { id: "sha256:7".into(), cached: true })
        }
        fn pull(&self, _owner: &OwnerKey, _image: &str, _resolved: &Resolved, _timeout: Duration) -> Result<(), Unresolved> {
            Err(Unresolved::NotCached)
        }
    }

    #[test]
    fn a_run_that_meets_a_stopped_vm_wakes_it_before_the_image_check() {
        let engine = super::super::FakeEngine::sleeping();
        let out = run(Some(&engine), &StoreInTheVm(&engine), &req(&owner(), "busybox", "echo hi")).unwrap();
        assert_eq!((out.exit_code, out.image_id.as_str()), (Some(0), "sha256:7"), "the pulled image is found, never 'offline'");
        assert_eq!((engine.starts(), engine.executions()), (1, 2), "one wake, one run and its removal");
        // A machine that can't wake answers its own reason, and nothing is asked or run.
        let refused = super::super::FakeEngine::stale();
        let err = run(Some(&refused), &StoreInTheVm(&refused), &req(&owner(), "busybox", "echo hi")).unwrap_err();
        assert!(err.contains("out of date") && !err.contains("offline"), "{err}");
    }

    #[test]
    fn exit_137_says_memory_cap_only_when_the_engine_says_oom_and_a_stop_says_so() {
        let me = owner();
        let killed = |oom: &'static str| {
            Recorder::with(EngineState::Ready, move |job| match job.args[0].as_str() {
                "run" => said(137, ""),
                "container" => said(0, oom),
                _ => said(0, ""),
            })
        };
        let engine = killed("true 137\n");
        let out = run(Some(&engine), &Registry::public(), &req(&me, "alpine", "hog")).unwrap();
        assert_eq!(out.error.as_deref(), Some(MEMORY_CAP));
        assert_eq!(engine.argvs()[1], super::super::exit::inspect_args(&out.container));

        let engine = killed("false 137\n");
        let out = run(Some(&engine), &Registry::public(), &req(&me, "alpine", "sleep 99")).unwrap();
        assert_eq!((out.exit_code, out.error), (Some(137), None), "a plain kill is no memory cap");

        // `sandbox_stop` ended it: no inspect, the answer names the stop.
        let engine = killed("true 137\n");
        let name = next_container_name(&me);
        stop(&engine, &me, &name);
        let out = run_named(Some(&engine), &Registry::public(), &req(&me, "alpine", "sleep 99"), name.clone()).unwrap();
        assert_eq!(out.error.as_deref(), Some(STOPPED_BY_YOU));
        assert!(!engine.argvs().iter().any(|a| a[0] == "container"), "{:?}", engine.argvs());
        assert!(!STOPPED.lock().unwrap().contains(&name), "read once");
    }

    #[test]
    fn a_one_off_run_has_no_cap_flags_on_a_watched_machine() {
        let engine = Recorder::new(EngineState::Ready);
        let me = owner();
        let mut r = req(&me, "alpine", "ls");
        r.caps.level = CapsLevel::Watched;
        run(Some(&engine), &Registry::public(), &r).unwrap();
        let argvs = engine.argvs();
        let args = &argvs[0];
        assert!(!args.iter().any(|a| a.starts_with("--memory") || a.starts_with("--cpus") || a.starts_with("--pids-limit")), "{args:?}");
        assert!(args.contains(&"no-new-privileges".to_string()));
    }

    #[test]
    fn availability_names_why_and_never_wakes() {
        assert!(!availability(None).0);
        let sleeping = super::super::FakeEngine::sleeping();
        assert_eq!(availability(Some(&sleeping)), (true, String::new()));
        assert_eq!(sleeping.starts(), 0);
        let refused = super::super::FakeEngine::refused();
        let (ok, why) = availability(Some(&refused));
        assert!(!ok && why.contains("virtualization"), "{why}");
        let engine = Recorder::new(EngineState::Absent);
        assert!(run(Some(&engine), &Registry::public(), &req(&owner(), "alpine", "ls")).unwrap_err().contains("not installed"));
        assert!(engine.jobs().is_empty());
    }
}
