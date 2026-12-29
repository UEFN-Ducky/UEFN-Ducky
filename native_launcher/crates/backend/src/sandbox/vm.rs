//! Ducky's Linux VM engine: the interface (in `contracts`), the real engine behind it
//! ([`Vm`] over `engine::VmEngine`) and an in-memory fake for consumers' tests.
//!
//! Reads (`production()`, [`status`]) never set up or start the machine and never make the
//! engine on a PC that never used the VM. Only [`ready`] wakes it; every time it does, the
//! Mac's own addresses are blocked again (they change with its network).

pub mod apps;
pub mod at_close; // the machines stop once Ducky has closed
pub mod at_stop; // which saved volumes a machine held when Ducky stopped it
pub mod budget;
pub mod build;
pub mod caps;
pub mod claims; // which owner pulled which image
pub mod cluster;
pub mod compose;
pub mod contracts;
pub mod control;
pub mod docker_name; // Docker Desktop's pipe name, kept from Podman's helper
pub mod engine;
pub mod exit;
pub mod guest;
pub mod idle;
pub mod image;
pub mod kind;
pub mod kube_play;
pub mod kvm;
pub mod limits;
pub mod linux_slice;
pub mod logs;
pub mod macos;
pub mod mcp_session;
pub mod memory_back; // the VM's leftover file cache goes back to Windows
pub mod mounts;
pub mod names;
pub mod networks;
pub mod paths;
pub mod pod_stats;
pub mod rootless;
pub mod run_image;
pub mod said; // a failed tool's error lines first, its Go stack trace left out
pub mod shell; // sandbox terminals in the chat's box (S6.5)
pub mod size;
pub mod snapshot; // the whole VM saved and restored
pub mod stacks;
pub mod start_menu; // Ducky's machines stay out of the Start menu and Windows Terminal
pub mod tool_door; // the checked way out for an agent's helm and kubectl on Windows
pub mod uninstall;
pub mod upgrade;
pub mod windows;
/// Files under `vm/` that stay undeclared until what they import exists.
#[cfg(test)]
const WAITING: [&str; 0] = [];

pub use contracts::*;
pub use engine::Machine;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::future::Future;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::{Map, Value};

use super::settings::Budget as BudgetRow;
use caps::{CapsCache, CapsFacts, CapsLevel, Host};
use engine::{Driver, Os, VmEngine};
use guest::{BoxReady, BoxSpec};

// ---------------------------------------------------------------- the real engine

/// The status keys each OS's machine reports about its own safety.
fn safety_keys(os: Os) -> &'static [&'static str] {
    match os {
        Os::MacOs => &["host_blocked", "host_block"],
        Os::Windows => &["drives_hidden", "host_blocked", "host_block", "bridges_ready", "bridges_why"],
        Os::Linux => &["host_blocked", "host_block"],
    }
}

// Linux runs its containers in Ducky's Lima VM (QEMU with KVM, `vm::macos` and `vm::kvm`),
// never on the PC's own Podman: rootless Podman's own network (slirp4netns, pasta) has no
// switch that closes the PC's network addresses (seen live on Ubuntu 24.04, Podman 4.9.3:
// the gateway `10.0.2.2` was closed, the PC's address answered). The VM's guest firewall
// closes them, as on the Mac. A PC without KVM or QEMU is `cannot`, with the fix.

/// Features one switch can leave out of a version. Every entry point asks [`refusal_here`]
/// (or [`not_in_this_version`]) first, before anything of Podman runs. Nothing is left out
/// since Dec 24 2026, when the box OS came in as the last one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Later {
    /// A sandbox that runs as a Linux box (`sandbox_os`, the tab's OS choice).
    BoxOs,
    /// Compose stacks (`sandbox_stack_*`, the tab's compose preview and apply).
    Stacks,
    /// Kubernetes files (`sandbox_kube_apply` / `sandbox_kube_delete`).
    KubeFiles,
    /// The real cluster (`sandbox_k8s*`, the tab's cluster start).
    Cluster,
}

pub const NO_BOX_OS: &str = "Choosing a Linux OS for a sandbox is not in this version of Ducky. Run a command in an image instead: sandbox_run with image.";
/// The sentences stacks and Kubernetes files answered while they were left out (Dec 14-18
/// 2026). Nothing in the app answers them now; the live harness's refusal cases still name them.
// ponytail: delete both once `tests/walls_live/services.rs` expects the real handlers.
pub const NO_STACKS: &str = "Compose stacks are not in this version of Ducky. Run a command in an image instead: sandbox_run with image.";
pub const NO_KUBE_FILES: &str = "Kubernetes files are not in this version of Ducky. Run a command in an image instead: sandbox_run with image.";
/// A sandbox an earlier build set to a Linux box: refused with the way back, never run in a
/// box and never on this PC without the person saying so.
pub const SAVED_BOX_OS: &str = "Choosing a Linux OS for a sandbox is not in this version of Ducky, and this sandbox was set to one earlier. Nothing ran. Switch it back to this PC: sandbox_os with os=\"pc\", or the Sandbox tab.";

pub const ALL_LATER: [Later; 4] = [Later::BoxOs, Later::Stacks, Later::KubeFiles, Later::Cluster];

/// The one switch: `Some(sentence)` while this version leaves `what` out (nothing today),
/// `None` for what is in.
pub fn not_in_this_version(what: Later) -> Option<&'static str> {
    match what {
        Later::BoxOs | Later::Stacks | Later::KubeFiles | Later::Cluster => None,
    }
}

/// The refusal `os` answers for `what`: the same on every OS now that Linux has its VM. A PC
/// that can't run the VM is refused by the engine's state, with its own fix, never here.
pub fn refusal_on(_os: Os, what: Later) -> Option<&'static str> {
    not_in_this_version(what)
}

/// [`refusal_on`] for this PC.
pub fn refusal_here(what: Later) -> Option<&'static str> {
    refusal_on(Os::current(), what)
}

/// Blocks the PC from one machine again and answers the safety flags.
type Reblock = Box<dyn Fn() -> Value + Send + Sync>;

/// Windows' host block of `which` again, from a plain thread ([`Vm::host_gate`]).
fn windows_reblock(which: &Machine) -> Value {
    let blocked = windows::at(engine::Paths::of(which).options(), windows::block_host_again());
    engine::block_limited(engine::START_LIMIT, blocked).unwrap_or_else(|e| windows::host_status(Err(e.to_string())))
}

/// A Lima VM's (macOS, Linux) host block, for a machine an earlier run left running: this run
/// never blocked it, so its first job applies and reads back the rules ([`Vm::host_gate`]).
fn lima_reblock(which: &Machine) -> Value {
    let machine = engine::machine_for(Os::current(), &engine::Paths::of(which));
    engine::block_limited(engine::START_LIMIT, macos::block_host(&machine)).unwrap_or_else(|e| macos::host_status(Err(e.to_string())))
}

/// `engine::VmEngine` behind the engine interface: state and inventory read without waking
/// it, `podman` and `service` jobs run through the engine's own podman client, leases are
/// the engine's idle holds, and the machine's safety flags ride along in the status. Storage
/// is the images each owner pulled (`claims`). Capacity, recovery and install keep answering
/// Unavailable here.
pub struct Vm {
    which: Machine,
    engine: Arc<VmEngine>,
    os: Os,
    /// The last lease id, and each running lease's owner and end.
    leases: Mutex<(u64, HashMap<u64, (OwnerKey, Instant)>)>,
    safety: Mutex<Map<String, Value>>,
    /// Asks a machine that has no `host_blocked` answer yet (left running by an earlier run)
    /// to block the PC again: Windows' block or a Lima VM's. None in tests.
    reblock: Option<Reblock>,
    /// What the last stop inside a check or a start took down, and what runs again
    /// (`windows::start_again`); the person's start says it once.
    told: Mutex<Option<Value>>,
    /// Machine starts this run made: the boot key while the engine reports no boot id.
    boots: AtomicU64,
    /// The caps level decided for a boot (`boot_key`).
    caps: Mutex<Option<(String, CapsLevel)>>,
    /// One caps decision per boot of this machine, for every box in it (S6.14).
    caps_cache: CapsCache,
    client: Arc<dyn Client>,
    jobs: Jobs,
    room: Room,
    /// Which owner pulled which image. In memory unless `new` names its file.
    claims: claims::Claims,
}

impl Vm {
    /// `which` machine, with the images each owner pulled kept in its own data root.
    fn new(which: Machine, engine: Arc<VmEngine>) -> Arc<Vm> {
        let (os, machine) = (engine.os(), engine.machine().to_string());
        let mut vm = Vm::with_client(engine, os, Arc::new(EngineClient { which: which.clone(), os, machine }));
        let made = Arc::get_mut(&mut vm).expect("just made");
        made.claims = claims::Claims::at(which.root(&crate::app_data_dir()).join("sandbox-vm-image-owners.json"));
        let blocked = which.clone();
        made.reblock = Some(Box::new(move || if os == Os::Windows { windows_reblock(&blocked) } else { lima_reblock(&blocked) }));
        made.which = which;
        vm
    }

    /// The folders of this machine, for a program that runs beside it (`engine::podman`).
    pub fn paths(&self) -> engine::Paths {
        engine::Paths::of(&self.which)
    }

    /// A `Vm` whose jobs go to `client` (tests pass a fake).
    pub fn with_client(engine: Arc<VmEngine>, os: Os, client: Arc<dyn Client>) -> Arc<Vm> {
        let safety = Map::new();
        Arc::new(Vm {
            which: Machine::Shared,
            engine,
            os,
            leases: Mutex::new((0, HashMap::new())),
            safety: Mutex::new(safety),
            reblock: None,
            told: Mutex::new(None),
            boots: AtomicU64::new(0),
            caps: Mutex::new(None),
            caps_cache: CapsCache::default(),
            client,
            jobs: Jobs::default(),
            room: Room::default(),
            claims: claims::Claims::in_memory(),
        })
    }

    /// This boot of the machine, for `CapsCache`: a restarted machine gets a new key.
    pub fn boot_key(&self) -> String {
        format!("start-{}", self.boots.load(Ordering::SeqCst))
    }

    /// Keep the caps level decided for `boot` (what `caps_cache` answered).
    pub fn remember_caps(&self, boot: &str, level: CapsLevel) {
        *self.caps.lock().unwrap_or_else(|p| p.into_inner()) = Some((boot.to_string(), level));
    }

    /// The caps level decided for this boot; `Watched` until one is. Reads only.
    pub fn caps_level(&self) -> CapsLevel {
        match &*self.caps.lock().unwrap_or_else(|p| p.into_inner()) {
            Some((boot, level)) if *boot == self.boot_key() => *level,
            _ => CapsLevel::Watched,
        }
    }

    /// `ensure_ready` (blocking), counting a start this run made.
    // ponytail: one extra machine probe per call to see whether it was up; drop it once the engine reports a boot id.
    /// True when this call started the machine.
    fn ensure(&self) -> VmResult<bool> {
        self.ensure_with(|engine| engine.ensure_ready())
    }

    fn ensure_with(&self, ready: impl FnOnce(&Arc<VmEngine>) -> VmResult<()>) -> VmResult<bool> {
        let was_ready = self.engine.state() == EngineState::Ready;
        ready(&self.engine)?;
        if !was_ready {
            self.boots.fetch_add(1, Ordering::SeqCst);
            // Only the real engine: a test's has nobody to ask.
            if self.reblock.is_some() {
                for why in on_own_thread(super::proxy::at_vm_start(self.which.clone())).unwrap_or_default() {
                    tracing::warn!(target: "sandbox_vm", %why, "the VM runs without one of its settings");
                }
            }
        }
        Ok(!was_ready)
    }

    /// Blocking [`Vm::ready_with`] for sync callers (a command about to run): the Mac's
    /// block runs on its own thread and runtime, so any caller thread is fine.
    pub fn ready_blocking(&self) -> VmResult<()> {
        self.ensure()?;
        self.block_lima_host();
        self.host_gate()
    }

    /// The VM set up as a sandbox needs it (the Sandbox tab's start, the set-up check): ready,
    /// and the sandbox image built. A machine that comes up but can't build the image (no DNS
    /// in the guest, no registry) is not set up: the image's own reason, never a "ready" that
    /// every first job then refuses.
    pub fn set_up_blocking(&self) -> VmResult<()> {
        self.ready_blocking()?;
        set_up_answer(image::ensure_box_image(self))
    }

    /// A machine that can dial the PC is not ready: `host_blocked` false refuses, with the
    /// machine's own reason. A machine with no answer yet is asked once (`reblock`).
    fn host_gate(&self) -> VmResult<()> {
        let said = |key: &str| self.safety.lock().unwrap_or_else(|p| p.into_inner()).get(key).cloned();
        if said("host_blocked").is_none() {
            if let Some(reblock) = &self.reblock {
                // An unanswered block counts as none: the next job asks again.
                self.record_safety(&on_plain_thread(reblock).unwrap_or_default());
                if self.os == Os::Windows && said("host_blocked") == Some(Value::Bool(false)) {
                    // A machine left running that could not be closed was stopped. A whole start
                    // sets it up from nothing and answers for the block itself.
                    self.boots.fetch_add(1, Ordering::SeqCst);
                    self.engine.ensure_ready()?;
                }
            }
        }
        if said("host_blocked") != Some(Value::Bool(false)) {
            self.start_again();
            return Ok(());
        }
        let why = said("host_block").and_then(|v| v.as_str().map(String::from)).unwrap_or_else(|| "the PC's addresses are not blocked from the VM".into());
        Err(VmError::Refused { reason: format!("The sandbox VM is not ready: {why}"), fix: "Try again; if it keeps failing, restart the PC.".into() })
    }

    /// The PC has new addresses (another network): block them as they are now, in a machine that
    /// is up. One that can't be closed is stopped (Windows) or refuses its next job.
    pub(crate) fn block_pc_again(&self) {
        if self.engine.state() != EngineState::Ready {
            return;
        }
        if let Some(said) = self.reblock.as_ref().and_then(on_plain_thread) {
            self.record_safety(&said);
        }
    }

    /// The containers a check or a start took down with the machine run again, once the machine
    /// is closed to the PC. Without a note this is one look for a file. The note goes first: the
    /// rule's own look runs a job, which comes by here again.
    fn start_again(&self) {
        if self.os != Os::Windows || self.reblock.is_none() {
            return;
        }
        let here = self.paths().options();
        let stopped = windows::at_once(here.clone(), windows::take_stopped);
        if stopped.is_empty() {
            return;
        }
        let start = |id: &str| {
            let ran = on_plain_thread(|| engine::block_limited(Duration::from_secs(120), windows::at(here.clone(), windows::podman_cmd(&["start", id]))));
            ran.ok_or("the start stopped unexpectedly")?.map_err(|e| e.to_string())?.map(drop)
        };
        let out = windows::start_again(&stopped, &super::net_rules::before_start, &start);
        tracing::warn!(target: "sandbox_vm", said = out["note"].as_str().unwrap_or_default(), "containers stopped with the VM");
        *self.told.lock().unwrap_or_else(|p| p.into_inner()) = Some(out);
    }

    /// What [`Vm::start_again`] did, for the answer of the person's start; said once.
    pub fn take_told(&self) -> Option<Value> {
        self.told.lock().unwrap_or_else(|p| p.into_inner()).take()
    }

    /// For the answer of the person's start: [`Vm::take_told`], else what ended lately and does
    /// not run (`windows::down_now`). Blocking; one `podman ps`.
    pub fn what_is_down(&self) -> Option<Value> {
        self.take_told().or_else(|| {
            if self.os != Os::Windows || self.reblock.is_none() {
                return None;
            }
            engine::block_limited(Duration::from_secs(60), windows::at(self.paths().options(), windows::down_now())).ok().flatten()
        })
    }

    /// The engine's rule for a command: set up or start it when needed (one start for every
    /// caller); a Lima VM's host block runs again only when this call started the machine.
    /// A job waits for a start, a check or a stop in flight ([`JOB_WAKE_WAIT`] at most) and
    /// is not told to try again: its own timeout starts when its command does, after this.
    /// A cancelled job stops waiting; a wake that fails answers its reason.
    fn wake_for_job(&self, cancel: &Cancel) -> VmResult<()> {
        let (wait, go_on) = (super::slow_vm::patience(JOB_WAKE_WAIT), || cancel.reason().is_none());
        let woke = self.ensure_with(|engine| match self.which {
            Machine::Shared => engine.ensure_ready_for_job(wait, &go_on),
            Machine::Own(_) => engine.ensure_made_for_job(wait, &go_on),
        });
        if let Some(reason) = cancel.reason() {
            return Err(VmError::Cancelled(reason));
        }
        if woke? {
            self.block_lima_host();
        }
        self.host_gate()
    }

    /// Wake the machine for work that does not run as a job of this engine (a compose stack):
    /// the same wait and the same host gate as a job.
    pub fn wake(&self) -> VmResult<()> {
        self.wake_for_job(&Cancel::default())
    }

    /// A Lima VM's (macOS, Linux) host block, applied and read back in the guest.
    fn block_lima_host(&self) {
        if self.os.lima() {
            // The engine's own machine: the block goes into the instance set-up made.
            let machine = self.engine.machine().to_string();
            let answer = std::thread::spawn(move || {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map(|rt| rt.block_on(macos::block_host(&machine)))
                    .unwrap_or_else(|e| macos::host_status(Err(format!("no runtime for the host block: {e}"))))
            })
            .join()
            .unwrap_or_else(|_| macos::host_status(Err("the host block stopped unexpectedly".into())));
            self.record_safety(&answer);
        }
    }

    pub fn engine(&self) -> &Arc<VmEngine> {
        &self.engine
    }

    /// Keep the safety flags from one machine answer (`windows::ensure_ready`,
    /// `macos::block_host`). Other keys are ignored.
    pub fn record_safety(&self, answer: &Value) {
        let mut kept = self.safety.lock().unwrap_or_else(|p| p.into_inner());
        for key in safety_keys(self.os) {
            if let Some(value) = answer.get(*key) {
                kept.insert((*key).to_string(), value.clone());
            }
        }
    }

    /// `snapshot` (the idle snapshot) with the last safety flags added.
    pub fn status_from(&self, mut snapshot: Value) -> Value {
        if let Some(fields) = snapshot.as_object_mut() {
            for (key, value) in self.safety.lock().unwrap_or_else(|p| p.into_inner()).iter() {
                fields.insert(key.clone(), value.clone());
            }
        }
        snapshot
    }

    /// Get the machine ready (one start for every caller), then on a Lima VM (macOS, Linux)
    /// re-apply the host block through `block_host` and keep its answer for the status.
    pub async fn ready_with<F, Fut>(self: &Arc<Self>, block_host: F) -> VmResult<()>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Value>,
    {
        let me = Arc::clone(self);
        tokio::task::spawn_blocking(move || me.ensure())
            .await
            .map_err(|e| VmError::Refused { reason: format!("the VM start was interrupted: {e}"), fix: "Try again.".into() })??;
        if self.os.lima() {
            let answer = block_host().await;
            self.record_safety(&answer);
        }
        // The gate may run Windows' block: off the async worker.
        let me = Arc::clone(self);
        tokio::task::spawn_blocking(move || me.host_gate())
            .await
            .map_err(|e| VmError::Refused { reason: format!("the VM's host check was interrupted: {e}"), fix: "Try again.".into() })?
    }
}

impl Health for Vm {
    /// A chat's own machine that isn't made yet counts as asleep: its first job makes it. Whether
    /// there is one, the engine itself says (`Vm::engine`).
    fn state(&self) -> EngineState {
        match self.engine.state() {
            EngineState::Absent if self.which != Machine::Shared => EngineState::Sleeping,
            state => state,
        }
    }
}

impl Storage for Vm {
    /// Cold read: the state and Ducky's own record of who pulled which image, never a
    /// `podman` call that could wake the machine.
    // ponytail: images only; sandbox::inventory reads container rows. Add other kinds when a caller needs them here.
    fn inventory(&self) -> VmResult<InventorySnapshot> {
        Ok(InventorySnapshot { state: self.state(), resources: self.claims.list()? })
    }

    /// Give up `owner`'s claim on an image it pulled. The image itself is removed (`podman
    /// rmi`, never forced) only when no other owner holds it; a refused delete (not found,
    /// not the owner, another generation) starts nothing.
    fn delete(&self, _op: &OperationKey, owner: &OwnerKey, name: &str, expected: Generation) -> VmResult<()> {
        self.claims.release(owner, name, expected, |image| {
            match self.engine.state() {
                EngineState::Stale => return Err(gate(&EngineState::Stale).unwrap_err()),
                refused @ EngineState::Refused { .. } => return Err(gate(&refused).unwrap_err()),
                _ => {}
            }
            self.wake_for_job(&Cancel::default())?;
            let _held = self.engine.hold();
            let removed = self.client.run(&["rmi".to_string(), image.to_string()], &[], Duration::from_secs(120), &Cancel::default())?;
            let said = String::from_utf8_lossy(&removed.stderr).trim().to_string();
            // Gone already (removed by hand, or the machine was made again): the claim can go.
            if removed.exit_code == 0 || said.contains("image not known") {
                return Ok(());
            }
            Err(VmError::Refused { reason: format!("the image was not removed: {said}"), fix: "Stop the containers that use it, then try again.".into() })
        })
    }
}

impl Services for Vm {
    /// Keep the machine up for `owner` until the lease is released or `ttl` has passed,
    /// whichever comes first: a holder that went away can't keep the machine up. The idle
    /// time counts from the lease's end. Starts nothing.
    // ponytail: no renewal; a holder that needs longer takes a new lease before this one ends.
    fn acquire_lease(&self, owner: &OwnerKey, ttl: Duration) -> VmResult<Lease> {
        let now = Instant::now();
        let mut leases = self.leases.lock().unwrap_or_else(|p| p.into_inner());
        leases.1.retain(|_, (_, until)| *until > now);
        leases.0 += 1;
        let id = leases.0;
        leases.1.insert(id, (owner.clone(), now + ttl));
        self.engine.lease(id, now + ttl);
        Ok(Lease { owner: owner.clone(), generation: Generation(id), ttl })
    }

    /// Release one lease; others stay. A released, run-out or unknown lease is refused (stale id).
    fn release_lease(&self, lease: &Lease) -> VmResult<()> {
        let now = Instant::now();
        let id = lease.generation.0;
        let mut leases = self.leases.lock().unwrap_or_else(|p| p.into_inner());
        leases.1.retain(|_, (_, until)| *until > now);
        match leases.1.get(&id) {
            None => Err(VmError::NotFound { name: format!("lease {id}") }),
            Some((owner, _)) if *owner != lease.owner => Err(VmError::NotOwner),
            Some(_) => {
                leases.1.remove(&id);
                self.engine.end_lease(id, now);
                Ok(())
            }
        }
    }
}

// ---------------------------------------------------------------- jobs

/// A cancel request for one running job; the client polls it.
#[derive(Default)]
pub struct Cancel(Mutex<Option<CancelReason>>);

impl Cancel {
    pub fn reason(&self) -> Option<CancelReason> {
        *self.0.lock().unwrap_or_else(|p| p.into_inner())
    }
    fn set(&self, reason: CancelReason) {
        *self.0.lock().unwrap_or_else(|p| p.into_inner()) = Some(reason);
    }
}

/// Runs `podman <args>` for the engine. The real one is [`EngineClient`]; tests fake it.
pub trait Client: Send + Sync {
    /// `args` after the client's own first arguments, `env` added to its environment. Ends with
    /// `TimedOut` past `timeout` and `Cancelled` once `cancel` is set, the process killed.
    fn run(&self, args: &[String], env: &[(String, String)], timeout: Duration, cancel: &Cancel) -> VmResult<JobResult>;

    /// `service cluster-start`: this owner's kind cluster. Never a podman step.
    fn start_cluster(&self, owner: &OwnerKey) -> Value {
        block_on(|| cluster::MACHINE.start_cluster(owner))
            .unwrap_or_else(|e| serde_json::json!({"ok": false, "error": format!("the cluster start did not run: {e}")}))
    }

    /// `service transfer`: an image archive in or out; stops once `cancel` is set.
    fn transfer(&self, owner: &OwnerKey, args: &[String], cancel: &AtomicBool) -> Result<Value, String> {
        super::image_archive::run_transfer(owner, args, cancel)
    }

    /// A service job's `compose …` step (`project_services::service_jobs`). By default the
    /// client's own run; the engine's client runs it where stacks run compose.
    fn compose(&self, owner: &OwnerKey, args: &[String], env: &[(String, String)], timeout: Duration, cancel: &Cancel) -> VmResult<JobResult> {
        let _ = owner;
        self.run(args, env, timeout, cancel)
    }
}

/// A `compose -p <project> [-f <file>] …` step as compose's own arguments (no `compose`) and
/// its stdin: the file goes in as `-f -`, since compose may run inside the machine, where a PC
/// path does not exist.
fn compose_on_stdin(args: &[String]) -> VmResult<(Vec<String>, Option<Vec<u8>>)> {
    let mut args = args.get(1..).unwrap_or_default().to_vec();
    let Some(at) = args.iter().position(|a| a == "-f").filter(|at| *at + 1 < args.len()) else { return Ok((args, None)) };
    #[allow(clippy::disallowed_methods)] // a small file, on the job's blocking thread
    let bytes = std::fs::read(&args[at + 1]).map_err(|e| VmError::BadRequest { reason: format!("the checked compose copy can't be read ({e}); preview again") })?;
    args[at + 1] = "-".into();
    Ok((args, Some(bytes)))
}

/// Runs one future to its end on a thread of its own (callers here are blocking).
fn block_on<F: Future>(make: impl FnOnce() -> F + Send) -> Result<F::Output, String>
where
    F::Output: Send,
{
    std::thread::scope(|s| {
        s.spawn(|| {
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(|e| e.to_string())?;
            Ok(rt.block_on(make()))
        })
        .join()
        .unwrap_or_else(|_| Err("it stopped unexpectedly".into()))
    })
}

/// A cluster or transfer answer as a job's result: its JSON out, or its own sentence as the failure.
fn answer_job(answer: Result<Value, String>) -> JobResult {
    match answer {
        Ok(value) => JobResult { exit_code: 0, stdout: value.to_string().into_bytes(), stderr: Vec::new() },
        Err(why) => JobResult { exit_code: 1, stdout: Vec::new(), stderr: why.into_bytes() },
    }
}

/// How long a build's unfinished line waits for its end before it is shown as it stands.
const LINE_WAIT: Duration = Duration::from_secs(1);

/// The running build's feed when `args` are that build. A job may run other podman calls on
/// the same thread (a probe, a check): their output is not the build's.
fn build_feed(args: &[String], feed: Option<Arc<build::Feed>>) -> Option<Arc<build::Feed>> {
    let first = |n: usize| args.get(n).map(String::as_str);
    // `build::start`: as it is, or one quoted command for the machine's shell (Windows).
    let is_build = first(0) == Some("build") || (first(0) == Some("machine") && first(1) == Some("ssh") && args.last().is_some_and(|command| command.contains("'podman' 'build' ")));
    feed.filter(|_| is_build)
}

/// A running podman's output on its way to the build's feed, in the order it is read.
struct Live(Mutex<LiveState>);

struct LiveState {
    feed: Option<Arc<build::Feed>>,
    /// When stdout's and stderr's unfinished line last grew, and its last byte.
    unfinished: [Option<(Instant, u8)>; 2],
}

impl Live {
    fn new(feed: Option<Arc<build::Feed>>) -> Self {
        Self(Mutex::new(LiveState { feed, unfinished: [None, None] }))
    }

    fn state(&self) -> std::sync::MutexGuard<'_, LiveState> {
        self.0.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// The feed joins pieces into whole lines and masks each one.
    fn piece(&self, stderr: bool, bytes: &[u8]) {
        let mut state = self.state();
        let Some(feed) = state.feed.clone() else { return };
        feed.push(stderr, bytes);
        state.unfinished[usize::from(stderr)] = bytes.last().filter(|b| !matches!(b, b'\n' | b'\r')).map(|b| (Instant::now(), *b));
    }

    /// Shows a line that has waited [`LINE_WAIT`] without its end (`Downloading... `). Only one
    /// that stops where words do: a line cut inside a word may hold half a secret, which no
    /// mask recognises, so it waits for its end.
    fn show_waiting(&self, now: Instant) {
        let mut state = self.state();
        let Some(feed) = state.feed.clone() else { return };
        for stderr in [false, true] {
            let slot = &mut state.unfinished[usize::from(stderr)];
            if slot.is_some_and(|(at, last)| now.saturating_duration_since(at) >= LINE_WAIT && b" \t.:%)]>?!".contains(&last)) {
                *slot = None;
                feed.push(stderr, b"\n");
            }
        }
    }

    /// Nothing is fed after this returns. A stopped podman's pipe can stay open (Windows' ssh),
    /// and its reader would outlive the build, whose mask is gone by then.
    fn stop(&self) {
        self.state().feed = None;
    }
}

/// Reads `pipe` to its end on a thread of its own: each piece goes to `live` at once, all of
/// it is the answer.
fn drain(pipe: Option<impl std::io::Read + Send + 'static>, live: &Arc<Live>, stderr: bool) -> std::thread::JoinHandle<Vec<u8>> {
    let live = Arc::clone(live);
    std::thread::spawn(move || {
        let mut all = Vec::new();
        let Some(mut pipe) = pipe else { return all };
        let mut piece = [0u8; 8192];
        loop {
            match pipe.read(&mut piece) {
                Ok(0) => break,
                Ok(n) => {
                    all.extend_from_slice(&piece[..n]);
                    live.piece(stderr, &piece[..n]);
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
        all
    })
}

/// The engine's own podman client (`engine::podman` for its OS and machine), built per run so
/// a client that setup or an update moved is the one used. Never a shell.
pub struct EngineClient {
    pub which: Machine,
    pub os: Os,
    pub machine: String,
}

/// The guest side of a Lima call with variables: `limactl shell` passes none of its own into
/// the VM, so they come over stdin ([`guest_vars`]), never argv or a log. Podman's path and
/// arguments are positionals before the first variable is set, so no variable changes what
/// runs. The `exec` is stdin's last line: input that was cut off ends in the error below, not
/// in a container that lacks a variable.
const GUEST_VARS_SCRIPT: &str = r#"set -- "$(command -v podman)" "$@"
eval "$(cat)"
echo "Ducky: the variables did not reach the Linux VM whole" >&2
exit 125"#;

/// Runs `work` to its end on a thread and a small runtime of its own, for callers that block
/// (and may stand inside a runtime already). None: no runtime could be made.
pub(crate) fn on_own_thread<T: Send + 'static>(work: impl Future<Output = T> + Send + 'static) -> Option<T> {
    let ran = std::thread::spawn(move || tokio::runtime::Builder::new_current_thread().enable_all().build().ok().map(|rt| rt.block_on(work)));
    ran.join().ok().flatten()
}

/// Runs blocking `work` that makes a runtime of its own ([`engine::block_limited`]) on a plain
/// thread and waits: a job may come from an async caller, where a second runtime panics. None:
/// `work` panicked.
fn on_plain_thread<T: Send>(work: impl FnOnce() -> T + Send) -> Option<T> {
    std::thread::scope(|scope| scope.spawn(work).join()).ok()
}

/// `args` of a new container with this PC's own words: the company certificates and whether the
/// proxy's variables go in. They stand first, so what the caller names wins. Every other command
/// is as it was, and a container that brings the certificates already gets them once.
fn with_house_flags(args: &[String], certs: &[String], proxy: &[String]) -> Vec<String> {
    let at = match args.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        ["run" | "create", ..] => 1,
        ["container", "run" | "create", ..] => 2,
        _ => return args.to_vec(),
    };
    let mut out = args.to_vec();
    let has_certs = certs.first().is_some_and(|volume| args.contains(volume));
    let own = proxy.iter().chain(certs.iter().filter(|_| !has_certs)).cloned();
    out.splice(at..at, own.collect::<Vec<_>>());
    out
}

/// Variables that change what Podman in the VM reads, runs or talks to. An agent names a
/// container's variables and its sandbox folder is in the VM: a `CONTAINERS_CONF` there would
/// be its own Podman settings.
fn steers_podman(name: &str) -> bool {
    const NAMES: [&str; 13] = [
        "PATH", "HOME", "TMPDIR", "BASH_ENV", "REGISTRY_AUTH_FILE", "DOCKER_CONFIG", "DOCKER_HOST", "STORAGE_DRIVER", "STORAGE_OPTS", "GCONV_PATH", "GLIBC_TUNABLES",
        "NOTIFY_SOCKET", "DBUS_SESSION_BUS_ADDRESS",
    ];
    const FAMILIES: [&str; 9] = ["XDG_", "LD_", "CONTAINER_", "CONTAINERS_", "_CONTAINERS_", "PODMAN_", "_PODMAN_", "BUILDAH_", "LISTEN_"];
    NAMES.contains(&name) || FAMILIES.iter().any(|family| name.starts_with(family))
}

/// The same for Windows' own client, which runs on the PC: it also finds its settings, its
/// connection and its own files by the person's folders. Windows reads names without case.
fn steers_windows_podman(name: &str) -> bool {
    const FOLDERS: [&str; 9] = ["USERPROFILE", "APPDATA", "LOCALAPPDATA", "PROGRAMDATA", "SYSTEMROOT", "WINDIR", "TEMP", "TMP", "PATHEXT"];
    let name = name.to_ascii_uppercase();
    steers_podman(&name) || FOLDERS.contains(&name.as_str())
}

/// A variable name no shell can export but a container can have: `discovery.type`.
fn dotted(name: &str) -> bool {
    name.contains(['.', '-']) && name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
}

/// Where the guest's podman reads the [`dotted`] variables from: an open file of its own, never
/// an argument.
const DOTTED_FILE: &str = "/dev/fd/9";

/// `args` and the stdin text that hand Podman the variables `vars` ([`dotted`]) as an env file.
fn dotted_vars(args: &[String], vars: &[(String, String)]) -> VmResult<(Vec<String>, String)> {
    let mut text = String::from("exec 9<<'DUCKY_VARS'\n");
    for (name, value) in vars {
        if value.contains(['\n', '\r', '\0']) {
            return Err(VmError::BadRequest { reason: format!("the variable {name} can't have a value of several lines: a name with a dot takes one line") });
        }
        text.push_str(&format!("{name}={value}\n"));
    }
    text.push_str("DUCKY_VARS\n");
    let (mut out, mut at, mut place) = (Vec::with_capacity(args.len()), 0, None);
    while at < args.len() {
        if args[at] == "-e" && args.get(at + 1).is_some_and(|name| vars.iter().any(|(var, _)| var == name)) {
            place.get_or_insert(out.len());
            at += 2;
            continue;
        }
        out.push(args[at].clone());
        at += 1;
    }
    if let Some(place) = place {
        out.splice(place..place, ["--env-file".to_string(), DOTTED_FILE.to_string()]);
    }
    Ok((out, text))
}

/// `env` as the stdin of [`GUEST_VARS_SCRIPT`]. A refusal names the variable, never its value.
fn guest_vars(env: &[(String, String)]) -> VmResult<Vec<u8>> {
    let mut out = String::new();
    for (name, value) in env {
        // The name is shell text: nothing but a plain name gets there.
        let plain = !name.starts_with(|c: char| c.is_ascii_digit()) && !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
        if !plain {
            return Err(VmError::BadRequest { reason: format!("{name:?} can't be the name of a variable here: use letters, digits and _, not starting with a digit") });
        }
        if steers_podman(name) {
            return Err(VmError::BadRequest { reason: format!("the variable {name} can't be set here: Podman in Ducky's Linux VM reads it itself. Set it in the image or in the start command") });
        }
        out.push_str(&format!("export {name}={}\n", names::sh_quote(value)));
    }
    out.push_str("exec \"$@\" </dev/null\n");
    Ok(out.into_bytes())
}

/// The podman client's call with `env`, and its stdin. Windows' client runs on the PC and
/// reads its own environment; Lima's is in the VM.
fn client_call(os: Os, paths: &engine::Paths, machine: &str, args: &[String], env: &[(String, String)]) -> VmResult<(std::process::Command, Option<Vec<u8>>)> {
    let mut podman = engine::podman(os, paths, machine);
    if !os.lima() || env.is_empty() {
        if let Some((name, _)) = env.iter().find(|(name, _)| steers_windows_podman(name)) {
            return Err(VmError::BadRequest { reason: format!("the variable {name} can't be set here: Ducky's Podman on this PC reads it itself. Set it in the image or in the start command") });
        }
        let mut cmd = podman.command(args);
        cmd.envs(env.iter().map(|(k, v)| (k, v)));
        return Ok((cmd, None));
    }
    let (odd, env): (Vec<_>, Vec<_>) = env.iter().cloned().partition(|(name, _)| dotted(name));
    let mut vars = guest_vars(&env)?;
    let mut args = args.to_vec();
    if !odd.is_empty() {
        let (given, text) = dotted_vars(&args, &odd)?;
        args = given;
        vars = [text.into_bytes(), vars].concat();
    }
    podman.first_args.pop(); // "podman": the script finds it
    let mut all: Vec<String> = ["sh", "-c", GUEST_VARS_SCRIPT, "ducky"].map(String::from).to_vec();
    all.extend(args.iter().cloned());
    Ok((podman.command(&all), Some(vars)))
}

/// Runs `cmd` to its end, its timeout or a cancel; `stdin` goes in whole, `feed` gets its
/// output while it runs.
#[allow(clippy::disallowed_methods)] // runs a program on a blocking caller's thread, as engine.rs
fn run_client(mut cmd: std::process::Command, stdin: Option<Vec<u8>>, timeout: Duration, cancel: &Cancel, feed: Option<Arc<build::Feed>>) -> VmResult<JobResult> {
    use std::process::Stdio;
    cmd.stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() }).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| VmError::Refused {
        reason: format!("Ducky's podman client did not start: {e}"),
        fix: "Set the Linux VM up again in the Sandbox tab.".into(),
    })?;
    if let (Some(bytes), Some(mut pipe)) = (stdin, child.stdin.take()) {
        // On its own thread: a client that is slow to read holds up no cancel or timeout. One
        // that ended without reading says why itself.
        std::thread::spawn(move || std::io::Write::write_all(&mut pipe, &bytes));
    }
    let live = Arc::new(Live::new(feed));
    let (out, err) = (drain(child.stdout.take(), &live, false), drain(child.stderr.take(), &live, true));
    let deadline = Instant::now() + timeout;
    // ponytail: kills podman itself; a child it started (Windows' ssh to the machine) ends with its pipe.
    let stopped = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) => {}
            Err(e) => break Err(VmError::Refused { reason: format!("podman: {e}"), fix: "Try again.".into() }),
        }
        if let Some(reason) = cancel.reason() {
            break Err(VmError::Cancelled(reason));
        }
        if Instant::now() >= deadline {
            break Err(VmError::TimedOut { after: timeout });
        }
        live.show_waiting(Instant::now());
        std::thread::sleep(Duration::from_millis(20));
    };
    if stopped.is_err() {
        let _ = child.kill();
        let _ = child.wait();
        live.stop();
    }
    let status = stopped?;
    Ok(JobResult { exit_code: status.code().unwrap_or(-1), stdout: out.join().unwrap_or_default(), stderr: err.join().unwrap_or_default() })
}

impl Client for EngineClient {
    fn run(&self, args: &[String], env: &[(String, String)], timeout: Duration, cancel: &Cancel) -> VmResult<JobResult> {
        let args = &with_house_flags(args, &super::certs::run_flags(), &super::proxy::podman_flags());
        let (cmd, stdin) = client_call(self.os, &engine::Paths::of(&self.which), &self.machine, args, env)?;
        // Asked here: the feed belongs to the thread the build called on.
        run_client(cmd, stdin, timeout, cancel, build_feed(args, build::feed()))
    }

    /// `podman compose` on the PC only reaches the machine's pipe, which a Windows PC may not
    /// answer; stacks' runner goes there or inside the machine (`compose::route_windows`).
    fn compose(&self, owner: &OwnerKey, args: &[String], _env: &[(String, String)], timeout: Duration, _cancel: &Cancel) -> VmResult<JobResult> {
        use stacks::Runner;
        let (args, stdin) = compose_on_stdin(args)?;
        let runner = stacks::live_runner(&owner.chat).map_err(|reason| VmError::Refused { reason, fix: "Preview the stack again, then apply.".into() })?;
        // ponytail: a cancel waits for the compose run; its timeout still ends it.
        Ok(match runner.compose(&args, stdin.as_deref(), timeout.as_secs().max(1)) {
            Ok(out) => JobResult { exit_code: 0, stdout: out.into_bytes(), stderr: Vec::new() },
            Err(why) => JobResult { exit_code: 1, stdout: Vec::new(), stderr: why.into_bytes() },
        })
    }
}

/// Windows starts a program with one command line of at most this many UTF-16 units.
const WINDOWS_COMMAND_LINE: usize = 32_767;
/// Kept free of it for the client's own path and first arguments.
const CLIENT_ROOM: usize = 1_024;

/// On Windows a job whose arguments cannot fit one command line is refused with the reason,
/// before anything starts (the OS would only answer error 206, "the filename or extension is
/// too long"). Elsewhere the limits are far higher and the OS's own answer stands.
fn fits_command_line(os: Os, args: &[String]) -> VmResult<()> {
    if os != Os::Windows {
        return Ok(());
    }
    // Quoting adds at most two quotes and a space per argument and doubles a quote or backslash.
    let units: usize = args.iter().map(|a| a.encode_utf16().count() + a.matches(['"', '\\']).count() + 3).sum();
    if units + CLIENT_ROOM <= WINDOWS_COMMAND_LINE {
        return Ok(());
    }
    Err(VmError::BadRequest {
        reason: format!(
            "the job's arguments are about {units} characters, and Windows starts a program with at most {WINDOWS_COMMAND_LINE}. Put the data in a file the job reads, not in an argument"
        ),
    })
}

/// One operation's run: its answer once done, and its cancel request.
#[derive(Default)]
struct Slot {
    answer: Mutex<Option<VmResult<JobResult>>>,
    done: std::sync::Condvar,
    cancel: Cancel,
}

/// Runs by `OperationKey`: the same key twice runs once and both callers get its answer.
#[derive(Default)]
struct Jobs {
    slots: Mutex<Slots>,
}

/// Running jobs by key, and finished answers kept, oldest first, for a repeated key.
#[derive(Default)]
struct Slots {
    by_key: HashMap<OperationKey, Arc<Slot>>,
    finished: std::collections::VecDeque<(OperationKey, usize)>,
    bytes: usize,
}

/// Finished answers kept for a repeated key: a retry comes soon after, so the newest few are
/// enough. Kept answers hold their whole output (an inventory `ps` is kilobytes): unbounded
/// in a long session they were the backend's steady growth (S9.26 soak, ~32 KiB per
/// image-run start/stop), so both the count and the bytes are capped.
// ponytail: oldest out first; a key repeated after this many others runs again.
const KEPT_ANSWERS: usize = 256;
const KEPT_BYTES: usize = 256 << 10;

impl Slots {
    /// `op` finished with `out`: keep it, and let the oldest go past the caps (the newest stays).
    fn finished(&mut self, op: &OperationKey, out: &VmResult<JobResult>) {
        let size = op.0.len() + out.as_ref().map_or(0, |r| r.stdout.len() + r.stderr.len());
        self.finished.push_back((op.clone(), size));
        self.bytes += size;
        while self.finished.len() > 1 && (self.finished.len() > KEPT_ANSWERS || self.bytes > KEPT_BYTES) {
            let Some((old, size)) = self.finished.pop_front() else { break };
            self.bytes -= size;
            self.by_key.remove(&old);
        }
    }
}

impl Jobs {
    fn once(&self, op: &OperationKey, work: impl FnOnce(&Cancel) -> VmResult<JobResult>) -> VmResult<JobResult> {
        let (slot, mine) = {
            let mut slots = self.slots.lock().unwrap_or_else(|p| p.into_inner());
            match slots.by_key.get(op) {
                Some(slot) => (Arc::clone(slot), false),
                None => {
                    let slot = Arc::new(Slot::default());
                    slots.by_key.insert(op.clone(), Arc::clone(&slot));
                    (slot, true)
                }
            }
        };
        if mine {
            let out = work(&slot.cancel);
            *slot.answer.lock().unwrap_or_else(|p| p.into_inner()) = Some(out.clone());
            slot.done.notify_all();
            self.slots.lock().unwrap_or_else(|p| p.into_inner()).finished(op, &out);
            // The job's blocking thread, no lock held: free pages go back to the OS (Linux).
            crate::cli::release_freed_memory();
            return out;
        }
        let mut answer = slot.answer.lock().unwrap_or_else(|p| p.into_inner());
        while answer.is_none() {
            answer = slot.done.wait(answer).unwrap_or_else(|p| p.into_inner());
        }
        answer.clone().unwrap_or(Err(VmError::Unavailable { op: "run" }))
    }

    fn cancel(&self, op: &OperationKey, reason: CancelReason) -> VmResult<()> {
        let slot = self.slots.lock().unwrap_or_else(|p| p.into_inner()).by_key.get(op).cloned();
        let slot = slot.ok_or_else(|| VmError::NotFound { name: format!("operation {}", op.0) })?;
        slot.cancel.set(reason);
        Ok(())
    }
}

/// Podman jobs this Ducky runs in the machine at once; the next ones wait their turn. Every
/// container start forks its helpers in the machine at the same moment (conmon, pasta, crun,
/// then the program), and with five processes' jobs landing together a start failed there
/// with "fork/exec /usr/bin/pasta: resource temporarily unavailable" (S9.3, Dec 2026). 8
/// keeps one Ducky's burst small and still lets several chats run side by side.
// ponytail: a judged number, per Ducky process: the limit the machine hit was not measured,
// and another Ducky process is not counted (its overload is answered by `no_room`). A long
// job holds its place, so the ninth waits [`JOB_WAKE_WAIT`] at most and is then told the VM
// is busy; separate short and long jobs if that shows.
pub const JOBS_AT_ONCE: usize = 8;

/// How many jobs are running in the machine, for [`JOBS_AT_ONCE`].
#[derive(Default)]
struct Room {
    running: Mutex<usize>,
    freed: std::sync::Condvar,
}

/// One job's place in the [`Room`], given back when the job ends.
struct Place<'a>(&'a Room);

impl Room {
    /// Take a place, waiting up to `wait` for one while `limit` jobs run. The job's own
    /// timeout starts after this. A cancelled job stops waiting.
    fn enter(&self, limit: usize, wait: Duration, cancel: &Cancel) -> VmResult<Place<'_>> {
        let deadline = Instant::now() + wait;
        let mut running = self.running.lock().unwrap_or_else(|p| p.into_inner());
        while *running >= limit {
            if let Some(reason) = cancel.reason() {
                return Err(VmError::Cancelled(reason));
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(VmError::Refused {
                    reason: format!("the sandbox VM is busy: {limit} jobs are already running in it"),
                    fix: "Try again when one of them has ended.".into(),
                });
            }
            // Short waits: a cancel is seen without anyone signalling.
            running = self.freed.wait_timeout(running, left.min(Duration::from_millis(100))).unwrap_or_else(|p| p.into_inner()).0;
        }
        *running += 1;
        Ok(Place(self))
    }
}

impl Drop for Place<'_> {
    fn drop(&mut self) {
        *self.0.running.lock().unwrap_or_else(|p| p.into_inner()) -= 1;
        self.0.freed.notify_one();
    }
}

/// Podman could not start one more process in the machine (its own `Error:` line, exit 125
/// or 126): the machine is out of room, which is not the job's failure. A program's own
/// output with the same words is left as it is.
fn no_room(out: &JobResult) -> Option<VmError> {
    let said = String::from_utf8_lossy(&out.stderr);
    let last = said.lines().map(str::trim).rfind(|l| !l.is_empty()).unwrap_or_default();
    ((out.exit_code == 125 || out.exit_code == 126) && last.starts_with("Error:") && last.contains("resource temporarily unavailable")).then(|| VmError::Refused {
        reason: "the sandbox VM is busy: it had no room to start another process".into(),
        fix: "Try again in a moment; stop containers you no longer need.".into(),
    })
}

impl Vm {
    fn podman_job(&self, job: &JobSpec, cancel: &Cancel) -> VmResult<JobResult> {
        job.validate()?;
        fits_command_line(self.os, &job.args)?;
        let _place = self.room.enter(JOBS_AT_ONCE, super::slow_vm::patience(JOB_WAKE_WAIT), cancel)?;
        let out = self.client.run(&job.args, &job.env, job.timeout, cancel)?;
        match no_room(&out) {
            Some(busy) => Err(busy),
            None => Ok(out),
        }
    }

    /// A service job's compose step: [`Self::podman_job`]'s checks and room, then the client's compose.
    fn compose_job(&self, owner: &OwnerKey, job: &JobSpec, cancel: &Cancel) -> VmResult<JobResult> {
        job.validate()?;
        fits_command_line(self.os, &job.args)?;
        let _place = self.room.enter(JOBS_AT_ONCE, super::slow_vm::patience(JOB_WAKE_WAIT), cancel)?;
        self.client.compose(owner, &job.args, &job.env, job.timeout, cancel)
    }

    /// `service transfer <service> …`: the archive path gets what follows the service name. A
    /// cancel or the job's timeout sets its stop flag.
    #[allow(clippy::disallowed_methods)] // sync: the sleep is on the transfer's own watcher thread
    fn transfer_job(&self, owner: &OwnerKey, job: &JobSpec, cancel: &Cancel) -> VmResult<JobResult> {
        let args = job.args.get(2..).unwrap_or_default();
        let (stop, done) = (AtomicBool::new(false), AtomicBool::new(false));
        let deadline = std::time::Instant::now() + job.timeout;
        let (answer, ended) = std::thread::scope(|s| {
            let watch = s.spawn(|| loop {
                if done.load(Ordering::SeqCst) {
                    return None;
                }
                let ended = cancel.reason().map(VmError::Cancelled).or_else(|| (std::time::Instant::now() >= deadline).then_some(VmError::TimedOut { after: job.timeout }));
                if ended.is_some() {
                    stop.store(true, Ordering::SeqCst);
                    return ended;
                }
                std::thread::sleep(Duration::from_millis(20));
            });
            let answer = self.client.transfer(owner, args, &stop);
            done.store(true, Ordering::SeqCst);
            (answer, watch.join().ok().flatten())
        });
        match ended {
            Some(ended) => Err(ended),
            None => Ok(answer_job(answer)),
        }
    }

    /// One job: `podman` runs as is; `service cluster-start` starts this owner's cluster and
    /// `service transfer` moves an image archive (neither is a podman step); any other `service`
    /// verb runs `project_services::service_jobs` in order, stopping at the first failure.
    /// Nothing else runs.
    fn job(&self, owner: &OwnerKey, job: &JobSpec, cancel: &Cancel) -> VmResult<JobResult> {
        // What a service's build steps only name (its checked file, its secrets): gone when this
        // job is, however it ends.
        // `then`: making and dropping one for the podman calls inside would take them away early.
        let _files = (job.program == "service").then(|| super::project_services::StepFiles);
        let verb = if job.program == "service" { job.args.first().map(String::as_str) } else { None };
        let jobs = match (job.program.as_str(), verb) {
            ("podman", _) => {
                // Before the wake: a bad request never starts the machine or waits for it.
                job.validate()?;
                vec![job.clone()]
            }
            ("service", Some("cluster-start" | "transfer")) => {
                job.validate()?;
                Vec::new()
            }
            ("service", _) => {
                // `create`/`rebuild` resolve their image while the steps are made, and that asks
                // the VM's Podman: a VM the idle timer stopped answered "Run it again: a run wakes
                // the VM", and nothing did. Wake first for those, as an image run does.
                if matches!(verb, Some("create" | "rebuild")) {
                    self.wake_for_job(cancel)?;
                }
                super::project_services::service_jobs(job, owner).map_err(|reason| VmError::BadRequest { reason })?
            }
            (other, _) => return Err(VmError::BadRequest { reason: format!("the VM runs podman and service jobs, not {other:?}") }),
        };
        let state = self.engine.state();
        match &state {
            EngineState::Stale => return Err(gate(&EngineState::Stale).unwrap_err()),
            refused @ EngineState::Refused { .. } => return Err(gate(refused).unwrap_err()),
            _ => {}
        }
        // The inventory's listing on a machine that is up is no use of it: no wake stamp and
        // no hold, so a tab read every minute never keeps an idle VM up (S9 idle soak, Windows).
        if state == EngineState::Ready && is_listing(job) {
            return self.podman_job(job, cancel);
        }
        self.wake_for_job(cancel)?;
        let _held = self.engine.hold();
        match verb {
            Some("cluster-start") => {
                let started = self.client.start_cluster(owner);
                let refused = || started["error"].as_str().map_or_else(|| started.to_string(), String::from);
                return Ok(answer_job(if started["ok"] == true { Ok(started.clone()) } else { Err(refused()) }));
            }
            Some("transfer") => return self.transfer_job(owner, job, cancel),
            _ => {}
        }
        self.run_steps(owner, &jobs, &super::project_services::undo_jobs(job, owner), cancel)
    }

    /// A service job's steps in order, stopping at the first failure; when the job did not end
    /// well, `undo` runs past the cancel (a fresh one), each step whatever the last one answered.
    ///
    /// A job with an undo (a rebuild) is never killed halfway through a step: its cancel lands
    /// between steps. A `podman stop` killed mid-way left the container `stopping`; the undo's
    /// `start` found it still up, and it went down after with nothing to start it again (walls
    /// vm-projects: web answered 502 for good after a cancelled rebuild of api).
    fn run_steps(&self, owner: &OwnerKey, jobs: &[JobSpec], undo: &[JobSpec], cancel: &Cancel) -> VmResult<JobResult> {
        let whole = Cancel::default();
        let step_cancel = if undo.is_empty() { cancel } else { &whole };
        let mut last = Err(VmError::BadRequest { reason: "the service job has no steps".into() });
        for step in jobs {
            if step.program != "podman" {
                return Err(VmError::BadRequest { reason: format!("a service step must be podman, not {:?}", step.program) });
            }
            if let Some(reason) = cancel.reason().filter(|_| !undo.is_empty()) {
                last = Err(VmError::Cancelled(reason));
                break;
            }
            last = if step.args.first().is_some_and(|a| a == "compose") { self.compose_job(owner, step, step_cancel) } else { self.podman_job(step, step_cancel) };
            if !matches!(&last, Ok(r) if r.exit_code == 0) {
                // Only the client on this side is gone: the build itself goes on in the VM.
                if matches!(last, Err(VmError::Cancelled(_) | VmError::TimedOut { .. })) {
                    if let Some(stop) = build::stop_job(&self.which, step) {
                        let _ = self.podman_job(&stop, &Cancel::default());
                    }
                }
                break;
            }
            // Everything an owner pulled is listed for that owner (`Storage::inventory`).
            for image in claims::pulled(&step.args) {
                self.claims.record(owner, &image)?;
            }
        }
        // A rebuild's last step done is done: a cancel that came after it changes nothing.
        if !matches!(&last, Ok(r) if r.exit_code == 0) {
            for step in undo {
                let _ = self.podman_job(step, &Cancel::default());
            }
        }
        last
    }
}

impl Commands for Vm {
    fn run(&self, op: &OperationKey, owner: &OwnerKey, job: &JobSpec) -> VmResult<JobResult> {
        self.jobs.once(op, |cancel| self.job(owner, job, cancel))
    }

    /// The state is asked once: a stop that begins after it ends the listing, and nothing starts
    /// the machine again. (An inventory read a second after the idle stop began waited it out
    /// and woke the machine: walls vm-x64-soak-idle.)
    fn run_awake(&self, op: &OperationKey, owner: &OwnerKey, job: &JobSpec) -> VmResult<JobResult> {
        match self.state() {
            EngineState::Ready => self.jobs.once(op, |cancel| self.podman_job(job, cancel)),
            EngineState::Starting => self.run(op, owner, job),
            state => {
                gate(&state)?;
                Err(VmError::Refused { reason: "the sandbox VM is asleep".into(), fix: "Start it on the Sandbox tab, or run something in it.".into() })
            }
        }
    }

    /// The same gate and wake as a job's.
    fn wake(&self) -> VmResult<()> {
        match self.engine.state() {
            EngineState::Stale => return Err(gate(&EngineState::Stale).unwrap_err()),
            refused @ EngineState::Refused { .. } => return Err(gate(&refused).unwrap_err()),
            _ => {}
        }
        self.wake_for_job(&Cancel::default())
    }

    fn which(&self) -> Machine {
        self.which.clone()
    }

    /// The idle stop's hold (`engine::VmEngine::hold`).
    fn hold(&self) -> Option<Box<dyn std::any::Any + Send>> {
        Some(Box::new(self.engine.hold()))
    }

    /// End that operation's run (its process is killed); a finished one stays as it ended.
    fn cancel(&self, op: &OperationKey, reason: CancelReason) -> VmResult<()> {
        self.jobs.cancel(op, reason)
    }
}
impl Capacity for Vm {}
impl Recovery for Vm {}
impl Installer for Vm {}

/// Every machine as one engine, for the job journal (`project_services::operations`): each job
/// runs in the machine of its owner's chat.
pub struct ByOwner;

impl ByOwner {
    fn of(owner: &OwnerKey, job: &JobSpec) -> Arc<Vm> {
        // The cluster is one for all chats, whatever machine theirs is.
        let cluster = job.program == "service" && job.args.first().is_some_and(|verb| verb == "cluster-start");
        vm_of(&if cluster { Machine::Shared } else { machine_of(&owner.chat) })
    }
}

impl Commands for ByOwner {
    fn run(&self, op: &OperationKey, owner: &OwnerKey, job: &JobSpec) -> VmResult<JobResult> {
        Self::of(owner, job).run(op, owner, job)
    }
    fn run_awake(&self, op: &OperationKey, owner: &OwnerKey, job: &JobSpec) -> VmResult<JobResult> {
        Self::of(owner, job).run_awake(op, owner, job)
    }
    /// The key names one job; the machine that has it ends it.
    fn cancel(&self, op: &OperationKey, reason: CancelReason) -> VmResult<()> {
        let mut answers = every_vm().into_iter().map(|(_, vm)| vm.cancel(op, reason));
        answers.find(|answer| !matches!(answer, Err(VmError::NotFound { .. }))).unwrap_or_else(|| Err(VmError::NotFound { name: format!("operation {}", op.0) }))
    }
}
impl Health for ByOwner {
    /// The shared machine's word: a job asks its own machine.
    fn state(&self) -> EngineState {
        vm().state()
    }
}
impl Storage for ByOwner {
    fn inventory(&self) -> VmResult<InventorySnapshot> {
        let mut all = vm().inventory()?;
        // Ducky's own records, which a machine that sleeps has too. One that can't be read fails the
        // whole look: what is missing here counts as gone.
        for (_, own) in every_vm().into_iter().filter(|(machine, _)| *machine != Machine::Shared) {
            all.resources.extend(own.inventory()?.resources);
        }
        Ok(all)
    }
    fn delete(&self, op: &OperationKey, owner: &OwnerKey, name: &str, expected: Generation) -> VmResult<()> {
        vm_of(&machine_of(&owner.chat)).delete(op, owner, name, expected)
    }
}
impl Capacity for ByOwner {}
impl Services for ByOwner {}
impl Recovery for ByOwner {}
impl Installer for ByOwner {}

/// How long a job waits for the machine to wake (a stop in flight, then the start) before it
/// is told to try again. A wake took 52 to 75 s on a Windows PC and about 170 s on an Intel Mac
/// (Dec 2026). Longer than a Lima start's own limit, so a failed start's reason is heard.
pub const JOB_WAKE_WAIT: Duration = Duration::from_secs(420);

static VM: OnceLock<Arc<Vm>> = OnceLock::new();

/// [`Vm::set_up_blocking`]'s answer for the image step: built is set up; another process still
/// building it is "try again shortly" (the tab's `setting_up`); a failed build refuses with its
/// own sentence.
fn set_up_answer(image: Result<image::BoxImage, String>) -> VmResult<()> {
    match image {
        Ok(image::BoxImage::Ready(_)) => Ok(()),
        Ok(image::BoxImage::SettingUp) => Err(VmError::Refused { reason: engine::SETTING_UP.into(), fix: engine::TRY_AGAIN.into() }),
        Err(reason) => {
            let fix = set_up_fix(&reason);
            Err(VmError::Refused { reason, fix: fix.into() })
        }
    }
}

/// The fix for a failed box image build. crun's "controller `pids` is not available" is the VM's
/// user session without its cgroup controllers (S9.23), never the internet.
fn set_up_fix(reason: &str) -> &'static str {
    if reason.contains("controller") && reason.contains("is not available") {
        "Ducky's Linux VM started its user session without the cgroup controllers containers need. Start the VM again: Ducky hands them over at start. If it keeps failing, restart WSL with wsl --shutdown, then start the VM again."
    } else if windows::session_lost(reason) {
        windows::SESSION_DOWN
    } else {
        "Check this PC's internet connection, then start the VM again."
    }
}

/// The machine all chats share; makes the engine (and its idle watch) on first use. For what a
/// chat runs ask [`machine_of`] and [`vm_of`].
pub fn vm() -> &'static Arc<Vm> {
    VM.get_or_init(|| {
        born(); // before this run can start a container: older rows are an earlier run's
        Vm::new(Machine::Shared, Arc::clone(engine::global()))
    })
}

/// The machine `chat`'s containers, stacks, volumes and builds are in: its own when the person
/// chose so (`own_machine`), else the shared one.
pub fn machine_of(chat: &str) -> Machine {
    Machine::own(chat).filter(|_| super::own_machine::chosen(chat)).unwrap_or(Machine::Shared)
}

/// The chats' own machines this run has used, by chat.
fn own_vms() -> std::sync::MutexGuard<'static, BTreeMap<String, Arc<Vm>>> {
    static OWN: Mutex<BTreeMap<String, Arc<Vm>>> = Mutex::new(BTreeMap::new());
    OWN.lock().unwrap_or_else(|p| p.into_inner())
}

/// `machine`, made ready to be asked: starts nothing.
pub fn vm_of(machine: &Machine) -> Arc<Vm> {
    let Machine::Own(chat) = machine else { return Arc::clone(vm()) };
    born();
    Arc::clone(own_vms().entry(chat.clone()).or_insert_with(|| Vm::new(machine.clone(), engine::engine_of(machine))))
}

/// `machine` is about to be removed: it is stopped and nobody gets it from here on. A stop that
/// fails leaves everything as it was.
pub(crate) fn retire(machine: &Machine) -> VmResult<()> {
    let Machine::Own(chat) = machine else { return Err(VmError::BadRequest { reason: "the shared machine is removed in Settings".into() }) };
    let engine = engine::engine_of(machine);
    if !matches!(engine.known_state(), engine::MachineState::Stopped | engine::MachineState::NotSetUp | engine::MachineState::Cannot { .. }) {
        engine.stop_for_person()?;
    }
    own_vms().remove(chat);
    engine::forget(machine);
    Ok(())
}

/// The chats whose containers are in a machine of their own now. One folder list; none on most PCs.
pub fn own_chats() -> Vec<String> {
    engine::kept_machines().iter().filter_map(Machine::chat).filter(|chat| machine_of(chat) != Machine::Shared).map(String::from).collect()
}

/// The machine that holds `name`, a container, pod, network, volume or image of Ducky's, for a call
/// that has no chat: every name says whose it is (`agent_feed::plain`), and the listing knows a
/// container that was given a name or an id of its own. Runs no program.
pub fn machine_with(name: &str) -> Machine {
    let own = own_chats();
    if own.is_empty() {
        return Machine::Shared;
    }
    let owner = own.into_iter().find(|chat| says(name, chat)).or_else(|| super::inventory::owner_of(name));
    owner.map_or(Machine::Shared, |chat| machine_of(&chat))
}

/// `name` itself says it is `chat`'s.
fn says(name: &str, chat: &str) -> bool {
    // `ducky-vol-<chat>..`: up to the first dot it is the chat's.
    let volume = super::volumes::engine_name(&super::volumes::VolumeKey { chat: chat.into(), project: String::new(), name: String::new() });
    let image = build::image_name(&OwnerKey::new(chat, ""), "");
    name == guest::box_name(chat)
        || super::tools::agent_feed::plain(chat, name) != name
        || name.starts_with(&volume[..volume.len() - 1])
        || name.strip_prefix("localhost/").unwrap_or(name).starts_with(&image)
}

/// Every machine of this Ducky that was set up or is in use, the shared one first: for lists,
/// clean-up and what stops at the close. Runs no program and wakes none.
pub fn every_vm() -> Vec<(Machine, Arc<Vm>)> {
    let used: HashSet<Machine> = engine::every_started().into_iter().map(|(machine, _)| machine).collect();
    let there = |machine: &Machine| match machine {
        Machine::Shared => connected().is_some(),
        own => used.contains(own) || engine::PodmanDriver::for_machine(own).set_up_before(),
    };
    engine::kept_machines().into_iter().filter(there).map(|machine| (machine.clone(), vm_of(&machine))).collect()
}

/// The person's stop button: the shared machine, and every own one this run has used. One that
/// can't be stopped keeps none of the others running; the first reason is answered.
pub fn stop_every_for_person() -> Result<(), String> {
    let own = engine::every_started().into_iter().filter(|(machine, _)| *machine != Machine::Shared).map(|(_, engine)| engine);
    let every: Vec<Arc<VmEngine>> = std::iter::once(Arc::clone(engine::global())).chain(own).collect();
    let mut stopped = Ok(());
    for engine in every {
        stopped = stopped.and(engine.stop_for_person().map(drop).map_err(|error| error.to_string()));
    }
    stopped
}

/// The VM when this run made its engine or an earlier run set it up; None on a PC that
/// never used the VM. On Linux the engine is the PC's own Podman, so it is there whenever
/// `podman` is on PATH (None without it). Runs no program.
fn connected() -> Option<&'static Arc<Vm>> {
    VM.get().or_else(|| (engine::started().is_some() || engine::PodmanDriver::for_this_ducky().set_up_before()).then(vm))
}

/// The shared machine's engine, for reads and leases. None until the VM is set up on this PC. For
/// what a chat runs ask [`production_for`].
pub fn production() -> Option<Box<dyn Engine>> {
    connected().map(|vm| Box::new(Arc::clone(vm)) as Box<dyn Engine>)
}

/// [`production`] for one machine. A chat's own one is there as soon as it is asked for: its
/// first job sets it up.
pub fn production_of(machine: &Machine) -> Option<Box<dyn Engine>> {
    match machine {
        Machine::Shared => production(),
        own => Some(Box::new(vm_of(own))),
    }
}

/// [`production_of`] the machine `chat`'s containers are in.
pub fn production_for(chat: &str) -> Option<Box<dyn Engine>> {
    production_of(&machine_of(chat))
}

/// Ducky's own Podman client for `machine`; None until it was set up here.
pub fn podman_of(machine: &Machine) -> Option<engine::EngineCmd> {
    match machine {
        Machine::Shared => connected().map(|vm| vm.podman()),
        own => Some(vm_of(own).podman()),
    }
}

/// Wake the machine for work. On a Lima VM (macOS, Linux) every ready re-applies the host block.
pub async fn ready() -> VmResult<()> {
    let vm = vm();
    let machine = vm.engine.machine().to_string();
    vm.ready_with(|| async move { macos::block_host(&machine).await }).await
}

/// Keep a machine's safety answer for the status (`windows::ensure_ready` passes its own).
pub fn record_safety(answer: &Value) {
    vm().record_safety(answer);
}

/// [`record_safety`] for one machine.
pub fn record_safety_of(machine: &Machine, answer: &Value) {
    vm_of(machine).record_safety(answer);
}

/// The VM status: `idle::health_snapshot()` plus the machine's safety flags. Reads only.
pub fn status() -> Value {
    let snapshot = idle::health_snapshot();
    match VM.get() {
        Some(vm) => vm.status_from(snapshot),
        None => snapshot,
    }
}

// ---------------------------------------------------------------- the walls level's VM check

/// What the walls level needs from the VM, from the engine's state alone (`None`: this PC
/// never set the VM up). Unknown virtualization is not "off": only a refusal that names it is.
/// The box image counts with the machine: `ensure_box` builds it on first use and answers
/// setting up meanwhile, and nothing records it in a way readable while the machine sleeps.
pub fn req_from(state: Option<EngineState>) -> super::walls::VmReq {
    use super::walls::VmReq;
    match state {
        None | Some(EngineState::Absent) => VmReq { virtualization: true, installed: false, image: false },
        Some(EngineState::Refused { reason, .. }) => {
            VmReq { virtualization: !reason.to_ascii_lowercase().contains("virtualiz"), installed: false, image: false }
        }
        // Out of date: not ready until updated.
        Some(EngineState::Stale) => VmReq { virtualization: true, installed: true, image: false },
        Some(EngineState::Ready | EngineState::Sleeping | EngineState::Starting | EngineState::Stopping) => {
            VmReq { virtualization: true, installed: true, image: true }
        }
    }
}

/// `walls::level::connect_vm(crate::sandbox::vm::level_check)`: can the VM stand in for
/// native walls here. Reads the engine's state only (a quick probe, never the machine
/// itself): it never sets up, starts or wakes anything.
pub fn level_check() -> super::walls::VmReq {
    req_from(connected().map(|vm| vm.state()))
}

// ---------------------------------------------------------------- a sandbox's box

/// Answered by [`start_box`] on a PC where Ducky's Linux VM was never set up.
pub const NO_ENGINE: &str =
    "Ducky's Linux VM isn't set up on this PC, so this sandbox's box can't start. Set it up in the Sandbox tab (Settings > Sandbox > Linux VM), then run this again.";

/// Settings' containers budget (0 = automatic) as last read.
static CONTAINERS_ROW: Mutex<BudgetRow> = Mutex::new(BudgetRow { memory_gb: 0.0, cores: 0 });

/// Use Settings' containers budget for boxes made from now on: at start-up and after each
/// save (`sandbox::settings::load(api).await?.containers`), as `idle::apply_setting`.
pub fn apply_containers_budget(row: BudgetRow) {
    *CONTAINERS_ROW.lock().unwrap_or_else(|p| p.into_inner()) = row;
}

fn caps_host(os: Os) -> Host {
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
fn probe_caps(engine: &dyn Commands, host: Host) -> CapsFacts {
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
fn decide_caps_with(engine: &dyn Commands, cache: &CapsCache, boot: &str, host: Host) -> CapsLevel {
    cache.get_or_decide(boot, || probe_caps(engine, host))
}

/// [`decide_caps_with`] for this Ducky's machine, kept for [`caps_level`] and handed to the
/// watchdog and the limits tools (`resource_control`), which hold what the OS does not.
fn decide_caps(vm: &Arc<Vm>) -> CapsLevel {
    let boot = vm.boot_key();
    let level = decide_caps_with(vm.as_ref(), &vm.caps_cache, &boot, caps_host(vm.os));
    vm.remember_caps(&boot, level);
    // The watchdog has one word for all: the shared machine's. An own machine is made from the same
    // image on the same PC; one that holds less asks for its own (`caps_level`).
    if vm.which == Machine::Shared && super::resource_control::caps_level() != level {
        super::resource_control::set_caps_level(level);
    }
    level
}

/// The machine `chat` runs in, for work that may start it: the shared one only once it was set up
/// on this PC, a chat's own always (its first job sets it up).
fn connected_for(chat: &str) -> Option<Arc<Vm>> {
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
    if let Some(wish) = super::kit::limits_for(conv_id) {
        let held = wish.within(super::kit::Limits { memory_mb: spec.memory_mb, cpus: spec.cpus });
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
        os: os_for(&super::walls::level::chosen_os(conv_id)),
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
fn setup_in_box_at(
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
fn quiet_podman(engine: Option<&dyn Engine>, args: &[String]) -> Result<Vec<u8>, String> {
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
fn cgroup_caps_with(engine: Option<&dyn Engine>, container: &str) -> Result<(String, String), String> {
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
const SET_CAPS: &str = "{{.HostConfig.Memory}} {{.HostConfig.NanoCpus}}";

/// [`SET_CAPS`]' answer in the words of the cgroup's own files.
fn set_caps(said: &str) -> Option<(String, String)> {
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
fn is_listing(job: &JobSpec) -> bool {
    let args: Vec<&str> = job.args.iter().map(String::as_str).collect();
    job.program == "podman" && matches!(args.as_slice(), ["ps", ..] | ["image", "ls", ..] | ["system", "df", ..])
}

/// Where the sandbox folder sits inside a box.
pub const BOX_ROOT: &str = "/sandbox";

/// What a Windows program still needs once its environment was cleared: without `SystemRoot`
/// podman.exe loads neither Winsock nor WMI ("Could not initialize Wbem components", "The
/// requested service provider could not be loaded": the compose preview on a CI runner).
/// Other systems have none of them, so nothing is added there.
const SYSTEM_BASICS: [&str; 3] = ["SystemRoot", "windir", "SystemDrive"];

fn system_basics(env: &[(String, String)], lookup: impl Fn(&str) -> Option<String>) -> Vec<(String, String)> {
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
pub fn box_from(level: &super::walls::level::Level, sandbox: &Path, started: Result<BoxReady, String>, podman: Option<engine::EngineCmd>) -> Result<Option<apps::VmBox>, String> {
    if *level != super::walls::level::Level::Vm {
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
fn lima_basics(lima_home: &Path) -> Vec<(String, String)> {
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
    let owner = super::paths::owner_of(cwd);
    if owner.is_empty() {
        return Ok(None);
    }
    let level = super::walls::level::level_for(&owner);
    if level != super::walls::level::Level::Vm {
        return Ok(None);
    }
    let sandbox = super::paths::sandbox_dir(&owner, false)?;
    let podman = podman_of(&machine_of(&owner));
    box_from(&level, &sandbox, start_box(&owner, &sandbox), podman)
}

// ---------------------------------------------------------------- rows left running after a crash

/// What the Recovery view may ask [`recover`] for.
pub const RECOVERY_ACTIONS: [&str; 3] = ["adopt", "stop_all", "forget"];

/// One container, stack or pod an earlier run of Ducky left running.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Orphan {
    /// `container`, `stack` or `pod`.
    pub kind: &'static str,
    pub name: String,
    /// The recorded owner: the row's exact `ducky.chat` label.
    pub conv_id: String,
    pub image: String,
    pub ports: Vec<u16>,
    /// Its containers' ids (what the book records) and names (what `podman stop` gets).
    pub ids: Vec<String>,
    pub containers: Vec<String>,
}

impl Orphan {
    pub fn id(&self) -> String {
        format!("{}:{}:{}", self.kind, self.conv_id, self.name)
    }

    /// The tab's `SandboxRow`. It has no pod kind: a pod shows as a group, like a stack.
    fn to_json(&self, at: u64) -> Value {
        let mut row = serde_json::json!({
            "id": self.id(), "kind": if self.kind == "container" { "container" } else { "stack" }, "name": self.name,
            "state": "running", "budget": "containers", "updated": at, "conv_id": self.conv_id, "ports": self.ports,
        });
        if self.kind == "stack" {
            row["project"] = self.name.as_str().into();
        }
        if !self.image.is_empty() {
            row["image"] = self.image.as_str().into();
        }
        row
    }
}

/// The tab's `SandboxRecoveryState`, plus the `generation` a later [`recover`] must name.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RecoveryState {
    pub orphans: Vec<Orphan>,
    pub generation: u64,
    /// Why nothing is listed (the engine is not running); empty while it is.
    pub note: String,
    /// Unix seconds of this listing.
    pub at: u64,
}

impl RecoveryState {
    pub fn to_json(&self) -> Value {
        let needed = !self.orphans.is_empty();
        let mut out = serde_json::json!({
            "needed": needed,
            "orphans": self.orphans.iter().map(|o| o.to_json(self.at)).collect::<Vec<_>>(),
            "actions": if needed { RECOVERY_ACTIONS.to_vec() } else { Vec::new() },
            "generation": self.generation,
            "engine": if self.note.is_empty() { "running" } else { "stopped" },
        });
        if !self.note.is_empty() {
            out["note"] = self.note.as_str().into();
        }
        out
    }
}

/// What one [`recover`] did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Recovered {
    pub action: String,
    /// The generation after it (the next click sends this one).
    pub generation: u64,
    /// Rows the action was done for, by name.
    pub done: Vec<String>,
    /// Rows it left as they were, each with why.
    pub left: Vec<(String, String)>,
    pub at: u64,
}

impl Recovered {
    /// The tab's `SandboxJob` (`action: "recover"`, already finished), plus what it did.
    pub fn to_json(&self) -> Value {
        let failed = self.done.is_empty() && !self.left.is_empty();
        let mut out = serde_json::json!({
            "id": format!("recover-{}-{}", self.action, self.generation), "action": "recover",
            "state": if failed { "failed" } else { "done" }, "started": self.at, "ended": self.at,
            "verb": self.action, "generation": self.generation, "rows": self.done,
            "left": self.left.iter().map(|(name, why)| serde_json::json!({"name": name, "why": why})).collect::<Vec<_>>(),
        });
        if !self.left.is_empty() {
            out["error"] = self.left.iter().map(|(name, why)| format!("{name}: {why}")).collect::<Vec<_>>().join(" ").into();
        }
        out
    }
}

/// The orphan records of this run: what the last listing found, and the container ids
/// already adopted or forgotten (never listed again).
// ponytail: in memory, so a forgotten row is listed again after Ducky restarts; save `settled` if that bothers.
#[derive(Default)]
pub struct RecoveryBook(Mutex<BookInner>);

#[derive(Default)]
struct BookInner {
    generation: u64,
    records: Vec<Orphan>,
    settled: HashSet<String>,
}

fn recovery_book() -> &'static RecoveryBook {
    static BOOK: OnceLock<RecoveryBook> = OnceLock::new();
    BOOK.get_or_init(RecoveryBook::default)
}

fn unix_now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// When this run of Ducky first reached for the VM (unix seconds). A row started before it
/// was started by an earlier run, so no live owner in this run holds it.
fn born() -> u64 {
    engine::born()
}

/// The orphans in one `podman ps --format json`: running, carrying Ducky's exact
/// `ducky.chat` label (never a name match), started before `born`, not settled. A VM box, a
/// pod's infra container and a cluster node are not rows; a row with no start time is
/// left alone (unknown is not orphaned).
fn orphan_rows(ps: &str, born: u64, settled: &HashSet<String>) -> Result<Vec<Orphan>, String> {
    let mut found: Vec<Orphan> = Vec::new();
    for row in super::rows::parse_ps(ps)? {
        let d: Value = serde_json::from_str(&row.detail).unwrap_or_default();
        let text = |key: &str| d[key].as_str().unwrap_or_default().to_string();
        let started = d["started"].as_u64().unwrap_or(0);
        if row.owner_chat.is_empty() || row.state != "running" || d["box"] == true || d["infra"] == true || !text("cluster").is_empty() {
            continue;
        }
        if started == 0 || started >= born || settled.contains(&row.id) {
            continue;
        }
        let (kind, name) = if !text("project").is_empty() {
            ("stack", text("project"))
        } else if !text("pod").is_empty() {
            ("pod", text("pod"))
        } else {
            ("container", row.name.clone())
        };
        let ports = d["ports"].as_array().into_iter().flatten().filter_map(|p| p.as_u64().map(|n| n as u16));
        match found.iter_mut().find(|o| o.kind == kind && o.name == name && o.conv_id == row.owner_chat) {
            Some(orphan) => {
                orphan.ids.push(row.id);
                orphan.containers.push(row.name);
                orphan.ports.extend(ports);
            }
            None => found.push(Orphan {
                kind,
                name,
                conv_id: row.owner_chat,
                image: if kind == "container" { text("image") } else { String::new() },
                ports: ports.collect(),
                ids: vec![row.id],
                containers: vec![row.name],
            }),
        }
    }
    Ok(found)
}

/// [`orphans_in`] one machine.
#[cfg(test)]
pub fn orphans_with(engine: Option<&dyn Engine>, book: &RecoveryBook, born: u64, now: u64) -> RecoveryState {
    orphans_in(&[engine], book, born, now)
}

/// [`orphans`] with everything passed in. Only ready engines are asked (one `podman ps` each);
/// with none, an empty listing that says why the first has nothing to say, and nothing runs.
fn orphans_in(engines: &[Option<&dyn Engine>], book: &RecoveryBook, born: u64, now: u64) -> RecoveryState {
    let mut book = book.0.lock().unwrap_or_else(|p| p.into_inner());
    // `--pod`: a pod's containers carry `PodName` only when asked (`rows::PS_ALL`).
    let ps: Vec<String> = ["ps", "--pod", "--format", "json"].map(String::from).to_vec();
    let look = |engine: &Option<&dyn Engine>| quiet_podman(*engine, &ps).and_then(|out| orphan_rows(&String::from_utf8_lossy(&out), born, &book.settled));
    let (seen, silent): (Vec<_>, Vec<_>) = engines.iter().map(look).partition(Result::is_ok);
    let found = match silent.into_iter().next() {
        Some(Err(why)) if seen.is_empty() => Err(why),
        _ => Ok(seen.into_iter().flatten().flatten().collect::<Vec<Orphan>>()),
    };
    match found {
        Err(note) => RecoveryState { orphans: Vec::new(), generation: book.generation, note, at: now },
        Ok(orphans) => {
            if orphans != book.records {
                book.generation += 1;
                book.records = orphans.clone();
            }
            RecoveryState { orphans, generation: book.generation, note: String::new(), at: now }
        }
    }
}

/// The rows an earlier run of Ducky left running with nobody owning them (it crashed, or
/// was closed over a running machine). Asks only a machine that is already up: with the
/// engine off the listing is empty and says so. It never sets up, starts or wakes the VM.
pub fn orphans() -> RecoveryState {
    let every = every_vm();
    let engines: Vec<Option<&dyn Engine>> = every.iter().map(|(_, vm)| Some(vm as &dyn Engine)).collect();
    // None was ever set up here: say that.
    let engines = if engines.is_empty() { vec![None] } else { engines };
    orphans_in(&engines, recovery_book(), born(), unix_now())
}

/// [`recover_in`] one machine.
#[cfg(test)]
pub fn recover_with(engine: Option<&dyn Engine>, book: &RecoveryBook, exists: &dyn Fn(&str) -> bool, action: &str, generation: u64, now: u64) -> Result<Recovered, String> {
    recover_in(&[engine], &|_| engine, book, exists, action, generation, now)
}

/// [`recover`] with everything passed in: `engines` are all there are, `engine_for` the one a
/// chat's containers are in; `exists` says whether a chat is still there.
/// Acts only on the rows the last listing recorded, which all carry Ducky's exact owner
/// label. The only engine calls are `podman stop` and `podman pod stop`: nothing is
/// removed, so containers, their data and every volume stay.
fn recover_in<'e>(
    engines: &[Option<&'e dyn Engine>],
    engine_for: &dyn Fn(&str) -> Option<&'e dyn Engine>,
    book: &RecoveryBook,
    exists: &dyn Fn(&str) -> bool,
    action: &str,
    generation: u64,
    now: u64,
) -> Result<Recovered, String> {
    if !RECOVERY_ACTIONS.contains(&action) {
        return Err(format!("'{action}' is not a recovery action (adopt, stop_all or forget); nothing changed."));
    }
    // ponytail: one lock over the stops, so a listing waits for them; clone and re-lock if that wait shows.
    let mut book = book.0.lock().unwrap_or_else(|p| p.into_inner());
    if generation != book.generation {
        return Err("The rows left running changed since the Recovery view loaded; nothing changed. Look again, then retry.".into());
    }
    if action == "stop_all" && !engines.iter().flatten().any(|engine| engine.state() == EngineState::Ready) {
        return Err("Ducky's Linux VM isn't running, so nothing in it is running either; nothing changed.".into());
    }
    let records = std::mem::take(&mut book.records);
    let (mut done, mut left) = (Vec::new(), Vec::new());
    for orphan in records {
        let outcome = match action {
            "adopt" if !exists(&orphan.conv_id) => Err("its chat no longer exists; stop or forget it.".to_string()),
            "stop_all" => {
                let args: Vec<String> = match orphan.kind {
                    "pod" => vec!["pod".into(), "stop".into(), orphan.name.clone()],
                    _ => std::iter::once("stop".to_string()).chain(orphan.containers.iter().cloned()).collect(),
                };
                // A name is never read as a flag.
                if args.iter().any(|a| a.is_empty() || a.starts_with('-')) {
                    Err("that is not a container name.".to_string())
                } else {
                    quiet_podman(engine_for(&orphan.conv_id), &args).map(drop)
                }
            }
            _ => Ok(()), // adopt (the chat exists) and forget: the record goes, the engine is untouched
        };
        match outcome {
            Ok(()) => {
                if action == "adopt" {
                    // A live chat's again: they keep the machine up like its own.
                    engine::adopt(&orphan.ids);
                }
                if action != "stop_all" {
                    book.settled.extend(orphan.ids.iter().cloned());
                }
                done.push(orphan.name);
            }
            Err(why) => {
                left.push((orphan.name.clone(), why));
                book.records.push(orphan);
            }
        }
    }
    if !done.is_empty() {
        book.generation += 1;
    }
    Ok(Recovered { action: action.to_string(), generation: book.generation, done, left, at: now })
}

/// The Recovery view's click, for the rows [`orphans`] last listed (`generation` is that
/// listing's): `adopt` gives each row back to its recorded chat when that chat still
/// exists (it shows under the chat again), `stop_all` stops them and keeps their data,
/// `forget` drops the records and touches nothing in the engine. A stale `generation` or
/// any other action is refused and changes nothing. Blocks while `stop_all` stops rows.
pub fn recover(action: &str, generation: u64) -> Result<Recovered, String> {
    let every = every_vm();
    let engines: Vec<Option<&dyn Engine>> = every.iter().map(|(_, vm)| Some(vm as &dyn Engine)).collect();
    let engine_for = |chat: &str| {
        let machine = machine_of(chat);
        every.iter().find(|(there, _)| *there == machine).map(|(_, vm)| vm as &dyn Engine)
    };
    let exists = |chat: &str| super::paths::sandbox_dir_in_place(chat).is_ok_and(|dir| dir.is_dir());
    recover_in(&engines, &engine_for, recovery_book(), &exists, action, generation, unix_now())
}

/// In-memory engine with fixed responses for ready, sleeping, stale and refused.
/// Implements run, delete, inventory and state; everything else keeps the
/// Unavailable defaults.
pub struct FakeEngine {
    inner: Mutex<FakeInner>,
}

struct FakeInner {
    state: EngineState,
    resources: Vec<ResourceRef>,
    /// Answers by operation key: a repeated key replays the first answer.
    done: HashMap<OperationKey, VmResult<JobResult>>,
    starts: u32,
    executions: u32,
}

impl FakeEngine {
    pub fn new(state: EngineState, resources: Vec<ResourceRef>) -> Self {
        Self {
            inner: Mutex::new(FakeInner { state, resources, done: HashMap::new(), starts: 0, executions: 0 }),
        }
    }
    pub fn ready() -> Self {
        Self::new(EngineState::Ready, Vec::new())
    }
    pub fn sleeping() -> Self {
        Self::new(EngineState::Sleeping, Vec::new())
    }
    pub fn stale() -> Self {
        Self::new(EngineState::Stale, Vec::new())
    }
    pub fn refused() -> Self {
        Self::new(
            EngineState::Refused {
                reason: "no hardware virtualization".into(),
                fix: "turn on virtualization in the PC's firmware settings".into(),
            },
            Vec::new(),
        )
    }
    /// Times the fake left Sleeping to serve a call.
    pub fn starts(&self) -> u32 {
        self.inner.lock().unwrap().starts
    }
    /// Jobs actually executed (replays don't count).
    pub fn executions(&self) -> u32 {
        self.inner.lock().unwrap().executions
    }
}

fn gate(state: &EngineState) -> VmResult<()> {
    match state {
        EngineState::Refused { reason, fix } => Err(VmError::Refused { reason: reason.clone(), fix: fix.clone() }),
        EngineState::Absent => Err(VmError::Refused {
            reason: "the Ducky VM is not installed".into(),
            fix: "install the Ducky VM from Settings".into(),
        }),
        EngineState::Stale => Err(VmError::Refused {
            reason: "the Ducky VM is out of date".into(),
            fix: "update the Ducky VM".into(),
        }),
        EngineState::Stopping => Err(VmError::Cancelled(CancelReason::EngineStopping)),
        _ => Ok(()),
    }
}

fn wake(s: &mut FakeInner) {
    if s.state == EngineState::Sleeping {
        s.state = EngineState::Ready;
        s.starts += 1;
    }
}

impl Commands for FakeEngine {
    fn run(&self, op: &OperationKey, _owner: &OwnerKey, job: &JobSpec) -> VmResult<JobResult> {
        // ponytail: one lock over the whole op makes dedupe trivial; per-key locks if real jobs overlap.
        let mut s = self.inner.lock().unwrap();
        if let Some(prev) = s.done.get(op) {
            return prev.clone();
        }
        job.validate()?;
        gate(&s.state)?;
        wake(&mut s);
        s.executions += 1;
        let out = Ok(JobResult { exit_code: 0, stdout: job.args.join(" ").into_bytes(), stderr: Vec::new() });
        s.done.insert(op.clone(), out.clone());
        out
    }
    fn wake(&self) -> VmResult<()> {
        let mut s = self.inner.lock().unwrap();
        gate(&s.state)?;
        wake(&mut s);
        Ok(())
    }
}

impl Health for FakeEngine {
    fn state(&self) -> EngineState {
        self.inner.lock().unwrap().state.clone()
    }
}

impl Storage for FakeEngine {
    fn inventory(&self) -> VmResult<InventorySnapshot> {
        let s = self.inner.lock().unwrap();
        Ok(InventorySnapshot { state: s.state.clone(), resources: s.resources.clone() })
    }

    fn delete(&self, _op: &OperationKey, owner: &OwnerKey, name: &str, expected: Generation) -> VmResult<()> {
        let mut s = self.inner.lock().unwrap();
        gate(&s.state)?;
        let i = s
            .resources
            .iter()
            .position(|r| r.name == name)
            .ok_or_else(|| VmError::NotFound { name: name.into() })?;
        let r = &s.resources[i];
        if &r.owner != owner {
            return Err(VmError::NotOwner);
        }
        if r.generation != expected {
            return Err(VmError::RevisionConflict { expected, actual: r.generation });
        }
        // Checks pass before waking: a refused write never starts the engine.
        wake(&mut s);
        s.resources.remove(i);
        Ok(())
    }
}

impl Capacity for FakeEngine {}
impl Services for FakeEngine {}
impl Recovery for FakeEngine {}
impl Installer for FakeEngine {}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::time::Duration;

    fn owner() -> OwnerKey {
        OwnerKey::new("chat-1", "box-1")
    }

    #[test]
    fn nothing_is_left_out_of_this_version_on_any_os() {
        for what in ALL_LATER {
            assert_eq!(not_in_this_version(what), None, "{what:?}");
            // Linux too: its containers run in Ducky's Lima VM, so nothing refuses up front.
            for os in [Os::Linux, Os::Windows, Os::MacOs] {
                assert_eq!(refusal_on(os, what), None, "{os:?} {what:?}");
            }
        }
    }

    #[test]
    fn set_up_is_not_done_until_the_sandbox_image_is_built() {
        assert_eq!(set_up_answer(Ok(image::BoxImage::Ready("localhost/ducky-box:abc".into()))), Ok(()));
        // Another process still builds it: the tab's "setting up", asked again shortly.
        assert!(matches!(set_up_answer(Ok(image::BoxImage::SettingUp)), Err(VmError::Refused { fix, .. }) if fix == engine::TRY_AGAIN));
        // The guest could not pull the base image (no DNS in a vz guest, Dec 15 2026): refused with the build's own sentence.
        let failed = "The sandbox image could not be built: Error: pinging container registry registry-1.docker.io: lookup registry-1.docker.io: Temporary failure in name resolution";
        match set_up_answer(Err(failed.into())) {
            Err(VmError::Refused { reason, fix }) => assert!(reason == failed && fix != engine::TRY_AGAIN, "{reason} / {fix}"),
            other => panic!("{other:?}"),
        }
        // The tab's start and the set-up check both go through it.
        let product = include_str!("mod.rs");
        assert!(product.contains("actions::vm_start(&actions::START, &click, actions::START_ANSWER, || vm::vm().set_up_blocking())"));
    }

    fn job() -> JobSpec {
        JobSpec {
            program: "echo".into(),
            args: vec!["a b".into(), "c".into()],
            cwd: None,
            env: Vec::new(),
            timeout: Duration::from_secs(5),
        }
    }

    // ---- the real engine behind the interface (engine::tests' fake driver)

    use engine::tests::FakeDriver;
    use serde_json::json;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::Instant;

    fn vm_on(os: Os, slow: Duration, patience: Duration) -> (Arc<Vm>, Arc<FakeDriver>) {
        let (engine, fake) = engine::tests::engine(slow, patience);
        let vm = Vm::with_client(engine, os, Arc::new(FakeClient::default()));
        (vm, fake)
    }

    fn running(os: Os) -> (Arc<Vm>, Arc<FakeDriver>) {
        let (vm, fake) = vm_on(os, Duration::ZERO, Duration::from_secs(10));
        *fake.state.lock().unwrap() = (true, true);
        (vm, fake)
    }

    async fn no_block() -> Value {
        json!({})
    }

    #[tokio::test]
    async fn an_interrupted_start_finishes_once_and_the_next_caller_gets_it() {
        // No patience: the first caller is told to come back while setup goes on.
        let (vm, fake) = vm_on(Os::Windows, Duration::from_millis(100), Duration::ZERO);
        match vm.ready_with(no_block).await {
            Err(VmError::Refused { fix, .. }) => assert!(fix.contains("Try again"), "{fix}"),
            other => panic!("expected the come-back answer, got {other:?}"),
        }
        let mut answer = Err(VmError::Unavailable { op: "ready" });
        for _ in 0..100 {
            answer = vm.ready_with(no_block).await;
            if answer.is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(answer, Ok(()));
        assert_eq!(fake.set_up.load(Ordering::SeqCst), 1, "one setup for every caller");
        assert_eq!(vm.state(), EngineState::Ready);
    }

    #[tokio::test]
    async fn a_failed_update_rolls_back_to_the_old_client() {
        let (vm, fake) = running(Os::Windows);
        let dir = std::env::temp_dir().join(format!("ducky-vm-rollback-{}", crate::api::uuid4()));
        let old = upgrade::Client { version: "5.4.0".into(), dir: dir.join("podman-5.4.0") };
        upgrade::write_record(&upgrade::record_path(&dir), &upgrade::Record { current: old, rollback: None }).unwrap();
        *fake.pin.lock().unwrap() = Some(("5.5.1".into(), dir.clone()));
        fake.up_bad.lock().unwrap().push("5.5.1".into());
        assert_eq!(vm.ready_with(no_block).await, Ok(()), "work goes on with the old client");
        assert_eq!(upgrade::read_record(&upgrade::record_path(&dir)).unwrap().current.version, "5.4.0");
        assert!(vm.engine().engine_update().contains("kept engine 5.4.0"), "{}", vm.engine().engine_update());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn two_leases_share_one_start_and_closing_one_keeps_the_other() {
        let (vm, fake) = running(Os::Windows);
        assert_eq!(vm.ready_with(no_block).await, Ok(()));
        let day = Duration::from_secs(24 * 3600);
        let a = vm.acquire_lease(&owner(), day).unwrap();
        let b = vm.acquire_lease(&OwnerKey::new("chat-2", "box-2"), day).unwrap();
        assert_ne!(a.generation, b.generation);
        let much_later = || Instant::now() + Duration::from_secs(7200);
        vm.release_lease(&a).unwrap();
        assert!(!vm.engine().stop_if_idle(much_later()), "the second lease keeps the machine up");
        vm.release_lease(&b).unwrap();
        assert!(vm.engine().stop_if_idle(much_later()));
        assert_eq!(fake.stops.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn an_abandoned_lease_runs_out_and_the_idle_machine_is_stopped_once() {
        let (vm, fake) = running(Os::Windows);
        assert_eq!(vm.ready_with(no_block).await, Ok(()));
        // `after` counts from now, a little after the engine's own stamps: the "not yet" checks
        // keep a wide margin so a slow test machine never crosses the line (CI WSL took > 1 s).
        let after = |secs: u64| Instant::now() + Duration::from_secs(secs);
        // No lease at all: the idle time (10 minutes) stops it, once.
        assert!(!vm.engine().stop_if_idle(after(540)));
        assert!(vm.engine().stop_if_idle(after(601)));
        assert!(!vm.engine().stop_if_idle(after(1300)), "already stopped");
        assert_eq!(fake.stops.load(Ordering::SeqCst), 1);
        // Woken again; its holder takes a 60 s lease and goes away without giving it back.
        *fake.state.lock().unwrap() = (true, true);
        assert_eq!(vm.ready_with(no_block).await, Ok(()));
        let lease = vm.acquire_lease(&owner(), Duration::from_secs(60)).unwrap();
        assert!(!vm.engine().stop_if_idle(after(30)), "an active lease keeps the machine");
        assert!(!vm.engine().stop_if_idle(after(60 + 540)), "idle counts from the lease's end");
        assert!(vm.engine().stop_if_idle(after(60 + 602)), "the lease ran out by itself");
        assert_eq!(fake.stops.load(Ordering::SeqCst), 2);
        assert_eq!(vm.release_lease(&lease), Ok(()), "still inside its 60 s on the real clock");
        // A lease that ran out is a stale id for its late holder.
        let gone = vm.acquire_lease(&owner(), Duration::ZERO).unwrap();
        assert_eq!(vm.release_lease(&gone), Err(VmError::NotFound { name: format!("lease {}", gone.generation.0) }));
    }

    #[test]
    fn a_stale_lease_id_is_refused() {
        let (vm, _fake) = running(Os::Linux);
        let lease = vm.acquire_lease(&owner(), Duration::from_secs(60)).unwrap();
        let other = Lease { owner: OwnerKey::new("chat-2", "box-2"), ..lease.clone() };
        assert_eq!(vm.release_lease(&other), Err(VmError::NotOwner));
        assert_eq!(vm.release_lease(&lease), Ok(()));
        assert_eq!(vm.release_lease(&lease), Err(VmError::NotFound { name: format!("lease {}", lease.generation.0) }));
    }

    #[test]
    fn a_cold_inventory_leaves_a_stopped_machine_stopped() {
        let (vm, fake) = vm_on(Os::Windows, Duration::ZERO, Duration::from_secs(10));
        *fake.state.lock().unwrap() = (true, false);
        let shared: Box<dyn Engine> = Box::new(Arc::clone(&vm));
        assert_eq!(shared.inventory().unwrap().state, EngineState::Sleeping);
        assert_eq!(shared.state(), EngineState::Sleeping);
        assert_eq!(fake.starts.load(Ordering::SeqCst), 0);
        assert_eq!(fake.set_up.load(Ordering::SeqCst), 0);
        assert_eq!(fake.ps_asked.load(Ordering::SeqCst), 0, "no podman call");
        assert!(matches!(shared.run(&OperationKey("x".into()), &owner(), &job()), Err(VmError::BadRequest { .. })), "echo is not a VM job");
        assert_eq!(fake.starts.load(Ordering::SeqCst), 0, "a refused job starts nothing");
    }

    #[tokio::test]
    async fn a_lima_vms_host_block_runs_on_every_ready() {
        // The Mac's and Linux's Lima VM alike.
        for os in [Os::MacOs, Os::Linux] {
            let (vm, _fake) = running(os);
            let applied = Arc::new(AtomicU32::new(0));
            for _ in 0..2 {
                let applied = Arc::clone(&applied);
                let block = || async move {
                    applied.fetch_add(1, Ordering::SeqCst);
                    json!({"host_blocked": true, "host_block": "the gateway and 2 of this computer's own addresses are rejected"})
                };
                assert_eq!(vm.ready_with(block).await, Ok(()), "{os:?}");
            }
            assert_eq!(applied.load(Ordering::SeqCst), 2, "{os:?}");
            assert_eq!(vm.status_from(json!({"state": "ready"}))["host_blocked"], true, "{os:?}");
        }

        // Windows never runs the Lima block.
        let (win, _fake) = running(Os::Windows);
        let ran = Arc::new(AtomicU32::new(0));
        let counted = Arc::clone(&ran);
        assert_eq!(win.ready_with(|| async move { counted.fetch_add(1, Ordering::SeqCst); json!({}) }).await, Ok(()));
        assert_eq!(ran.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn the_status_carries_the_machines_safety_flags() {
        let (vm, _fake) = running(Os::Windows);
        vm.record_safety(&json!({
            "ok": true, "machine": "ducky-1", "drives_hidden": true, "host_blocked": false,
            "bridges_ready": true, "bridges_why": "",
        }));
        let status = vm.status_from(json!({"state": "ready", "containers": 0}));
        assert_eq!(status["state"], "ready");
        assert_eq!(status["drives_hidden"], true);
        assert_eq!(status["host_blocked"], false);
        assert_eq!(status["bridges_ready"], true);
        assert_eq!(status["bridges_why"], "");
        assert!(status.get("machine").is_none(), "only the safety flags ride along");

        let (mac, _fake) = running(Os::MacOs);
        mac.record_safety(&json!({"host_blocked": false, "host_block": "the Mac's addresses are not blocked from the VM: ifconfig failed"}));
        let status = mac.status_from(json!({"state": "ready"}));
        assert_eq!(status["host_blocked"], false);
        assert!(status["host_block"].as_str().unwrap().contains("not blocked"));
    }

    #[test]
    fn two_machines_share_no_safety_flag_no_caps_and_no_folder() {
        let own = Machine::own("chat-a").unwrap();
        let of = |which: &Machine| Vm::new(which.clone(), engine::tests::engine(Duration::ZERO, Duration::ZERO).0);
        let (shared, mine) = (of(&Machine::Shared), of(&own));
        assert_eq!((shared.paths(), mine.paths()), (engine::Paths::this_ducky(), engine::Paths::of(&own)));
        // One that can't be closed says nothing about the other.
        shared.record_safety(&json!({"host_blocked": true}));
        mine.record_safety(&json!({"host_blocked": false, "host_block": "0 of 8 rules are loaded"}));
        assert_eq!(shared.safety.lock().unwrap().get("host_blocked"), Some(&json!(true)));
        assert!(matches!(mine.host_gate(), Err(VmError::Refused { reason, .. }) if reason.contains("0 of 8 rules")));
        // Both count their starts from zero: the same boot key, another machine.
        assert_eq!(shared.boot_key(), mine.boot_key());
        let facts = |cgroupfs| CapsFacts { host: Host::Windows, cgroup_v2: true, slice_took_memory_max: false, cgroupfs: Some(cgroupfs), rootless: Some(true) };
        assert_eq!(shared.caps_cache.get_or_decide(&shared.boot_key(), || facts(false)), CapsLevel::Total);
        assert_eq!(mine.caps_cache.get_or_decide(&mine.boot_key(), || facts(true)), CapsLevel::Watched);
        // An id no folder can have is never a machine of its own, whatever is on the disk.
        assert_eq!((machine_of(""), machine_of("../x")), (Machine::Shared, Machine::Shared));
    }

    #[test]
    fn a_chats_own_machine_is_made_by_its_first_job() {
        // Set-up takes longer than a caller's patience, and the machine is not there yet.
        let with = |which: Machine| {
            let (engine, fake) = engine::tests::engine(Duration::from_millis(300), Duration::from_millis(30));
            let mut vm = Vm::with_client(engine, Os::Windows, Arc::new(FakeClient::default()));
            Arc::get_mut(&mut vm).unwrap().which = which;
            (vm, fake)
        };
        let version = |vm: &Arc<Vm>| vm.run(&OperationKey("first".into()), &owner(), &podman_job(&["version"])).map(|ran| ran.exit_code);

        // The shared one is set up by the person: images say so, and no listing sets it up.
        let (shared, fake) = with(Machine::Shared);
        assert_eq!((shared.state(), run_image::availability(Some(&shared)).0), (EngineState::Absent, false));
        assert_eq!(fake.set_up.load(Ordering::SeqCst), 0);

        // A chat's own one is ready to be asked. Looking at it makes nothing.
        let (own, fake) = with(Machine::own("chat-a").unwrap());
        assert_eq!((own.engine().state(), own.state()), (EngineState::Absent, EngineState::Sleeping));
        assert_eq!(own.inventory().unwrap().state, EngineState::Sleeping);
        assert_eq!(run_image::availability(Some(&own)), (true, String::new()));
        assert!(matches!(own.run_awake(&OperationKey("list".into()), &owner(), &podman_job(&["ps"])), Err(VmError::Refused { reason, .. }) if reason.contains("asleep")));
        assert_eq!(fake.set_up.load(Ordering::SeqCst), 0);
        // The first job makes it, waits for it and runs.
        assert_eq!(version(&own), Ok(0));
        assert_eq!((fake.set_up.load(Ordering::SeqCst), own.state()), (1, EngineState::Ready));
    }

    #[tokio::test]
    async fn a_machine_that_can_dial_the_pc_is_not_ready() {
        for os in [Os::Windows, Os::MacOs, Os::Linux] {
            let (vm, _fake) = running(os);
            assert_eq!(vm.wake_for_job(&Cancel::default()), Ok(()), "no answer yet and nobody to ask: as before");
            vm.record_safety(&json!({"host_blocked": false, "host_block": "the PC's addresses are not blocked from the VM: 0 of 8 rules are loaded"}));
            let shared: Box<dyn Engine> = Box::new(Arc::clone(&vm));
            for refused in [vm.host_gate(), vm.wake_for_job(&Cancel::default()), shared.run(&OperationKey("gate".into()), &owner(), &podman_job(&["version"])).map(|_| ())] {
                match refused {
                    Err(VmError::Refused { reason, .. }) => assert!(reason.contains("not ready") && reason.contains("0 of 8 rules"), "{reason}"),
                    other => panic!("{os:?}: a job ran in a machine that can dial the PC: {other:?}"),
                }
            }
            vm.record_safety(&json!({"host_blocked": true}));
            assert_eq!(vm.wake_for_job(&Cancel::default()), Ok(()));
        }
        // Windows, left running by an earlier run: asked once, and its answer decides.
        let (engine, fake) = engine::tests::engine(Duration::ZERO, Duration::from_secs(10));
        *fake.state.lock().unwrap() = (true, true);
        let mut vm = Vm::with_client(engine, Os::Windows, Arc::new(FakeClient::default()));
        Arc::get_mut(&mut vm).unwrap().reblock = Some(Box::new(|| json!({"host_blocked": false, "host_block": "nft said no"})));
        assert!(matches!(vm.wake_for_job(&Cancel::default()), Err(VmError::Refused { reason, .. }) if reason.contains("nft said no")));
        assert!(matches!(vm.ready_with(no_block).await, Err(VmError::Refused { .. })));
    }

    #[tokio::test]
    async fn the_first_job_after_a_start_may_come_from_inside_a_runtime() {
        // The tab's log of one container is read in an async call. As the first job of this run it
        // asks for the block, which makes a runtime of its own: here that panicked.
        let (engine, fake) = engine::tests::engine(Duration::ZERO, Duration::from_secs(10));
        *fake.state.lock().unwrap() = (true, true);
        let mut vm = Vm::with_client(engine, Os::Windows, Arc::new(FakeClient::default()));
        Arc::get_mut(&mut vm).unwrap().reblock = Some(Box::new(|| engine::block_limited(Duration::from_secs(5), async { json!({"host_blocked": true}) }).unwrap()));
        assert_eq!(vm.host_gate(), Ok(()));
        assert_eq!(vm.safety.lock().unwrap().get("host_blocked"), Some(&json!(true)));
        assert_eq!(on_plain_thread(|| panic!("the work panicked")), None::<()>);
    }

    #[test]
    fn linux_runs_its_container_jobs_in_its_vm_once_the_pc_is_blocked() {
        let (engine, fake) = engine::tests::engine(Duration::ZERO, Duration::from_secs(10));
        *fake.state.lock().unwrap() = (true, true);
        let client = Arc::new(FakeClient::default());
        let vm = Vm::with_client(engine, Os::Linux, client.clone());
        vm.record_safety(&json!({"host_blocked": true, "host_block": "the gateway 192.168.5.2 and 3 of this computer's own addresses are rejected"}));
        assert_eq!(vm.host_gate(), Ok(()));
        assert_eq!(vm.wake_for_job(&Cancel::default()), Ok(()));
        // A job goes to the VM's client (`limactl shell <machine> podman`), not refused up front.
        let shared: Box<dyn Engine> = Box::new(Arc::clone(&vm));
        let ran = shared.run(&OperationKey("linux-run".into()), &owner(), &podman_job(&["run", "--rm", "alpine", "true"])).unwrap();
        assert_eq!(ran.exit_code, 0);
        assert_eq!(*client.calls.lock().unwrap(), [["run", "--rm", "alpine", "true"]]);
        // The status is the machine's own, with its safety flags; no override.
        let status = vm.status_from(json!({"state": "ready", "containers": 0}));
        assert_eq!((status["state"].clone(), status["host_blocked"].clone()), (json!("ready"), json!(true)));
        assert!(status.get("reason").is_none() && status.get("fix").is_none());
        // A PC without KVM: the engine's own refusal, read as virtualization off by the walls level.
        let req = req_from(Some(EngineState::Refused { reason: kvm::KVM_MISSING.into(), fix: kvm::KVM_MISSING_FIX.into() }));
        assert!(!req.holds() && !req.virtualization, "{req:?}");
        let req = req_from(Some(EngineState::Refused { reason: kvm::KVM_NO_ACCESS.into(), fix: kvm::KVM_NO_ACCESS_FIX.into() }));
        assert!(!req.holds() && req.virtualization, "group access is not the firmware: {req:?}");
    }

    // ---- the box starter

    const SYSTEMD_ROOTLESS: &str = r#"{"host":{"cgroupManager":"systemd","cgroupVersion":"v2","security":{"rootless":true}}}"#;

    /// Podman that has the box image, no box yet, and answers `info` with `info`.
    struct Podman {
        info: String,
        argvs: Mutex<Vec<Vec<String>>>,
    }

    impl Podman {
        fn new(info: &str) -> Podman {
            Podman { info: info.into(), argvs: Mutex::new(Vec::new()) }
        }
        fn calls(&self, first: &str) -> Vec<Vec<String>> {
            self.argvs.lock().unwrap().iter().filter(|a| a.first().map(String::as_str) == Some(first)).cloned().collect()
        }
    }

    impl Commands for Podman {
        fn run(&self, _op: &OperationKey, _owner: &OwnerKey, job: &JobSpec) -> VmResult<JobResult> {
            assert_eq!(job.program, "podman");
            self.argvs.lock().unwrap().push(job.args.clone());
            let missing = job.args.starts_with(&["container".to_string(), "inspect".to_string()]);
            let stdout = if job.args.first().map(String::as_str) == Some("info") { self.info.clone().into_bytes() } else { Vec::new() };
            Ok(JobResult { exit_code: if missing { 1 } else { 0 }, stdout, stderr: Vec::new() })
        }
    }

    fn inputs(row: BudgetRow, boot: &str) -> BoxInputs {
        BoxInputs {
            row,
            pc_mb: 32 * 1024,
            threads: 16,
            git: vec![mounts::Mount { source: "/c/repo/.git".into(), guest: "/repo-git/0".into(), read_only: true }],
            host: Host::Windows,
            boot: boot.into(),
            os: os_for(""),
        }
    }

    // ---- runtimes installed inside a box

    fn ready_box() -> Result<BoxReady, String> {
        Ok(BoxReady::Ready("ducky-c1".into()))
    }

    /// In a sandbox whose projects ask for no version.
    fn setup_in_box_with(engine: Option<&dyn Commands>, conv_id: &str, packages_kind: &str, runtime: &str, start: impl FnOnce() -> Result<BoxReady, String>) -> Result<Value, String> {
        setup_in_box_at(engine, conv_id, Path::new("no-sandbox-here"), packages_kind, runtime, start)
    }

    #[test]
    fn a_language_without_a_build_starts_no_box_and_names_its_image() {
        let (vm, _fake, client) = with_fake_client((true, true));
        let answer = setup_in_box_with(Some(vm.as_ref()), "c1", "apt", "ruby", || panic!("no box for that")).unwrap();
        assert_eq!(answer["ok"], false, "{answer}");
        assert!(client.calls.lock().unwrap().is_empty());
        assert_eq!(answer["image"], "ruby:3");
        let go = setup_in_box_with(Some(vm.as_ref()), "c1", "apt", "go", ready_box).unwrap();
        assert_eq!((&go["ok"], go["version"].is_string()), (&serde_json::json!(true), true), "{go}");
        assert_eq!(client.calls.lock().unwrap()[0][..5], ["exec", "-u", "0", "ducky-c1", "sh"]);
    }

    #[test]
    fn setup_in_a_box_runs_the_package_install() {
        let (vm, _fake, client) = with_fake_client((true, true));
        let answer = setup_in_box_with(Some(vm.as_ref()), "c1", "dnf", "python", ready_box).unwrap();
        assert_eq!(answer["packages"], serde_json::json!(["python3", "python3-pip"]));
        assert_eq!(answer["in_box"], true);
        assert!(answer.get("note").is_none(), "Fedora runs glibc programs");
        assert_eq!(*client.calls.lock().unwrap(), [["exec", "-u", "0", "ducky-c1", "dnf", "install", "-y", "python3", "python3-pip"]]);

        // A box still setting up answers so and installs nothing.
        let starting = setup_in_box_with(Some(vm.as_ref()), "c1", "dnf", "python", || Ok(BoxReady::SettingUp));
        assert_eq!(starting, Err(shell::SETTING_UP.to_string()));
        assert_eq!(client.calls.lock().unwrap().len(), 1);
    }

    #[test]
    fn node_on_alpine_installs_with_apk_and_says_glibc_programs_wont_run() {
        let (vm, _fake, client) = with_fake_client((true, true));
        let answer = setup_in_box_with(Some(vm.as_ref()), "c1", "apk", "node", ready_box).unwrap();
        assert_eq!(*client.calls.lock().unwrap(), [["exec", "-u", "0", "ducky-c1", "apk", "add", "--no-cache", "nodejs", "npm"]]);
        assert_eq!(answer["note"], shell::ALPINE_NOTE);
    }

    #[test]
    fn setup_of_git_in_a_box_runs_nothing() {
        let (vm, _fake, client) = with_fake_client((true, true));
        let answer = setup_in_box_with(Some(vm.as_ref()), "c1", "apt", "git", ready_box).unwrap();
        assert_eq!(answer["note"], "already in the box");
        assert!(client.calls.lock().unwrap().is_empty());
    }

    #[test]
    fn setup_of_uv_in_a_box_says_use_pip() {
        let (vm, _fake, client) = with_fake_client((true, true));
        let started = std::cell::Cell::new(false);
        let answer = setup_in_box_with(Some(vm.as_ref()), "c1", "apt", "uv", || {
            started.set(true);
            ready_box()
        });
        assert_eq!(answer, Err(shell::USE_PIP.to_string()));
        assert!(!started.get(), "a refusal starts no box");
        assert!(client.calls.lock().unwrap().is_empty());
    }

    #[test]
    fn a_failed_install_names_the_last_line() {
        let (vm, _fake, client) = with_fake_client((true, true));
        *client.fail.lock().unwrap() = Some("exec".into());
        let failed = setup_in_box_with(Some(vm.as_ref()), "c1", "apk", "node", ready_box);
        // The fake prints its arguments as its one line of output.
        assert_eq!(failed, Err("exec -u 0 ducky-c1 apk add --no-cache nodejs npm".to_string()));
        // Never replayed: the same request runs again.
        let _ = setup_in_box_with(Some(vm.as_ref()), "c1", "apk", "node", ready_box);
        assert_eq!(client.calls.lock().unwrap().len(), 2);
    }

    #[test]
    fn a_sandbox_set_to_ubuntu_gets_an_ubuntu_box_spec() {
        let ubuntu = BoxInputs { os: os_for("ubuntu"), ..inputs(AUTOMATIC, "b1") };
        assert_eq!(box_spec_for("c1", Path::new("/sbx"), &ubuntu, CapsLevel::Total).os.id, "ubuntu");
        // No choice, or an id this Ducky doesn't know: debian, never an error.
        assert_eq!(box_spec_for("c1", Path::new("/sbx"), &inputs(AUTOMATIC, "b1"), CapsLevel::Total).os.id, "debian");
        assert_eq!(os_for("no-such-linux").id, "debian");
    }

    #[test]
    fn a_sandbox_set_to_linux_has_a_box_on_a_pc_with_native_walls() {
        // `level_for(chat)` answers Vm for a sandbox that chose Linux, whatever the PC's walls.
        let sandbox = Path::new("C:/ducky/sandboxes/c1");
        let found = box_from(&Level::Vm, sandbox, Ok(BoxReady::Ready("ducky-c1".into())), Some(windows_podman()));
        assert_eq!(found.unwrap().map(|b| b.container), Some("ducky-c1".to_string()));
    }

    #[test]
    fn a_sandbox_with_no_choice_has_no_box_on_a_pc_with_native_walls() {
        // No choice: `level_for(chat)` is the PC's level, here native walls.
        let found = box_from(&Level::Native("bubblewrap"), Path::new("C:/ducky/sandboxes/c1"), Ok(BoxReady::Ready("ducky-c1".into())), Some(windows_podman()));
        assert_eq!(found, Ok(None));
    }

    const SIX_GB_THREE_CORES: BudgetRow = BudgetRow { memory_gb: 6.0, cores: 3 };
    const AUTOMATIC: BudgetRow = BudgetRow { memory_gb: 0.0, cores: 0 };

    #[test]
    fn a_new_container_gets_this_pcs_own_words_first_and_once() {
        let words = |text: &str| text.split(' ').map(String::from).collect::<Vec<_>>();
        let (certs, proxy) = (words("--volume=/c:/c:ro --env=SSL_CERT_FILE=/c"), words("--http-proxy=false"));
        let with = |text: &str| with_house_flags(&words(text), &certs, &proxy).join(" ");
        assert_eq!(with("run --name a -e X img"), "run --http-proxy=false --volume=/c:/c:ro --env=SSL_CERT_FILE=/c --name a -e X img");
        assert_eq!(with("container create img"), "container create --http-proxy=false --volume=/c:/c:ro --env=SSL_CERT_FILE=/c img");
        // A box names them itself, so that a change makes it again: never the same mount twice.
        assert_eq!(with("run --volume=/c:/c:ro --env=SSL_CERT_FILE=/c img"), "run --http-proxy=false --volume=/c:/c:ro --env=SSL_CERT_FILE=/c img");
        for other in ["ps -a", "container inspect a", "rm -f a", "machine ssh m run"] {
            assert_eq!(with(other), other);
        }
        assert_eq!(with_house_flags(&words("run img"), &[], &[]), words("run img"), "nothing is on: as before");
    }

    #[test]
    fn work_of_its_own_thread_runs_inside_a_runtime_too() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        assert_eq!(rt.block_on(async { on_own_thread(async { tokio::time::sleep(Duration::from_millis(1)).await; 7 }) }), Some(7));
    }

    #[test]
    fn start_box_builds_the_spec_from_the_budget_and_git_mounts() {
        let sandbox = Path::new("/sbx");
        let auto = box_spec_for("chat-1", sandbox, &inputs(AUTOMATIC, "b1"), CapsLevel::Total);
        assert_eq!((auto.memory_mb, auto.cpus), (8192, 8.0), "a quarter of 32 GB, half of 16 threads");
        assert_eq!(auto.git, ["/c/repo/.git:/repo-git/0:ro"]);

        let podman = Podman::new(SYSTEMD_ROOTLESS);
        let started = start_box_with(Some(&podman), &CapsCache::default(), "chat-1", sandbox, &inputs(SIX_GB_THREE_CORES, "b1"));
        assert_eq!(started, Ok(BoxReady::Ready("ducky-chat-1".into())));
        let made = podman.calls("run");
        assert_eq!(made.len(), 1, "{:?}", podman.argvs.lock().unwrap());
        let run = &made[0];
        for want in ["--memory=6144m", "--cpus=3", "/c/repo/.git:/repo-git/0:ro", "ducky-chat-1"] {
            assert!(run.iter().any(|a| a == want), "{want} missing from {run:?}");
        }
    }

    #[test]
    fn an_image_run_is_capped_once_the_machine_is_up_with_no_box_started() {
        use super::run_image::{run_args, Caps};
        // No box was ever started: the level is decided from the machine itself, once per boot.
        let (podman, cache) = (Podman::new(SYSTEMD_ROOTLESS), CapsCache::default());
        let level = decide_caps_with(&podman, &cache, "b1", Host::Windows);
        assert_eq!((level, decide_caps_with(&podman, &cache, "b1", Host::Windows)), (CapsLevel::Total, CapsLevel::Total));
        assert_eq!(podman.calls("info").len(), 1);
        let args = run_args("ducky-c1-run-1", "c1", Caps { level, memory_mb: 1024, cpus: 2.0 }, Path::new("/sbx/work"), "busybox@sha256:0", "true");
        assert!(args.contains(&"--memory=1024m".to_string()), "the budget's cap is passed: {args:?}");
        // The two callers read the machine's level, never the monitor's start value.
        let source = include_str!("mod.rs");
        let run = &source[source.find("fn image_run_now(").expect("image_run_now")..];
        assert!(run[..run.find("\n}\n").unwrap()].contains("level: vm::caps_for_run(conv_id)"));
        // A machine whose Podman can't hold a cap stays watched: no flag, Ducky's watchdog holds it.
        let silent = Podman::new("");
        assert_eq!(decide_caps_with(&silent, &CapsCache::default(), "b1", Host::Windows), CapsLevel::Watched);
    }

    #[test]
    fn no_engine_names_the_fix() {
        let started = start_box_with(None, &CapsCache::default(), "chat-1", Path::new("/sbx"), &inputs(AUTOMATIC, "b1"));
        assert_eq!(started, Err(NO_ENGINE.to_string()));
        assert!(NO_ENGINE.contains("Set it up"), "the refusal names the fix");
    }

    #[test]
    fn the_caps_level_is_probed_once_per_boot() {
        let podman = Podman::new(SYSTEMD_ROOTLESS);
        let cache = CapsCache::default();
        for boot in ["b1", "b1", "b2"] {
            start_box_with(Some(&podman), &cache, "chat-1", Path::new("/sbx"), &inputs(AUTOMATIC, boot)).unwrap();
        }
        assert_eq!(podman.calls("info").len(), 2, "one probe per boot");

        // An unreadable probe is Watched: no caps flags, the watchdog holds them.
        let silent = Podman::new("");
        start_box_with(Some(&silent), &CapsCache::default(), "chat-1", Path::new("/sbx"), &inputs(AUTOMATIC, "b1")).unwrap();
        assert!(!silent.calls("run")[0].iter().any(|a| a.starts_with("--memory")));
    }

    // ---- the box lookup for apps and MCP servers

    use crate::sandbox::walls::level::Level;

    fn windows_podman() -> engine::EngineCmd {
        engine::EngineCmd {
            program: "C:/ducky/tools/podman/usr/bin/podman.exe".into(),
            first_args: Vec::new(),
            env: vec![("CONTAINER_CONNECTION".into(), "uefn-ducky-1".into()), ("XDG_CONFIG_HOME".into(), "C:/ducky/vm/podman/home".into())],
        }
    }

    #[test]
    fn a_folder_outside_any_sandbox_has_no_box() {
        assert_eq!(box_for(&std::env::temp_dir().join("ducky-not-a-sandbox")), None);
    }

    #[test]
    fn native_walls_have_no_box() {
        let ready = || Ok(BoxReady::Ready("ducky-chat-1".into()));
        for level in [Level::Native("bubblewrap"), Level::Missing("no walls".into()), Level::Off] {
            assert_eq!(box_from(&level, Path::new("/sbx/chat-1"), ready(), Some(windows_podman())), Ok(None), "{level:?}");
        }
    }

    #[test]
    fn a_ready_box_maps_the_sandbox_folder_to_slash_sandbox() {
        let sandbox = Path::new("C:/ducky/sandboxes/chat-1");
        let found = box_from(&Level::Vm, sandbox, Ok(BoxReady::Ready("ducky-chat-1".into())), Some(windows_podman()));
        assert_eq!(
            found.unwrap(),
            Some(apps::VmBox {
                podman: "C:/ducky/tools/podman/usr/bin/podman.exe".into(),
                podman_args: Vec::new(),
                podman_env: [windows_podman().env.clone(), system_basics(&windows_podman().env, |name| std::env::var(name).ok())].concat(),
                container: "ducky-chat-1".into(),
                host_root: sandbox.to_path_buf(),
                box_root: "/sandbox".into(),
            })
        );
        // Not ready, failed or no engine: no box, so the run is refused, and each says why.
        assert_eq!(box_from(&Level::Vm, sandbox, Ok(BoxReady::SettingUp), Some(windows_podman())), Err(shell::SETTING_UP.to_string()));
        assert_eq!(box_from(&Level::Vm, sandbox, Err("no space left".into()), Some(windows_podman())), Err("no space left".to_string()));
        assert_eq!(box_from(&Level::Vm, sandbox, Ok(BoxReady::Ready("ducky-chat-1".into())), None), Err(NO_ENGINE.to_string()));
        // macOS: the box's podman is `limactl shell <machine> podman`, with what limactl needs.
        let lima = engine::EngineCmd { program: "limactl".into(), first_args: vec!["shell".into(), "ducky".into(), "podman".into()], env: vec![("LIMA_HOME".into(), "/Users/r/.ducky-lima".into())] };
        let mac = box_from(&Level::Vm, sandbox, Ok(BoxReady::Ready("ducky-chat-1".into())), Some(lima)).unwrap().expect("a Mac box");
        assert_eq!(mac.podman_args, ["shell", "ducky", "podman"]);
        assert!(mac.podman_env.iter().any(|(k, v)| k == "PATH" && v.split(':').any(|d| d == "/usr/bin")), "ssh is found: {:?}", mac.podman_env);
        assert!(mac.podman_env.contains(&("LIMA_HOME".to_string(), "/Users/r/.ducky-lima".to_string())));
        let run = apps::podman(&mac, &["exec".to_string(), "ducky-chat-1".to_string(), "true".to_string()]);
        let args: Vec<String> = run.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        assert_eq!(args, ["shell", "ducky", "podman", "exec", "ducky-chat-1", "true"]);
        assert_eq!(lima_basics(Path::new("/Users/r/.ducky-lima"))[1], ("HOME".to_string(), "/Users/r".to_string()));
    }

    #[test]
    fn a_box_call_keeps_what_windows_needs_to_reach_the_machine() {
        let pc = |name: &str| match name {
            "SystemRoot" => Some(r"C:\Windows".to_string()),
            "SystemDrive" => Some("C:".to_string()),
            _ => None,
        };
        let env = windows_podman().env;
        assert_eq!(system_basics(&env, pc), [("SystemRoot".to_string(), r"C:\Windows".to_string()), ("SystemDrive".to_string(), "C:".to_string())]);
        // Already set (any case) is kept as is; a PC without them (macOS, Linux) adds nothing.
        assert_eq!(system_basics(&[("SYSTEMROOT".into(), r"D:\Win".into())], pc), [("SystemDrive".to_string(), "C:".to_string())]);
        assert!(system_basics(&env, |_| None).is_empty());
        // The cleared box command carries them: podman.exe dials its machine's socket.
        let found = box_from(&Level::Vm, Path::new("C:/ducky/sandboxes/chat-1"), Ok(BoxReady::Ready("ducky-chat-1".into())), Some(windows_podman())).unwrap().unwrap();
        let run = apps::podman(&found, &["exec".to_string()]);
        let envs: Vec<(String, Option<String>)> = run.get_envs().map(|(k, v)| (k.to_string_lossy().into_owned(), v.map(|v| v.to_string_lossy().into_owned()))).collect();
        if let Ok(root) = std::env::var("SystemRoot") {
            assert!(envs.contains(&("SystemRoot".to_string(), Some(root))), "{envs:?}");
        }
        assert!(envs.contains(&("CONTAINER_CONNECTION".to_string(), Some("uefn-ducky-1".to_string()))));
    }

    #[test]
    fn an_inventory_listing_never_restarts_the_idle_time() {
        let (vm, fake) = running(Os::Windows);
        assert_eq!(vm.ready_blocking(), Ok(()));
        let used = Instant::now();
        // A minute-by-minute tab read, after the last real use.
        std::thread::sleep(Duration::from_millis(1200));
        let listings = [&crate::sandbox::rows::PS_ALL[..], &["image", "ls", "--format", "json"][..], &crate::sandbox::storage::VOLUME_SIZES[..]];
        for (n, args) in listings.into_iter().enumerate() {
            let listed = vm.run(&OperationKey(format!("inventory-ps-{n}")), &owner(), &podman_job(args)).unwrap();
            assert_eq!(listed.exit_code, 0);
        }
        assert_eq!(fake.starts.load(Ordering::SeqCst), 0);
        assert!(vm.engine().stop_if_idle(used + Duration::from_millis(600_500)), "the idle time counts from the last use, not the listing");
        // A real job still counts.
        *fake.state.lock().unwrap() = (true, true);
        assert_eq!(vm.ready_blocking(), Ok(()));
        let used = Instant::now();
        std::thread::sleep(Duration::from_millis(1200));
        vm.run(&OperationKey("real-1".into()), &owner(), &podman_job(&["version"])).unwrap();
        assert!(!vm.engine().stop_if_idle(used + Duration::from_millis(600_500)));
        assert!(!is_listing(&podman_job(&["run", "-d", "alpine"])) && !is_listing(&JobSpec { program: "service".into(), ..podman_job(&["ps"]) }));
    }

    // ---- the walls level's VM check

    #[test]
    fn a_pc_that_never_set_up_the_vm_is_not_ready() {
        let req = req_from(None);
        assert!(!req.holds());
        assert!(req.virtualization, "unknown is not off: the fix names the install, not the firmware");
        assert!(!req_from(Some(EngineState::Absent)).holds());
        assert!(!req_from(Some(EngineState::Stale)).holds());
        let no_vt = req_from(Some(EngineState::Refused { reason: "Virtualization is off".into(), fix: "f".into() }));
        assert!(!no_vt.virtualization && !no_vt.holds());
        assert!(req_from(Some(EngineState::Refused { reason: "WSL 2 is missing".into(), fix: "f".into() })).virtualization);
    }

    #[test]
    fn the_level_check_never_wakes_a_sleeping_machine() {
        let (vm, fake) = vm_on(Os::Windows, Duration::ZERO, Duration::from_secs(10));
        *fake.state.lock().unwrap() = (true, false);
        let req = req_from(Some(vm.state()));
        assert!(req.holds(), "set up and asleep counts as ready: {req:?}");
        assert_eq!(fake.starts.load(Ordering::SeqCst), 0);
        assert_eq!(fake.set_up.load(Ordering::SeqCst), 0);
        assert_eq!(fake.ps_asked.load(Ordering::SeqCst), 0);
        assert_eq!(vm.state(), EngineState::Sleeping);
    }

    // ---- jobs through the engine's podman client

    #[derive(Default)]
    struct FakeClient {
        calls: Mutex<Vec<Vec<String>>>,
        /// A first argument that exits 1.
        fail: Mutex<Option<String>>,
        /// Run until cancelled (or the timeout).
        hang: std::sync::atomic::AtomicBool,
        /// A first argument that takes this long; a cancel ends it early (counted in `cut`).
        slow: Mutex<Option<(String, Duration)>>,
        cut: AtomicU32,
        clusters: AtomicU32,
        transfers: Mutex<Vec<Vec<String>>>,
    }

    impl Client for FakeClient {
        fn run(&self, args: &[String], _env: &[(String, String)], timeout: Duration, cancel: &Cancel) -> VmResult<JobResult> {
            self.calls.lock().unwrap().push(args.to_vec());
            if self.hang.load(Ordering::SeqCst) {
                let until = Instant::now() + timeout;
                while Instant::now() < until {
                    if let Some(reason) = cancel.reason() {
                        return Err(VmError::Cancelled(reason));
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                return Err(VmError::TimedOut { after: timeout });
            }
            let slow = self.slow.lock().unwrap().clone().filter(|(first, _)| args.first() == Some(first));
            if let Some((_, takes)) = slow {
                let until = Instant::now() + takes;
                while Instant::now() < until {
                    if let Some(reason) = cancel.reason() {
                        self.cut.fetch_add(1, Ordering::SeqCst);
                        return Err(VmError::Cancelled(reason));
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
            let failed = self.fail.lock().unwrap().as_deref() == args.first().map(String::as_str);
            // A listing of ids (`ps -q`) lists nothing here but a box image build's own builder;
            // `wait` prints the exit code; every other command echoes itself.
            let listing = args.first().map(String::as_str) == Some("ps") && args.iter().any(|a| a == "-q");
            let stdout = match args.first().map(String::as_str) {
                Some("wait") => b"0\n".to_vec(),
                _ if listing && args.iter().any(|a| a.starts_with("label=ducky.build=")) => b"c0ffee\n".to_vec(),
                _ if listing => Vec::new(),
                _ => args.join(" ").into_bytes(),
            };
            Ok(JobResult { exit_code: i32::from(failed), stdout, stderr: Vec::new() })
        }

        fn start_cluster(&self, owner: &OwnerKey) -> Value {
            self.clusters.fetch_add(1, Ordering::SeqCst);
            if self.fail.lock().unwrap().as_deref() == Some("cluster-start") {
                return json!({"ok": false, "refused": true, "error": "2 clusters are already running."});
            }
            json!({"ok": true, "cluster": format!("ducky-{}", owner.sandbox), "state": "running"})
        }

        fn transfer(&self, _owner: &OwnerKey, args: &[String], cancel: &AtomicBool) -> Result<Value, String> {
            self.transfers.lock().unwrap().push(args.to_vec());
            if self.hang.load(Ordering::SeqCst) {
                let began = Instant::now();
                while !cancel.load(Ordering::SeqCst) {
                    assert!(began.elapsed() < Duration::from_secs(30), "nobody cancelled it in 30 s");
                    std::thread::sleep(Duration::from_millis(5));
                }
                return Err("the transfer stopped".into());
            }
            if self.fail.lock().unwrap().as_deref() == Some("transfer") {
                return Err("That archive is bigger than the disk has room for.".into());
            }
            Ok(json!({"ok": true, "image": "ducky-ab12/web"}))
        }
    }

    fn with_fake_client(machine: (bool, bool)) -> (Arc<Vm>, Arc<FakeDriver>, Arc<FakeClient>) {
        let (engine, fake) = engine::tests::engine(Duration::ZERO, Duration::from_secs(10));
        *fake.state.lock().unwrap() = machine;
        let client = Arc::new(FakeClient::default());
        (Vm::with_client(engine, Os::Windows, client.clone()), fake, client)
    }

    /// A stopped machine that takes `wake` to start; the engine's own patience is 30 ms.
    fn asleep(wake: Duration) -> (Arc<Vm>, Arc<FakeDriver>, Arc<FakeClient>) {
        let (engine, fake) = engine::tests::engine(Duration::ZERO, Duration::from_millis(30));
        *fake.state.lock().unwrap() = (true, false);
        *fake.slow_power.lock().unwrap() = wake;
        let client = Arc::new(FakeClient::default());
        (Vm::with_client(engine, Os::Windows, client.clone()), fake, client)
    }

    // ---- a job's variables on their way into the Lima VM

    fn vars(list: &[(&str, &str)]) -> Vec<(String, String)> {
        list.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    const CREATE: [&str; 5] = ["container", "create", "-e", "POSTGRES_PASSWORD", "postgres:17"];

    fn call(os: Os, env: &[(String, String)]) -> (std::process::Command, Option<Vec<u8>>) {
        client_call(os, &engine::Paths::this_ducky(), "ducky-1", &CREATE.map(String::from), env).unwrap()
    }

    fn words(cmd: &std::process::Command) -> Vec<String> {
        cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect()
    }

    #[test]
    fn a_lima_run_gets_its_variables_over_stdin() {
        let env = vars(&[("POSTGRES_PASSWORD", "hunter2"), ("MODE", "test")]);
        for os in [Os::Linux, Os::MacOs] {
            let (cmd, stdin) = call(os, &env);
            let args = words(&cmd);
            assert_eq!(args[..6], ["shell", "ducky-1", "sh", "-c", GUEST_VARS_SCRIPT, "ducky"], "{os:?}");
            assert_eq!(args[6..], CREATE, "{os:?}: Podman's own arguments are unchanged");
            assert_eq!(String::from_utf8(stdin.unwrap()).unwrap(), "export POSTGRES_PASSWORD='hunter2'\nexport MODE='test'\nexec \"$@\" </dev/null\n", "{os:?}");
            // Without variables the call is what it always was.
            let (plain, none) = call(os, &[]);
            assert_eq!(words(&plain)[..3], ["shell", "ducky-1", "podman"], "{os:?}");
            assert!(none.is_none());
        }
        // Windows' client runs on the PC: its environment, as before.
        let (cmd, stdin) = call(Os::Windows, &env);
        assert_eq!((words(&cmd), stdin), (CREATE.map(String::from).to_vec(), None));
        assert!(cmd.get_envs().any(|(k, v)| k == "POSTGRES_PASSWORD" && v.is_some_and(|v| v == "hunter2")));
    }

    #[test]
    fn no_value_stands_in_the_arguments() {
        let env = vars(&[("POSTGRES_PASSWORD", "canary-7731")]);
        for os in [Os::Linux, Os::MacOs, Os::Windows] {
            assert!(!words(&call(os, &env).0).iter().any(|a| a.contains("canary-7731")), "{os:?}");
        }
        // Nor in limactl's environment, where it did nothing.
        assert!(!call(Os::Linux, &env).0.get_envs().any(|(k, _)| k == "POSTGRES_PASSWORD"));
        for refused in ["PATH", "a b"] {
            let why = guest_vars(&vars(&[(refused, "canary-7731")])).unwrap_err().to_string();
            assert!(why.contains(refused) && !why.contains("canary-7731"), "{why}");
        }
    }

    #[test]
    fn a_name_that_steers_windows_podman_is_refused() {
        let ask = |name: &str| client_call(Os::Windows, &engine::Paths::this_ducky(), "ducky-1", &CREATE.map(String::from), &vars(&[("MODE", "test"), (name, "canary-7731")]));
        for name in ["PATH", "Path", "CONTAINER_HOST", "containers_conf", "REGISTRY_AUTH_FILE", "UserProfile", "APPDATA", "LOCALAPPDATA", "SYSTEMROOT", "TEMP", "TMP"] {
            let why = ask(name).map(|_| ()).unwrap_err().to_string();
            assert!(why.contains(name) && !why.contains("canary-7731"), "{why}");
        }
        for name in ["POSTGRES_PASSWORD", "PATHS", "TEMPLATE", "discovery.type"] {
            assert!(ask(name).is_ok(), "{name}");
        }
    }

    #[test]
    fn a_name_with_a_dot_reaches_a_lima_container_as_a_file() {
        let args = ["container", "create", "-e", "MODE", "-e", "discovery.type", "elasticsearch:8"].map(String::from);
        let env = vars(&[("MODE", "test"), ("discovery.type", "single-node")]);
        let (cmd, stdin) = client_call(Os::Linux, &engine::Paths::this_ducky(), "ducky-1", &args, &env).unwrap();
        let given = words(&cmd);
        assert_eq!(given[6..], ["container", "create", "-e", "MODE", "--env-file", DOTTED_FILE, "elasticsearch:8"]);
        assert!(!given.iter().any(|a| a.contains("single-node")));
        assert_eq!(String::from_utf8(stdin.unwrap()).unwrap(), "exec 9<<'DUCKY_VARS'\ndiscovery.type=single-node\nDUCKY_VARS\nexport MODE='test'\nexec \"$@\" </dev/null\n");
        assert!(dotted_vars(&args, &vars(&[("a.b", "one\ntwo")])).is_err());
        for bad in ["$(id).x", "a.b;c", ".x", "1.a", "a b.c"] {
            assert!(!dotted(bad), "{bad}");
        }
    }

    #[test]
    fn a_name_that_steers_podman_is_refused() {
        for name in ["PATH", "HOME", "XDG_RUNTIME_DIR", "LD_PRELOAD", "CONTAINER_HOST", "CONTAINERS_CONF", "CONTAINERS_STORAGE_CONF", "REGISTRY_AUTH_FILE", "BASH_ENV"] {
            assert!(matches!(guest_vars(&vars(&[("MODE", "test"), (name, "x")])), Err(VmError::BadRequest { reason }) if reason.contains(name)), "{name}");
        }
        // A name is shell text in the VM.
        for name in ["A;reboot", "my.var", "$(id)", "1A", "A B", "A\nB", ""] {
            assert!(guest_vars(&vars(&[(name, "x")])).is_err(), "{name:?}");
        }
        for name in ["POSTGRES_PASSWORD", "_x", "PATHS", "HOMEPAGE", "STORAGE_BUCKET", "DOCKER_TAG", "p"] {
            assert!(guest_vars(&vars(&[(name, "x")])).is_ok(), "{name}");
        }
    }

    #[test]
    fn a_value_with_quotes_and_line_breaks_arrives_whole() {
        let hard = "it's \"two\"\nlines $HOME `id` \\ end\n";
        let stdin = guest_vars(&vars(&[("KEY", hard)])).unwrap();
        assert!(String::from_utf8(stdin).unwrap().starts_with("export KEY='it'\\''s \"two\"\nlines $HOME `id` \\ end\n'\n"));
    }

    /// The guest's script, run here with a fake `podman` that prints its arguments and `KEY`.
    #[cfg(unix)]
    #[test]
    fn the_guest_script_hands_podman_every_variable_or_fails() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = std::env::temp_dir().join(format!("ducky-guest-vars-{}", crate::api::uuid4()));
        std::fs::create_dir_all(&dir).unwrap();
        let fake = dir.join("podman");
        std::fs::write(&fake, "#!/bin/sh\nprintf '%s|' \"$@\" \"$KEY\"\ncat\n").unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        #[allow(clippy::disallowed_methods)] // a test's own short program
        let run = |stdin: Vec<u8>| {
            let mut cmd = std::process::Command::new("sh");
            cmd.args(["-c", GUEST_VARS_SCRIPT, "ducky", "create", "a b"]).env("PATH", format!("{}:{}", dir.display(), std::env::var("PATH").unwrap_or_default()));
            run_client(cmd, Some(stdin), Duration::from_secs(20), &Cancel::default(), None).unwrap()
        };
        let hard = "it's \"two\"\nlines $HOME `id` \\ end\n";
        let whole = guest_vars(&vars(&[("KEY", hard), ("p", "/bin/false")])).unwrap();
        let out = run(whole.clone());
        assert_eq!((out.exit_code, String::from_utf8(out.stdout).unwrap()), (0, format!("create|a b|{hard}|")));
        // Bigger than a pipe holds.
        let big = "x".repeat(100_000);
        assert_eq!(run(guest_vars(&vars(&[("KEY", &big)])).unwrap()).stdout.len(), "create|a b||".len() + big.len());
        // Cut off after a whole line, or inside a value: Podman never runs.
        let text = String::from_utf8(whole).unwrap();
        for cut in [text.find("exec ").unwrap(), text.find("lines").unwrap(), 0] {
            let out = run(text.as_bytes()[..cut].to_vec());
            assert!(out.exit_code != 0 && out.stdout.is_empty(), "cut at {cut}: {out:?}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ---- a build's lines while it runs

    type Seen = Arc<Mutex<Vec<(Instant, String)>>>;

    /// A build's feed, and each line it handed on with the time it did.
    fn watched() -> (Seen, Arc<build::Feed>) {
        let seen = Seen::default();
        let kept = Arc::clone(&seen);
        (seen, build::Feed::new(move |line| kept.lock().unwrap().push((Instant::now(), line.to_string()))))
    }

    fn texts(seen: &Seen) -> Vec<String> {
        seen.lock().unwrap().iter().map(|(_, line)| line.clone()).collect()
    }

    /// A program that says `one`, waits about two seconds and says `two`.
    #[allow(clippy::disallowed_methods)] // a test's own short program
    fn one_then_two() -> std::process::Command {
        let (shell, args) = if cfg!(windows) {
            ("cmd", vec!["/d", "/c", "echo one& ping -n 3 127.0.0.1 >nul& echo two"])
        } else {
            ("sh", vec!["-c", "echo one; sleep 2; echo two"])
        };
        let mut cmd = std::process::Command::new(shell);
        cmd.args(args);
        cmd
    }

    #[test]
    fn a_builds_lines_arrive_before_its_end() {
        let (seen, feed) = watched();
        let out = run_client(one_then_two(), None, Duration::from_secs(60), &Cancel::default(), Some(feed)).unwrap();
        let ended = Instant::now();
        assert_eq!(texts(&seen), ["one", "two"]);
        let first = seen.lock().unwrap()[0].0;
        assert!(ended.duration_since(first) >= Duration::from_millis(500), "the first line came only at the end");
        // The whole text is still the answer.
        assert_eq!(String::from_utf8_lossy(&out.stdout).split_whitespace().collect::<Vec<_>>(), ["one", "two"]);
    }

    #[test]
    fn a_split_line_is_joined() {
        let (seen, feed) = watched();
        let live = Live::new(Some(feed));
        live.piece(false, b"STEP 4/9: RUN np");
        live.piece(true, b"a warning\n");
        // Cut inside a word: however long it takes, it waits for the rest.
        live.show_waiting(Instant::now() + LINE_WAIT * 10);
        assert_eq!(texts(&seen), ["a warning"]);
        live.piece(false, b"m ci\r\n");
        assert_eq!(texts(&seen), ["a warning", "STEP 4/9: RUN npm ci"]);
        // A line that pauses at a word's end is shown after the wait, once.
        live.piece(false, b"Downloading... ");
        live.show_waiting(Instant::now());
        assert_eq!(seen.lock().unwrap().len(), 2, "not before the wait");
        live.show_waiting(Instant::now() + LINE_WAIT);
        live.show_waiting(Instant::now() + LINE_WAIT * 2);
        live.piece(false, b"done\n");
        assert_eq!(texts(&seen)[2..], ["Downloading...", "done"]);
    }

    #[test]
    fn a_secret_is_scrubbed_in_a_live_line() {
        let (seen, feed) = watched();
        let live = Arc::new(Live::new(Some(feed)));
        // Cut in two by the pipe, with a pause between the halves.
        live.piece(false, b"ARG TOKEN=hun");
        live.show_waiting(Instant::now() + LINE_WAIT * 10);
        let all = drain(Some(std::io::Cursor::new(b"ter2\n".to_vec())), &live, false).join().unwrap();
        assert_eq!(all, b"ter2\n", "the answer's own text is masked where it is kept");
        let shown = texts(&seen);
        assert!(shown.len() == 1 && shown[0].starts_with("ARG TOKEN=") && !shown[0].contains("hun") && !shown[0].contains("ter2"), "{shown:?}");
        // A cancelled build takes its mask away: a reader that is still going shows nothing more.
        live.stop();
        live.piece(false, b"late\n");
        live.show_waiting(Instant::now() + LINE_WAIT);
        assert_eq!(seen.lock().unwrap().len(), 1);
    }

    #[test]
    fn other_calls_feed_nothing() {
        let fed = |args: &[&str]| build_feed(&args.iter().map(|a| a.to_string()).collect::<Vec<_>>(), Some(watched().1)).is_some();
        for other in [&["ps", "-a"][..], &["info"], &["untag", "build", "build"], &["image", "exists", "build"], &["machine", "ssh", "m", "grep 'podman'"], &["machine", "inspect"], &[]] {
            assert!(!fed(other), "{other:?}");
        }
        assert!(fed(&["build", "--isolation=oci", "."]));
        assert!(fed(&["machine", "ssh", "m", "X=1 'podman' 'build' '--isolation=oci' '.'"]));
        // As this PC really starts one, and a build nobody watches.
        let real = build::start(&Machine::Shared, vec!["build".into(), ".".into()]);
        assert!(build_feed(&real, Some(watched().1)).is_some(), "{real:?}");
        assert!(build_feed(&real, None).is_none());
    }

    #[test]
    fn one_job_more_than_the_room_waits_and_none_fails() {
        use std::sync::atomic::AtomicUsize;
        let room = Room::default();
        let (now, peak) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let long = Duration::from_secs(20);
        std::thread::scope(|s| {
            let jobs: Vec<_> = (0..JOBS_AT_ONCE + 1)
                .map(|_| {
                    s.spawn(|| {
                        let _place = room.enter(JOBS_AT_ONCE, long, &Cancel::default())?;
                        peak.fetch_max(now.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
                        std::thread::sleep(Duration::from_millis(150));
                        now.fetch_sub(1, Ordering::SeqCst);
                        Ok::<(), VmError>(())
                    })
                })
                .collect();
            for job in jobs {
                assert_eq!(job.join().unwrap(), Ok(()), "a job over the cap waits; it never fails");
            }
        });
        let peak = peak.load(Ordering::SeqCst);
        assert!((1..=JOBS_AT_ONCE).contains(&peak), "{peak} ran at once");
        assert_eq!(*room.running.lock().unwrap(), 0, "every place was given back");

        // A full room: the next job waits its time out and is told the VM is busy; a cancelled one stops waiting.
        let full: Vec<_> = (0..JOBS_AT_ONCE).map(|_| room.enter(JOBS_AT_ONCE, long, &Cancel::default()).unwrap()).collect();
        assert!(matches!(room.enter(JOBS_AT_ONCE, Duration::from_millis(50), &Cancel::default()), Err(VmError::Refused { reason, .. }) if reason.contains("busy: 8 jobs")));
        let cancelled = Cancel::default();
        cancelled.set(CancelReason::EngineStopping);
        assert!(matches!(room.enter(JOBS_AT_ONCE, long, &cancelled), Err(VmError::Cancelled(CancelReason::EngineStopping))));
        drop(full);
        assert!(room.enter(JOBS_AT_ONCE, Duration::ZERO, &Cancel::default()).is_ok());

        // A real job goes through the room and gives its place back.
        let (vm, _fake, _client) = with_fake_client((true, true));
        assert_eq!(vm.run(&OperationKey("room-1".into()), &owner(), &podman_job(&["version"])).unwrap().exit_code, 0);
        assert_eq!(*vm.room.running.lock().unwrap(), 0);
    }

    #[test]
    fn a_machine_out_of_processes_is_busy_not_exit_126() {
        let said = |exit_code: i32, stderr: &str| JobResult { exit_code, stdout: Vec::new(), stderr: stderr.as_bytes().to_vec() };
        let pasta = "Error: preparing container 4447c8 for attach: failed to start pasta: fork/exec /usr/bin/pasta: resource temporarily unavailable\n";
        assert!(matches!(no_room(&said(126, pasta)), Some(VmError::Refused { reason, .. }) if reason.contains("busy")));
        assert!(no_room(&said(125, pasta)).is_some());
        // The program's own failure, and its own words, stay the job's answer.
        assert_eq!(no_room(&said(1, pasta)), None);
        assert_eq!(no_room(&said(126, "sh: fork: resource temporarily unavailable\n")), None);
        assert_eq!(no_room(&said(125, "Error: image not known\n")), None);
        assert_eq!(no_room(&said(0, "")), None);
    }

    #[test]
    fn a_job_sent_to_a_sleeping_vm_waits_for_the_wake_and_runs() {
        let (vm, fake, client) = asleep(Duration::from_millis(400));
        // Longer than the engine's patience: it used to answer "Starting the sandbox VM. Try again shortly."
        let ran = vm.run(&OperationKey("wake-1".into()), &owner(), &podman_job(&["version"])).unwrap();
        assert_eq!(ran.exit_code, 0);
        assert_eq!((fake.starts.load(Ordering::SeqCst), client.calls.lock().unwrap().len()), (1, 1));
        // A delete wakes the same way (the image claim's `rmi`).
        let (vm, _fake, _client) = asleep(Duration::from_millis(400));
        assert_eq!(vm.wake_for_job(&Cancel::default()), Ok(()));
        // So does work that asks the engine before its job (an image run's image check).
        let (vm, fake, client) = asleep(Duration::from_millis(400));
        assert_eq!(Commands::wake(&*vm), Ok(()));
        assert_eq!((fake.starts.load(Ordering::SeqCst), fake.state.lock().unwrap().1, client.calls.lock().unwrap().len()), (1, true, 0));
    }

    #[test]
    fn a_listing_sent_while_the_vm_goes_to_sleep_never_wakes_it() {
        let listing = podman_job(&crate::sandbox::rows::PS_ALL);
        let (vm, fake, client) = asleep(Duration::ZERO);
        assert!(matches!(vm.run_awake(&OperationKey("list-1".into()), &owner(), &listing), Err(VmError::Refused { reason, .. }) if reason.contains("asleep")));
        assert_eq!((fake.starts.load(Ordering::SeqCst), client.calls.lock().unwrap().len()), (0, 0));
        // As the inventory holds it: shared, behind the trait.
        let engine: Arc<dyn Engine> = Arc::new(Arc::clone(&vm));
        assert!(engine.run_awake(&OperationKey("list-2".into()), &owner(), &listing).is_err());
        assert_eq!(fake.starts.load(Ordering::SeqCst), 0);
        // A machine that is up answers.
        let (vm, fake, client) = with_fake_client((true, true));
        assert_eq!(vm.run_awake(&OperationKey("list-3".into()), &owner(), &listing).unwrap().exit_code, 0);
        assert_eq!((fake.starts.load(Ordering::SeqCst), client.calls.lock().unwrap().len()), (0, 1));
    }

    #[test]
    fn a_wake_that_fails_refuses_the_job_with_its_reason() {
        let (vm, fake, client) = asleep(Duration::from_millis(200));
        *fake.start_fails.lock().unwrap() = Some("WSL would not start".into());
        match vm.run(&OperationKey("wake-2".into()), &owner(), &podman_job(&["version"])) {
            Err(VmError::Refused { reason, .. }) => assert_eq!(reason, "WSL would not start"),
            other => panic!("{other:?}"),
        }
        assert!(client.calls.lock().unwrap().is_empty(), "nothing ran");
    }

    #[test]
    fn a_missing_cgroup_controller_is_named_not_the_internet() {
        let crun = "The sandbox image could not be built: Error: preparing container abc for attach: crun: controller `pids` is not available under /sys/fs/cgroup/user.slice/user-1000.slice/user@1000.service/user.slice/libpod-abc.scope/container: OCI runtime error";
        match set_up_answer(Err(crun.into())) {
            Err(VmError::Refused { reason, fix }) => {
                assert_eq!(reason, crun);
                assert!(fix.contains("cgroup controllers") && !fix.contains("internet"), "{fix}");
            }
            other => panic!("{other:?}"),
        }
        match set_up_answer(Err("The sandbox image could not be built: Error: initializing source docker://debian: dial tcp: i/o timeout".into())) {
            Err(VmError::Refused { fix, .. }) => assert!(fix.contains("internet")),
            other => panic!("{other:?}"),
        }
        // A user session that went away under Podman: its own fix, not the internet.
        match set_up_answer(Err("The sandbox image could not be built: Error: conmon exited prematurely".into())) {
            Err(VmError::Refused { fix, .. }) => assert_eq!(fix, super::windows::SESSION_DOWN),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_service_create_wakes_the_vm_before_its_image_check() {
        let (vm, fake, client) = asleep(Duration::from_millis(200));
        *fake.start_fails.lock().unwrap() = Some("WSL would not start".into());
        let create = JobSpec { program: "service".into(), ..podman_job(&["create", "web2", "--image", "docker.io/library/nginx:1"]) };
        // The wake's own answer: the image was never asked of a sleeping VM's Podman.
        match vm.run(&OperationKey("wake-svc".into()), &owner(), &create) {
            Err(VmError::Refused { reason, .. }) => assert_eq!(reason, "WSL would not start"),
            other => panic!("{other:?}"),
        }
        assert_eq!(fake.starts.load(Ordering::SeqCst), 1, "the create woke the VM");
        assert!(client.calls.lock().unwrap().is_empty(), "nothing ran");
    }

    #[test]
    fn the_wake_is_not_counted_against_the_jobs_timeout() {
        // The job may run 150 ms; the wake before it takes 500 ms.
        let (vm, _fake, client) = asleep(Duration::from_millis(500));
        let mut quick = podman_job(&["version"]);
        quick.timeout = Duration::from_millis(150);
        assert_eq!(vm.run(&OperationKey("wake-3".into()), &owner(), &quick).map(|r| r.exit_code), Ok(0), "a job that ends in time is not timed out by the wake");
        // A job that hangs gets its whole own time after the wake, then stops.
        let (vm, _fake, client_hung) = asleep(Duration::from_millis(500));
        client_hung.hang.store(true, Ordering::SeqCst);
        let asked = Instant::now();
        assert_eq!(vm.run(&OperationKey("wake-4".into()), &owner(), &quick), Err(VmError::TimedOut { after: Duration::from_millis(150) }));
        assert!(asked.elapsed() >= Duration::from_millis(600), "wake, then the job's own time: {:?}", asked.elapsed());
        assert_eq!((client.calls.lock().unwrap().len(), client_hung.calls.lock().unwrap().len()), (1, 1));
    }

    #[test]
    fn a_cancelled_job_stops_waiting_for_the_wake() {
        let (vm, _fake, client) = asleep(Duration::from_secs(3));
        let op = OperationKey("wake-5".into());
        let runner = {
            let (vm, op) = (Arc::clone(&vm), op.clone());
            std::thread::spawn(move || vm.run(&op, &owner(), &podman_job(&["version"])))
        };
        let asked = Instant::now();
        while vm.cancel(&op, CancelReason::ByCaller).is_err() {
            assert!(asked.elapsed() < Duration::from_secs(5), "the job never registered");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(runner.join().unwrap(), Err(VmError::Cancelled(CancelReason::ByCaller)));
        assert!(asked.elapsed() < Duration::from_secs(2), "{:?}", asked.elapsed());
        assert!(client.calls.lock().unwrap().is_empty());
    }

    fn podman_job(args: &[&str]) -> JobSpec {
        JobSpec { program: "podman".into(), args: args.iter().map(|a| a.to_string()).collect(), cwd: None, env: Vec::new(), timeout: Duration::from_secs(5) }
    }

    #[test]
    fn a_podman_job_runs_the_engines_client() {
        let (vm, fake, client) = with_fake_client((true, false));
        let ran = vm.run(&OperationKey("p1".into()), &owner(), &podman_job(&["container", "inspect", "ducky-chat-1"])).unwrap();
        assert_eq!((ran.exit_code, ran.stdout), (0, b"container inspect ducky-chat-1".to_vec()));
        assert_eq!(*client.calls.lock().unwrap(), [["container", "inspect", "ducky-chat-1"]]);
        assert_eq!(fake.starts.load(Ordering::SeqCst), 1, "a stopped machine is started for a command");

        // Stale and refused machines answer their fix and run nothing.
        for state in [EngineState::Stale, EngineState::Refused { reason: "r".into(), fix: "f".into() }] {
            assert!(matches!(gate(&state), Err(VmError::Refused { .. })), "{state:?}");
        }
    }

    #[test]
    fn a_service_job_runs_its_podman_jobs_in_order() {
        let (vm, _fake, client) = with_fake_client((true, true));
        let service = JobSpec {
            program: "service".into(),
            args: ["rebuild", "web", "--files"].map(String::from).to_vec(),
            // Under the sandboxes folder: on Windows the VM sees nothing else of the PC.
            cwd: Some(crate::sandbox::paths::root().join("chat-1").join("work").to_string_lossy().into_owned()),
            env: Vec::new(),
            timeout: Duration::from_secs(5),
        };
        assert_eq!(vm.run(&OperationKey("s1".into()), &owner(), &service).unwrap().exit_code, 0);
        // On Windows a build starts inside the VM: `podman machine ssh <machine> '… podman build …'`.
        let build = if cfg!(windows) { "machine" } else { "build" };
        let calls = client.calls.lock().unwrap().clone();
        assert_eq!(calls.iter().map(|a| a[0].as_str()).collect::<Vec<_>>(), [build, "compose"]);
        assert!(calls[0].join(" ").contains("--isolation=oci"), "the first job is the build: {:?}", calls[0]);

        // The first failure stops the rest.
        *client.fail.lock().unwrap() = Some(build.into());
        assert_eq!(vm.run(&OperationKey("s2".into()), &owner(), &service).unwrap().exit_code, 1);
        assert_eq!(client.calls.lock().unwrap().len(), 3, "compose never ran after the failed build");
    }

    #[test]
    fn a_compose_step_sends_its_checked_file_on_stdin() {
        let strings = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let file = std::env::temp_dir().join(format!("ducky-compose-step-{}.json", std::process::id()));
        std::fs::write(&file, b"{\"name\":\"page\"}").unwrap();
        let path = file.to_string_lossy().into_owned();
        let (args, stdin) = compose_on_stdin(&strings(&["compose", "-p", "ducky-1-page", "-f", &path, "up", "-d", "api"])).unwrap();
        assert_eq!(args, strings(&["-p", "ducky-1-page", "-f", "-", "up", "-d", "api"]), "no PC path reaches compose");
        assert_eq!(stdin.as_deref(), Some(&b"{\"name\":\"page\"}"[..]));
        let _ = std::fs::remove_file(&file);
        // A step with no file runs as is; a missing file is refused before anything runs.
        assert_eq!(compose_on_stdin(&strings(&["compose", "-p", "p", "stop", "web"])).unwrap(), (strings(&["-p", "p", "stop", "web"]), None));
        assert!(matches!(compose_on_stdin(&strings(&["compose", "-p", "p", "-f", &path, "up"])), Err(VmError::BadRequest { .. })));
    }

    #[test]
    fn a_pulled_image_is_listed_for_its_owner_and_only_its_owner_deletes_it() {
        let (vm, _fake, client) = with_fake_client((true, true));
        let (ours, theirs) = (OwnerKey::new("chat-1", "ours"), OwnerKey::new("chat-1", "theirs"));
        let pull = podman_job(&["pull", "-q", "docker.io/library/busybox:latest"]);
        assert!(vm.inventory().unwrap().resources.is_empty());
        // A pull that failed and a job that pulls nothing leave no claim.
        *client.fail.lock().unwrap() = Some("pull".into());
        assert_eq!(vm.run(&OperationKey("failed".into()), &ours, &pull).unwrap().exit_code, 1);
        *client.fail.lock().unwrap() = None;
        vm.run(&OperationKey("ps".into()), &ours, &podman_job(&["ps"])).unwrap();
        assert!(vm.inventory().unwrap().resources.is_empty());

        vm.run(&OperationKey("ours".into()), &ours, &pull).unwrap();
        vm.run(&OperationKey("theirs".into()), &theirs, &pull).unwrap();
        let listed = vm.inventory().unwrap().resources;
        let of = |owner: &OwnerKey| listed.iter().filter(|r| r.owner == *owner).cloned().collect::<Vec<_>>();
        let (mine, other) = (of(&ours), of(&theirs));
        assert_eq!((mine.len(), other.len(), listed.len()), (1, 1, 2), "{listed:?}");
        let (mine, other) = (mine[0].clone(), other[0].clone());

        let op = OperationKey("delete".into());
        let rmis = || client.calls.lock().unwrap().iter().filter(|a| a[0] == "rmi").cloned().collect::<Vec<_>>();
        assert_eq!(vm.delete(&op, &theirs, &mine.name, mine.generation), Err(VmError::NotOwner));
        let stale = Generation(mine.generation.0 - 1);
        assert_eq!(vm.delete(&op, &ours, &mine.name, stale), Err(VmError::RevisionConflict { expected: stale, actual: mine.generation }));
        assert_eq!(vm.inventory().unwrap().resources.len(), 2);

        vm.delete(&op, &ours, &mine.name, mine.generation).unwrap();
        assert!(rmis().is_empty(), "the other owner still holds the image");
        assert_eq!(vm.inventory().unwrap().resources, std::slice::from_ref(&other));
        assert!(matches!(vm.delete(&op, &ours, &mine.name, mine.generation), Err(VmError::NotFound { .. })));
        vm.delete(&op, &theirs, &other.name, other.generation).unwrap();
        assert_eq!(rmis(), [["rmi", "docker.io/library/busybox:latest"]], "the last claim takes the image with it, unforced");
        assert!(vm.inventory().unwrap().resources.is_empty());
    }

    #[test]
    fn arguments_too_long_for_a_windows_command_line_are_refused_before_anything_starts() {
        let (vm, _fake, client) = with_fake_client((true, true));
        let big = "x".repeat(64 * 1024);
        let job = podman_job(&["run", "--rm", "box", "sh", "-c", "cat", "sh", &big]);
        match vm.run(&OperationKey("big".into()), &owner(), &job) {
            Err(VmError::BadRequest { reason }) => assert!(reason.contains("32767") && reason.contains("file"), "{reason}"),
            other => panic!("{other:?}"),
        }
        assert!(client.calls.lock().unwrap().is_empty(), "nothing was started");
        // Quotes and backslashes count twice; a 16 KB argument fits; Linux and macOS are not limited here.
        assert!(fits_command_line(Os::Windows, &["\"".repeat(16_000)]).is_err());
        assert!(fits_command_line(Os::Windows, &["x".repeat(16 * 1024)]).is_ok());
        assert!(fits_command_line(Os::Linux, std::slice::from_ref(&big)).is_ok() && fits_command_line(Os::MacOs, &[big]).is_ok());
        // The room kept for the client's own words holds for a 240-character data root.
        let root = std::path::PathBuf::from(format!(r"C:\{}", "d".repeat(237)));
        let paths = engine::Paths { tools_root: root.join("tools"), app_data: root.clone(), lima_home: root };
        let client = engine::podman(Os::Windows, &paths, "uefn-ducky-0123456789abcdef");
        let own: usize = client.program.to_string_lossy().encode_utf16().count() + client.first_args.iter().map(|a| a.len() + 3).sum::<usize>();
        assert!(own + 3 <= CLIENT_ROOM, "the client's own words take {own} characters");
    }

    #[test]
    fn another_program_is_a_bad_request() {
        let (vm, _fake, client) = with_fake_client((true, true));
        for program in ["sh", "cmd.exe", "/usr/bin/podman", ""] {
            let job = JobSpec { program: program.into(), ..podman_job(&["ps"]) };
            assert!(matches!(vm.run(&OperationKey(format!("x-{program}")), &owner(), &job), Err(VmError::BadRequest { .. })), "{program}");
        }
        assert!(client.calls.lock().unwrap().is_empty());
    }

    #[test]
    fn the_box_image_is_built_through_the_real_job_rule() {
        let _s = image::TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let (vm, _fake, client) = with_fake_client((true, true));
        *client.fail.lock().unwrap() = Some("image".into()); // `image exists` says no
        assert_eq!(image::ensure_box_image(&*vm), Ok(image::BoxImage::Ready(image::box_image())));
        let firsts: Vec<String> = client.calls.lock().unwrap().iter().map(|a| a[0].clone()).collect();
        // The old images are looked for twice: by Ducky's label, and by the name from before it.
        assert_eq!(firsts, ["image", "run", "ps", "wait", "commit", "rm", "images", "images"]);
    }

    #[test]
    fn the_same_operation_runs_once() {
        let (vm, _fake, client) = with_fake_client((true, true));
        let op = OperationKey("same".into());
        let callers: Vec<_> = (0..2)
            .map(|_| {
                let (vm, op) = (Arc::clone(&vm), op.clone());
                std::thread::spawn(move || vm.run(&op, &owner(), &podman_job(&["ps"])))
            })
            .collect();
        let answers: Vec<_> = callers.into_iter().map(|c| c.join().unwrap()).collect();
        assert_eq!(answers[0], answers[1]);
        assert_eq!(vm.run(&op, &owner(), &podman_job(&["ps"])), answers[0]);
        assert_eq!(client.calls.lock().unwrap().len(), 1);
    }

    #[test]
    fn kept_answers_stay_under_their_count_and_byte_caps() {
        let jobs = Jobs::default();
        let answer = |n: usize| Ok(JobResult { exit_code: 0, stdout: vec![b'x'; n], stderr: Vec::new() });
        // Many more small answers than the count cap: the newest stay, replayed; the oldest run again.
        for i in 0..KEPT_ANSWERS * 3 {
            jobs.once(&OperationKey(format!("k{i}")), |_| answer(10)).unwrap();
        }
        let kept = |jobs: &Jobs| {
            let s = jobs.slots.lock().unwrap();
            assert_eq!(s.by_key.len(), s.finished.len(), "every kept answer is listed once");
            (s.finished.len(), s.bytes)
        };
        assert_eq!(kept(&jobs).0, KEPT_ANSWERS);
        let last = OperationKey(format!("k{}", KEPT_ANSWERS * 3 - 1));
        assert_eq!(jobs.once(&last, |_| panic!("a recent key replays")).unwrap().stdout.len(), 10);
        let mut again = false;
        jobs.once(&OperationKey("k0".into()), |_| { again = true; answer(10) }).unwrap();
        assert!(again, "an old key runs again");
        // Big answers: the bytes cap holds well before the count cap; a lone huge one is still kept.
        for i in 0..50 {
            jobs.once(&OperationKey(format!("big{i}")), |_| answer(32 << 10)).unwrap();
            assert!(kept(&jobs).1 <= KEPT_BYTES, "after {i}: {:?}", kept(&jobs));
        }
        jobs.once(&OperationKey("huge".into()), |_| answer(KEPT_BYTES * 2)).unwrap();
        assert_eq!(kept(&jobs).0, 1, "only the newest stays");
    }

    #[test]
    fn cancel_ends_the_run() {
        let (vm, _fake, client) = with_fake_client((true, true));
        client.hang.store(true, Ordering::SeqCst);
        let op = OperationKey("long".into());
        let running = {
            let (vm, op) = (Arc::clone(&vm), op.clone());
            std::thread::spawn(move || vm.run(&op, &owner(), &podman_job(&["build", "."])))
        };
        let began = Instant::now();
        while client.calls.lock().unwrap().is_empty() {
            assert!(began.elapsed() < Duration::from_secs(30), "no call came in 30 s");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(vm.cancel(&op, CancelReason::ByCaller), Ok(()));
        assert_eq!(running.join().unwrap(), Err(VmError::Cancelled(CancelReason::ByCaller)));
        assert!(matches!(vm.cancel(&OperationKey("never".into()), CancelReason::ByCaller), Err(VmError::NotFound { .. })));
    }

    #[test]
    fn the_caps_level_is_watched_until_decided() {
        let (vm, _fake, _client) = with_fake_client((true, false));
        assert_eq!(vm.caps_level(), CapsLevel::Watched);
        vm.remember_caps(&vm.boot_key(), CapsLevel::Each);
        assert_eq!(vm.caps_level(), CapsLevel::Each);
        // A new boot decides again; until then it is watched.
        vm.ensure().unwrap();
        assert_eq!(vm.caps_level(), CapsLevel::Watched);
    }

    #[test]
    fn quiet_output_returns_stdout_and_never_wakes() {
        let top: Vec<String> = ["top", "ducky-c1-web", "pid", "comm"].map(String::from).to_vec();
        let (vm, _fake, _client) = with_fake_client((true, true));
        let engine: &dyn Engine = &vm;
        assert_eq!(quiet_podman(Some(engine), &top), Ok(b"top ducky-c1-web pid comm".to_vec()), "the fake echoes its args as stdout");

        let (vm, fake, client) = with_fake_client((true, false));
        let engine: &dyn Engine = &vm;
        assert!(quiet_podman(Some(engine), &top).is_err_and(|why| why.contains("asleep")));
        assert_eq!(fake.starts.load(Ordering::SeqCst), 0);
        assert!(client.calls.lock().unwrap().is_empty());
        assert_eq!(vm.state(), EngineState::Sleeping);
    }

    #[test]
    fn quiet_calls_never_wake_a_sleeping_machine() {
        let (vm, fake, client) = with_fake_client((true, false));
        assert_eq!(vm.state(), EngineState::Sleeping);
        let engine: &dyn Engine = &vm;
        assert!(quiet_podman(Some(engine), &["update".into(), "--memory".into(), "512m".into(), "c1".into()]).is_err());
        assert!(cgroup_caps_with(Some(engine), "c1").is_err());
        assert!(quiet_podman(None, &["ps".into()]).is_err(), "no VM: a sentence");
        assert_eq!(fake.starts.load(Ordering::SeqCst), 0);
        assert!(client.calls.lock().unwrap().is_empty());
        assert_eq!(vm.state(), EngineState::Sleeping);

        // A ready machine runs them.
        let (vm, _fake, client) = with_fake_client((true, true));
        let engine: &dyn Engine = &vm;
        assert_eq!(quiet_podman(Some(engine), &["update".into(), "c1".into()]), Ok(b"update c1".to_vec()));
        assert!(cgroup_caps_with(Some(engine), "-x").is_err(), "no flag as a name");
        // The fake answers one line, not the two files: unreadable, said as a sentence.
        assert_eq!(cgroup_caps_with(Some(engine), "c1"), Err("c1's cgroup caps were unreadable.".into()));
        let calls = client.calls.lock().unwrap();
        assert_eq!(calls[0], ["update", "c1"]);
        assert_eq!(calls[1], ["exec", "c1", "cat", "/sys/fs/cgroup/memory.max", "/sys/fs/cgroup/cpu.max"]);
        // An image without `cat`: Podman is asked instead.
        assert_eq!(calls[2], ["inspect", "--type", "container", "--format", SET_CAPS, "c1"]);
    }

    #[test]
    fn a_container_without_cat_shows_the_caps_podman_set() {
        assert_eq!(set_caps("268435456 1000000000\n"), Some(("268435456".into(), "100000 100000".into())));
        let (memory, cpu) = set_caps("6442450944 500000000").unwrap();
        assert_eq!(limits::parse_cgroup(&memory, &cpu), (Some(6144), Some(0.5)));
        assert_eq!(set_caps("0 0"), Some(("max".into(), "max".into())), "no cap");
        assert_eq!(set_caps("Error: no such container"), None);
    }

    fn service_job(args: &[&str]) -> JobSpec {
        JobSpec { program: "service".into(), ..podman_job(args) }
    }

    #[test]
    fn a_cluster_start_job_never_reaches_podman() {
        let (vm, fake, client) = with_fake_client((true, false));
        let ran = vm.run(&OperationKey("c1".into()), &owner(), &service_job(&["cluster-start", "dev"])).unwrap();
        assert_eq!(ran.exit_code, 0);
        assert_eq!(serde_json::from_slice::<Value>(&ran.stdout).unwrap()["state"], "running");
        assert_eq!(client.clusters.load(Ordering::SeqCst), 1);
        assert!(client.calls.lock().unwrap().is_empty(), "no podman step");
        assert_eq!(fake.starts.load(Ordering::SeqCst), 1, "the engine's start rule still applies");

        // A refusal is the job's failure with its own sentence.
        *client.fail.lock().unwrap() = Some("cluster-start".into());
        let refused = vm.run(&OperationKey("c2".into()), &owner(), &service_job(&["cluster-start", "dev"])).unwrap();
        assert_eq!((refused.exit_code, refused.stderr), (1, b"2 clusters are already running.".to_vec()));
        assert!(client.calls.lock().unwrap().is_empty());
    }

    #[test]
    fn a_transfer_job_runs_the_archive_path() {
        let (vm, _fake, client) = with_fake_client((true, true));
        let job = service_job(&["transfer", "web", "import", "C:/Users/me/web.tar"]);
        let ran = vm.run(&OperationKey("t1".into()), &owner(), &job).unwrap();
        assert_eq!(ran.exit_code, 0);
        assert_eq!(*client.transfers.lock().unwrap(), [["import", "C:/Users/me/web.tar"]]);
        assert!(client.calls.lock().unwrap().is_empty(), "no podman step");

        *client.fail.lock().unwrap() = Some("transfer".into());
        let refused = vm.run(&OperationKey("t2".into()), &owner(), &job).unwrap();
        assert_eq!((refused.exit_code, refused.stderr), (1, b"That archive is bigger than the disk has room for.".to_vec()));

        // One run per operation.
        assert_eq!(vm.run(&OperationKey("t1".into()), &owner(), &job).unwrap(), ran);
        assert_eq!(client.transfers.lock().unwrap().len(), 2);
    }

    #[test]
    fn cancel_reaches_a_running_transfer() {
        let (vm, _fake, client) = with_fake_client((true, true));
        client.hang.store(true, Ordering::SeqCst);
        let op = OperationKey("long-transfer".into());
        let running = {
            let (vm, op) = (Arc::clone(&vm), op.clone());
            std::thread::spawn(move || vm.run(&op, &owner(), &service_job(&["transfer", "web", "export", "web", "C:/out.tar"])))
        };
        let began = Instant::now();
        while client.transfers.lock().unwrap().is_empty() {
            assert!(began.elapsed() < Duration::from_secs(30), "no transfer began in 30 s");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(vm.cancel(&op, CancelReason::ByCaller), Ok(()));
        assert_eq!(running.join().unwrap(), Err(VmError::Cancelled(CancelReason::ByCaller)));
    }

    #[test]
    fn a_cancelled_rebuild_finishes_its_stop_then_runs_its_undo() {
        let (vm, _fake, client) = with_fake_client((true, true));
        *client.slow.lock().unwrap() = Some(("stop".into(), Duration::from_millis(200)));
        let steps: Vec<JobSpec> = [&["create", "api-next"][..], &["stop", "--time", "10", "api"], &["rm", "-f", "api"], &["rename", "api-next", "api"], &["start", "api"]].iter().map(|a| podman_job(a)).collect();
        let undo: Vec<JobSpec> = [&["rename", "api-next", "api"][..], &["rm", "-f", "--ignore", "api-next"], &["start", "api"]].iter().map(|a| podman_job(a)).collect();
        let cancel = Arc::new(Cancel::default());
        let running = {
            let (vm, cancel, steps, undo) = (Arc::clone(&vm), Arc::clone(&cancel), steps.clone(), undo.clone());
            std::thread::spawn(move || vm.run_steps(&owner(), &steps, &undo, &cancel))
        };
        let began = Instant::now();
        while !client.calls.lock().unwrap().iter().any(|c| c[0] == "stop") {
            assert!(began.elapsed() < Duration::from_secs(30), "no stop came in 30 s");
            std::thread::sleep(Duration::from_millis(5));
        }
        cancel.set(CancelReason::ByCaller);
        assert_eq!(running.join().unwrap(), Err(VmError::Cancelled(CancelReason::ByCaller)));
        assert_eq!(client.cut.load(Ordering::SeqCst), 0, "the stop was killed halfway");
        let calls: Vec<Vec<String>> = client.calls.lock().unwrap().clone();
        let ran: Vec<Vec<String>> = steps[..2].iter().chain(&undo).map(|j| j.args.clone()).collect();
        assert_eq!(calls, ran, "no rebuild step after the cancel, then the whole undo");

        // A job without an undo is still cancelled inside its step.
        let one = [podman_job(&["stop", "web"])];
        let cancel = Arc::new(Cancel::default());
        let running = {
            let (vm, cancel, one) = (Arc::clone(&vm), Arc::clone(&cancel), one.clone());
            std::thread::spawn(move || vm.run_steps(&owner(), &one, &[], &cancel))
        };
        let began = Instant::now();
        while client.calls.lock().unwrap().len() < ran.len() + 1 {
            assert!(began.elapsed() < Duration::from_secs(30), "the next step did not begin in 30 s");
            std::thread::sleep(Duration::from_millis(5));
        }
        cancel.set(CancelReason::ByCaller);
        assert_eq!(running.join().unwrap(), Err(VmError::Cancelled(CancelReason::ByCaller)));
        assert_eq!(client.cut.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_name_says_whose_it_is() {
        for name in ["ducky-chat-a", "ducky-vol-chat-a.shop.db", "localhost/ducky-chat-a/api:dev", "ducky-chat-a/api:dev"] {
            assert!(says(name, "chat-a"), "{name}");
            assert!(!says(name, "chat-b"), "{name}");
        }
        assert!(!says("docker.io/library/alpine:3.20", "chat-a") && !says("", "chat-a"));
    }

    #[test]
    fn every_vm_module_file_is_declared() {
        let declared = include_str!("vm.rs");
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/sandbox/vm");
        let mut missing = Vec::new();
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_some_and(|e| e == "rs") {
                let stem = path.file_stem().unwrap().to_string_lossy().into_owned();
                if !declared.contains(&format!("pub mod {stem};")) && !WAITING.contains(&stem.as_str()) {
                    missing.push(stem);
                }
            }
        }
        assert!(missing.is_empty(), "files under sandbox/vm/ never compiled (add `pub mod <name>;` to vm.rs): {missing:?}");
        for stem in WAITING {
            assert!(dir.join(format!("{stem}.rs")).exists(), "{stem}.rs is gone: drop it from WAITING");
            assert!(!declared.contains(&format!("pub mod {stem};")), "{stem} is declared now: drop it from WAITING");
        }
    }

    #[test]
    fn stale_generation_delete_is_a_revision_conflict_and_starts_nothing() {
        let fake = FakeEngine::new(
            EngineState::Sleeping,
            vec![ResourceRef { owner: owner(), name: "img".into(), generation: Generation(3) }],
        );
        let err = fake.delete(&OperationKey("d1".into()), &owner(), "img", Generation(2)).unwrap_err();
        assert_eq!(err, VmError::RevisionConflict { expected: Generation(2), actual: Generation(3) });
        assert_eq!(fake.starts(), 0);
        assert_eq!(fake.state(), EngineState::Sleeping);
        assert_eq!(fake.inventory().unwrap().resources.len(), 1);
    }

    #[test]
    fn two_callers_with_one_request_run_it_once() {
        let fake = Arc::new(FakeEngine::ready());
        let op = OperationKey("same".into());
        let handles: Vec<_> = (0..2)
            .map(|_| {
                let (fake, op) = (fake.clone(), op.clone());
                std::thread::spawn(move || fake.run(&op, &owner(), &job()))
            })
            .collect();
        let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        assert_eq!(results[0], results[1]);
        assert_eq!(results[0].as_ref().unwrap().stdout, b"a b c");
        assert_eq!(fake.executions(), 1);
    }

    #[test]
    fn reads_leave_a_sleeping_engine_asleep() {
        let fake = FakeEngine::sleeping();
        assert_eq!(fake.inventory().unwrap().state, EngineState::Sleeping);
        assert_eq!(fake.state(), EngineState::Sleeping);
        assert_eq!(fake.starts(), 0);
    }

    #[test]
    fn stale_and_refused_engines_refuse_with_a_fix() {
        for fake in [FakeEngine::stale(), FakeEngine::refused()] {
            match fake.run(&OperationKey("x".into()), &owner(), &job()) {
                Err(VmError::Refused { fix, .. }) => assert!(!fix.is_empty()),
                other => panic!("expected refusal, got {other:?}"),
            }
            assert_eq!(fake.executions(), 0);
        }
    }

    #[test]
    fn unimplemented_operations_stay_unavailable() {
        let fake = FakeEngine::ready();
        assert_eq!(fake.budget(), Err(VmError::Unavailable { op: "budget" }));
        assert_eq!(fake.install_status(), Err(VmError::Unavailable { op: "install_status" }));
        assert_eq!(
            fake.cancel(&OperationKey("x".into()), CancelReason::ByCaller),
            Err(VmError::Unavailable { op: "cancel" })
        );
    }

    #[test]
    fn job_spec_refuses_bad_input() {
        let mut j = job();
        j.timeout = Duration::ZERO;
        assert!(j.validate().is_err());
        let mut j = job();
        j.args.push("a\0b".into());
        assert!(j.validate().is_err());
        let mut j = job();
        j.env.push(("A=B".into(), "x".into()));
        assert!(j.validate().is_err());
        assert!(job().validate().is_ok());
    }

    // ---- rows left running after a crash

    /// This run of Ducky began at 1000: rows started before it are an earlier run's.
    const BORN: u64 = 1000;

    const CRASH_PS: &str = r#"[
      {"Id":"o1","Names":["web"],"Image":"nginx","State":"running","StartedAt":100,"Labels":{"ducky.chat":"c1"},"Ports":[{"host_port":8080,"range":1}]},
      {"Id":"n1","Names":["api"],"Image":"python:3.12","State":"running","StartedAt":2000,"Labels":{"ducky.chat":"c1"}},
      {"Id":"f1","Names":["ducky-c1-lookalike"],"Image":"nginx","State":"running","StartedAt":100,"Labels":{"ducky.chatty":"c1"}},
      {"Id":"s1","Names":["shop-web"],"Image":"nginx","State":"running","StartedAt":100,
       "Labels":{"ducky.chat":"c2","com.docker.compose.project":"shop","com.docker.compose.service":"web"}},
      {"Id":"s2","Names":["shop-db"],"Image":"postgres","State":"running","StartedAt":100,
       "Labels":{"ducky.chat":"c2","com.docker.compose.project":"shop","com.docker.compose.service":"db"}},
      {"Id":"p0","Names":["blog-pod-infra"],"Image":"pause","State":"running","StartedAt":100,"PodName":"blog-pod","IsInfra":true,"Labels":{"ducky.chat":"gone"}},
      {"Id":"p1","Names":["blog-pod-wp"],"Image":"wordpress","State":"running","StartedAt":100,"PodName":"blog-pod","Labels":{"ducky.chat":"gone"}},
      {"Id":"b1","Names":["ducky-box-c1"],"Image":"ducky-box","State":"running","StartedAt":100,"Labels":{"ducky.chat":"c1","ducky.box":"1"}},
      {"Id":"x1","Names":["old-job"],"Image":"alpine","State":"exited","StartedAt":100,"Labels":{"ducky.chat":"c1"}}
    ]"#;

    /// An engine found after a crash: `ps` answers [`CRASH_PS`], every call is recorded.
    struct Crashed {
        state: EngineState,
        calls: Mutex<Vec<Vec<String>>>,
        /// An argument whose call exits 1.
        fail: Option<&'static str>,
    }

    impl Crashed {
        fn new(state: EngineState) -> Crashed {
            Crashed { state, calls: Mutex::new(Vec::new()), fail: None }
        }
        fn calls(&self) -> Vec<Vec<String>> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl Commands for Crashed {
        fn run(&self, _op: &OperationKey, _owner: &OwnerKey, job: &JobSpec) -> VmResult<JobResult> {
            self.calls.lock().unwrap().push(job.args.clone());
            let failed = self.fail.is_some_and(|f| job.args.iter().any(|a| a == f));
            let stdout = if job.args[0] == "ps" { CRASH_PS.as_bytes().to_vec() } else { Vec::new() };
            Ok(JobResult { exit_code: i32::from(failed), stdout, stderr: b"no such container".to_vec() })
        }
    }
    impl Health for Crashed {
        fn state(&self) -> EngineState {
            self.state.clone()
        }
    }
    impl Storage for Crashed {}
    impl Capacity for Crashed {}
    impl Services for Crashed {}
    impl Recovery for Crashed {}
    impl Installer for Crashed {}

    fn chat_exists(chat: &str) -> bool {
        chat != "gone"
    }

    fn listed(engine: &Crashed, book: &RecoveryBook) -> RecoveryState {
        orphans_with(Some(engine), book, BORN, 5000)
    }

    fn names(state: &RecoveryState) -> Vec<&str> {
        state.orphans.iter().map(|o| o.name.as_str()).collect()
    }

    #[test]
    fn only_an_earlier_runs_labelled_rows_are_orphans() {
        let (engine, book) = (Crashed::new(EngineState::Ready), RecoveryBook::default());
        let state = listed(&engine, &book);
        // `api` started in this run, the lookalike has no `ducky.chat` label, the box and
        // the exited job are not rows left running.
        assert_eq!(names(&state), ["web", "shop", "blog-pod"]);
        assert_eq!(engine.calls(), [["ps", "--pod", "--format", "json"]]);

        let out = state.to_json();
        assert_eq!(out["needed"], true);
        assert_eq!(out["actions"], json!(["adopt", "stop_all", "forget"]));
        assert_eq!(out["generation"], state.generation);
        let web = &out["orphans"][0];
        assert_eq!(
            (web["id"].as_str(), web["kind"].as_str(), web["name"].as_str(), web["state"].as_str(), web["budget"].as_str()),
            (Some("container:c1:web"), Some("container"), Some("web"), Some("running"), Some("containers"))
        );
        assert_eq!((web["conv_id"].as_str(), web["image"].as_str(), &web["ports"], web["updated"].as_u64()), (Some("c1"), Some("nginx"), &json!([8080]), Some(5000)));
        assert_eq!((out["orphans"][1]["kind"].as_str(), out["orphans"][1]["project"].as_str()), (Some("stack"), Some("shop")));
        assert_eq!(out["orphans"][2]["kind"], "stack", "a pod shows as a group: the tab has no pod kind");
        assert!(!out.to_string().contains("lookalike"), "a foreign container is never listed");

        // The same rows again: the same generation.
        assert_eq!(listed(&engine, &book).generation, state.generation);
    }

    #[test]
    fn adopt_gives_rows_back_to_chats_that_still_exist() {
        let (engine, book) = (Crashed::new(EngineState::Ready), RecoveryBook::default());
        let seen = listed(&engine, &book).generation;
        let done = recover_with(Some(&engine), &book, &chat_exists, "adopt", seen, 5001).unwrap();
        assert_eq!(done.done, ["web", "shop"]);
        assert_eq!(done.left.len(), 1, "blog-pod's chat is gone: {:?}", done.left);
        assert_ne!(done.generation, seen);
        assert_eq!(engine.calls().len(), 1, "adopting runs nothing in the engine");

        let job = done.to_json();
        assert_eq!((job["action"].as_str(), job["state"].as_str(), job["verb"].as_str()), (Some("recover"), Some("done"), Some("adopt")));
        assert!(job["error"].as_str().is_some_and(|e| e.contains("blog-pod")));

        // `web` and `shop` are under their chats again; only the ownerless pod is left.
        assert_eq!(names(&listed(&engine, &book)), ["blog-pod"]);
    }

    #[test]
    fn stop_all_stops_the_orphans_and_keeps_their_data() {
        let (engine, book) = (Crashed::new(EngineState::Ready), RecoveryBook::default());
        let seen = listed(&engine, &book).generation;
        let done = recover_with(Some(&engine), &book, &chat_exists, "stop_all", seen, 5001).unwrap();
        assert_eq!(done.done, ["web", "shop", "blog-pod"]);
        let calls = engine.calls();
        assert_eq!(calls[1..], [vec!["stop", "web"], vec!["stop", "shop-web", "shop-db"], vec!["pod", "stop", "blog-pod"]]);
        let words: Vec<&String> = calls.iter().flatten().collect();
        for never in ["rm", "volume", "prune", "kill", "api", "ducky-c1-lookalike", "ducky-box-c1"] {
            assert!(!words.iter().any(|w| *w == never), "{never} in {calls:?}");
        }

        // A stop that fails leaves its row listed and says why.
        let (mut engine, book) = (Crashed::new(EngineState::Ready), RecoveryBook::default());
        engine.fail = Some("web");
        let seen = listed(&engine, &book).generation;
        let done = recover_with(Some(&engine), &book, &chat_exists, "stop_all", seen, 5001).unwrap();
        assert_eq!(done.done, ["shop", "blog-pod"]);
        assert!(done.left[0].0 == "web" && done.left[0].1.contains("no such container"), "{:?}", done.left);
    }

    #[test]
    fn forget_drops_the_records_and_touches_nothing() {
        let (engine, book) = (Crashed::new(EngineState::Ready), RecoveryBook::default());
        let seen = listed(&engine, &book).generation;
        let done = recover_with(Some(&engine), &book, &chat_exists, "forget", seen, 5001).unwrap();
        assert_eq!(done.done.len(), 3);
        assert_eq!(engine.calls().len(), 1, "only the listing ran");
        let after = listed(&engine, &book);
        assert!(after.orphans.is_empty());
        assert_eq!(after.to_json()["needed"], false);
        assert_eq!(after.to_json()["actions"], json!([]));
    }

    #[test]
    fn a_stale_generation_and_an_unknown_action_change_nothing() {
        let (engine, book) = (Crashed::new(EngineState::Ready), RecoveryBook::default());
        let seen = listed(&engine, &book).generation;
        assert!(recover_with(Some(&engine), &book, &chat_exists, "stop_all", seen + 1, 5001).is_err_and(|e| e.contains("changed")));
        for action in ["delete", "remove", "", "ADOPT", "stop"] {
            assert!(recover_with(Some(&engine), &book, &chat_exists, action, seen, 5001).is_err(), "{action}");
        }
        assert_eq!(engine.calls().len(), 1, "nothing ran");
        let again = listed(&engine, &book);
        assert_eq!((names(&again), again.generation), (vec!["web", "shop", "blog-pod"], seen));
    }

    #[test]
    fn an_engine_that_is_off_is_never_called() {
        for state in [EngineState::Sleeping, EngineState::Absent, EngineState::Starting, EngineState::Stopping] {
            let (engine, book) = (Crashed::new(state.clone()), RecoveryBook::default());
            let found = listed(&engine, &book);
            assert!(found.orphans.is_empty() && !found.note.is_empty(), "{state:?}");
            let out = found.to_json();
            assert_eq!((out["needed"].as_bool(), out["engine"].as_str()), (Some(false), Some("stopped")), "{state:?}");
            assert!(recover_with(Some(&engine), &book, &chat_exists, "stop_all", found.generation, 5001).is_err(), "{state:?}");
            assert!(engine.calls().is_empty(), "{state:?}");
        }
        // A PC that never set the VM up.
        let found = orphans_with(None, &RecoveryBook::default(), BORN, 5000);
        assert!(found.orphans.is_empty() && !found.note.is_empty());
    }
}
