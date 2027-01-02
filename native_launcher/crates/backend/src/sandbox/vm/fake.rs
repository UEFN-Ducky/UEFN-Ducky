//! An engine that only answers, for tests.

use super::*;

/// In-memory engine with fixed responses for ready, sleeping, stale and refused.
/// Implements run, delete, inventory and state; everything else keeps the
/// Unavailable defaults.
pub struct FakeEngine {
    pub(super) inner: Mutex<FakeInner>,
}

pub(super) struct FakeInner {
    pub(super) state: EngineState,
    pub(super) resources: Vec<ResourceRef>,
    /// Answers by operation key: a repeated key replays the first answer.
    pub(super) done: HashMap<OperationKey, VmResult<JobResult>>,
    pub(super) starts: u32,
    pub(super) executions: u32,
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

pub(super) fn gate(state: &EngineState) -> VmResult<()> {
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

pub(super) fn wake(s: &mut FakeInner) {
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
