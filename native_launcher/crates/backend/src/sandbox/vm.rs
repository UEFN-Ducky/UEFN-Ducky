//! Ducky's Linux VM engine: the interface (in `contracts`) plus an in-memory
//! fake for consumers and tests. No real provider is registered:
//! `production()` returns None until the wiring step, so nothing here can
//! start a VM.

pub mod caps;
pub mod contracts;
pub mod guest;
pub mod image;
pub mod logs;
pub mod paths;
pub mod networks;
pub mod rootless;
pub mod shell; // sandbox terminals in the chat's box (S6.5)

pub use contracts::*;

use std::collections::HashMap;
use std::sync::Mutex;

/// The engine Ducky uses. Inactive until the wiring step.
pub fn production() -> Option<Box<dyn Engine>> {
    None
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

    #[test]
    fn production_engine_is_inactive() {
        assert!(production().is_none());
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
