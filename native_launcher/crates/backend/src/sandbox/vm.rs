//! Ducky's Linux VM engine: the interface (in `contracts`), the real engine behind it
//! ([`Vm`] over `engine::VmEngine`) and an in-memory fake for consumers' tests.
//!
//! Reads (`production()`, [`status`]) never set up or start the machine and never make the
//! engine on a PC that never used the VM. Only [`ready`] wakes it; every time it does, the
//! Mac's own addresses are blocked again (they change with its network).

pub mod apps;
pub mod at_close; // the machines stop once Ducky has closed
pub mod at_stop; // which saved volumes a machine held when Ducky stopped it
pub mod boxes;
pub mod budget;
pub mod build;
pub mod caps;
pub mod claims; // which owner pulled which image
pub mod client;
pub mod cluster;
pub mod compose;
pub mod contracts;
pub mod control;
pub mod docker_name; // Docker Desktop's pipe name, kept from Podman's helper
pub mod engine;
pub mod exit;
pub mod fake;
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
pub mod recovery;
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

pub use boxes::*;
pub use client::*;
pub use contracts::*;
pub use engine::Machine;
pub use fake::*;
pub use recovery::*;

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

/// This module's code without its tests, for the tests that read it.
#[cfg(test)]
const SOURCE: &str = concat!(include_str!("vm/client.rs"), include_str!("vm/boxes.rs"), include_str!("vm/recovery.rs"), include_str!("vm/fake.rs"), include_str!("vm.rs"));

#[cfg(test)]
mod tests;
