//! Ducky's Linux VM engine: the interface (in `contracts`), the real engine behind it
//! ([`Vm`] over `engine::VmEngine`) and an in-memory fake for consumers' tests.
//!
//! Reads (`production()`, [`status`]) never set up or start the machine and never make the
//! engine on a PC that never used the VM. Only [`ready`] wakes it; every time it does, the
//! Mac's own addresses are blocked again (they change with its network).

pub mod apps;
pub mod budget;
pub mod build;
pub mod caps;
pub mod cluster;
pub mod compose;
pub mod contracts;
pub mod control;
pub mod engine;
pub mod exit;
pub mod guest;
pub mod idle;
pub mod image;
pub mod kind;
pub mod limits;
pub mod linux_slice;
pub mod logs;
pub mod macos;
pub mod mcp_session;
pub mod mounts;
pub mod names;
pub mod networks;
pub mod paths;
pub mod pod_stats;
pub mod rootless;
pub mod run_image;
pub mod shell; // sandbox terminals in the chat's box (S6.5)
pub mod size;
pub mod uninstall;
pub mod upgrade;
pub mod windows;
// Not built yet, each waiting on modules sandbox/mod.rs does not declare (see WAITING below):
// stacks (agent_actions, agent_reads, volumes, walls::command), kube_play (kube_check).

/// Files under `vm/` that stay undeclared until what they import exists.
#[cfg(test)]
const WAITING: [&str; 2] = ["stacks", "kube_play"];

pub use contracts::*;

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use serde_json::{Map, Value};

use engine::{Driver, Os, VmEngine};

// ---------------------------------------------------------------- the real engine

/// The status keys each OS's machine reports about its own safety.
fn safety_keys(os: Os) -> &'static [&'static str] {
    match os {
        Os::MacOs => &["host_blocked", "host_block"],
        Os::Windows => &["drives_hidden", "host_blocked", "bridges_ready", "bridges_why"],
        Os::Linux => &[],
    }
}

/// `engine::VmEngine` behind the engine interface: state and inventory read without waking
/// it, leases are the engine's idle holds, and the machine's safety flags ride along in the
/// status. Commands, storage writes, capacity, recovery and install keep answering
/// Unavailable here: their own modules run them.
pub struct Vm {
    engine: Arc<VmEngine>,
    os: Os,
    leases: Mutex<(u64, HashMap<u64, (OwnerKey, idle::Hold)>)>,
    safety: Mutex<Map<String, Value>>,
}

impl Vm {
    pub fn new(engine: Arc<VmEngine>) -> Arc<Vm> {
        let os = engine.os();
        Arc::new(Vm { engine, os, leases: Mutex::new((0, HashMap::new())), safety: Mutex::new(Map::new()) })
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

    /// Get the machine ready (one start for every caller), then on a Mac re-apply the host
    /// block through `block_host` and keep its answer for the status.
    pub async fn ready_with<F, Fut>(self: &Arc<Self>, block_host: F) -> VmResult<()>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Value>,
    {
        let engine = Arc::clone(&self.engine);
        tokio::task::spawn_blocking(move || engine.ensure_ready())
            .await
            .map_err(|e| VmError::Refused { reason: format!("the VM start was interrupted: {e}"), fix: "Try again.".into() })??;
        if self.os == Os::MacOs {
            let answer = block_host().await;
            self.record_safety(&answer);
        }
        Ok(())
    }
}

impl Health for Vm {
    fn state(&self) -> EngineState {
        self.engine.state()
    }
}

impl Storage for Vm {
    /// Cold read: the state only, never a `podman` call that could wake the machine.
    // ponytail: no resources listed; sandbox::inventory reads container rows. Fill this when a caller needs them here.
    fn inventory(&self) -> VmResult<InventorySnapshot> {
        Ok(InventorySnapshot { state: self.engine.state(), resources: Vec::new() })
    }
}

impl Services for Vm {
    /// Keep the machine up for `owner` until the lease is released. Starts nothing.
    // ponytail: ttl is not enforced; a lease ends on release. Add an expiry sweep if a holder can vanish without releasing.
    fn acquire_lease(&self, owner: &OwnerKey, ttl: Duration) -> VmResult<Lease> {
        let mut leases = self.leases.lock().unwrap_or_else(|p| p.into_inner());
        leases.0 += 1;
        let id = leases.0;
        leases.1.insert(id, (owner.clone(), self.engine.hold()));
        Ok(Lease { owner: owner.clone(), generation: Generation(id), ttl })
    }

    /// Release one lease; others stay. A released or unknown lease is refused (stale id).
    fn release_lease(&self, lease: &Lease) -> VmResult<()> {
        let mut leases = self.leases.lock().unwrap_or_else(|p| p.into_inner());
        match leases.1.get(&lease.generation.0) {
            None => Err(VmError::NotFound { name: format!("lease {}", lease.generation.0) }),
            Some((owner, _)) if *owner != lease.owner => Err(VmError::NotOwner),
            Some(_) => {
                leases.1.remove(&lease.generation.0);
                Ok(())
            }
        }
    }
}

impl Commands for Vm {}
impl Capacity for Vm {}
impl Recovery for Vm {}
impl Installer for Vm {}

static VM: OnceLock<Arc<Vm>> = OnceLock::new();

/// This Ducky's VM; makes the engine (and its idle watch) on first use.
pub fn vm() -> &'static Arc<Vm> {
    VM.get_or_init(|| Vm::new(Arc::clone(engine::global())))
}

/// The VM when this run made its engine or an earlier run set it up; None on a PC that
/// never used the VM. Runs no program.
fn connected() -> Option<&'static Arc<Vm>> {
    VM.get().or_else(|| (engine::started().is_some() || engine::PodmanDriver::for_this_ducky().set_up_before()).then(vm))
}

/// The engine Ducky uses, for reads and leases. None until the VM is set up on this PC.
pub fn production() -> Option<Box<dyn Engine>> {
    connected().map(|vm| Box::new(Arc::clone(vm)) as Box<dyn Engine>)
}

/// Wake the machine for work. On a Mac every ready re-applies the host block.
pub async fn ready() -> VmResult<()> {
    vm().ready_with(|| macos::block_host(macos::INSTANCE)).await
}

/// Keep a machine's safety answer for the status (`windows::ensure_ready` passes its own).
pub fn record_safety(answer: &Value) {
    vm().record_safety(answer);
}

/// The VM status: `idle::health_snapshot()` plus the machine's safety flags. Reads only.
pub fn status() -> Value {
    let snapshot = idle::health_snapshot();
    match VM.get() {
        Some(vm) => vm.status_from(snapshot),
        None => snapshot,
    }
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
        let vm = Arc::new(Vm { engine, os, leases: Mutex::new((0, HashMap::new())), safety: Mutex::new(Map::new()) });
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
        let a = vm.acquire_lease(&owner(), Duration::from_secs(60)).unwrap();
        let b = vm.acquire_lease(&OwnerKey::new("chat-2", "box-2"), Duration::from_secs(60)).unwrap();
        assert_ne!(a.generation, b.generation);
        let much_later = || Instant::now() + Duration::from_secs(7200);
        vm.release_lease(&a).unwrap();
        assert!(!vm.engine().stop_if_idle(much_later()), "the second lease keeps the machine up");
        vm.release_lease(&b).unwrap();
        assert!(vm.engine().stop_if_idle(much_later()));
        assert_eq!(fake.stops.load(Ordering::SeqCst), 1);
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
        assert_eq!(shared.run(&OperationKey("x".into()), &owner(), &job()), Err(VmError::Unavailable { op: "run" }));
    }

    #[tokio::test]
    async fn the_macs_host_block_runs_on_every_ready() {
        let (vm, _fake) = running(Os::MacOs);
        let applied = Arc::new(AtomicU32::new(0));
        for _ in 0..2 {
            let applied = Arc::clone(&applied);
            let block = || async move {
                applied.fetch_add(1, Ordering::SeqCst);
                json!({"host_blocked": true, "host_block": "the gateway and 2 of the Mac's own addresses are rejected"})
            };
            assert_eq!(vm.ready_with(block).await, Ok(()));
        }
        assert_eq!(applied.load(Ordering::SeqCst), 2);
        assert_eq!(vm.status_from(json!({"state": "ready"}))["host_blocked"], true);

        // Other machines never run the Mac's block.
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
}
