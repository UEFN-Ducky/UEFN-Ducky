//! Engine contracts for Ducky's Linux VM: the frozen interface consumers code
//! against before any real engine exists. Std only, no I/O. Every operation an
//! engine has not implemented answers `VmError::Unavailable` through the trait
//! defaults, so a half-built provider can never pretend to work.

use std::fmt;
use std::time::Duration;

/// Longest a single job may ask for; longer requests are refused, not clamped.
pub const MAX_JOB_TIMEOUT: Duration = Duration::from_secs(6 * 60 * 60);

// ---------------------------------------------------------------- identity

/// Who owns a resource or lease: the chat and the sandbox inside it.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct OwnerKey {
    pub chat: String,
    pub sandbox: String,
}

impl OwnerKey {
    pub fn new(chat: impl Into<String>, sandbox: impl Into<String>) -> Self {
        Self { chat: chat.into(), sandbox: sandbox.into() }
    }
}

/// Caller-chosen id for one request. Two callers sending the same key get the
/// same answer and the work runs once.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct OperationKey(pub String);

/// Resource generation. Bumped on every change; a write naming an older
/// generation is a revision conflict.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Generation(pub u64);

// ---------------------------------------------------------------- lifecycle

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EngineState {
    /// Not installed on this PC.
    Absent,
    Starting,
    Ready,
    /// Installed and stopped to save memory; reads must not wake it.
    Sleeping,
    /// Running an image or config older than this Ducky expects.
    Stale,
    /// Cannot run here; `fix` tells the person what to do.
    Refused { reason: String, fix: String },
    Stopping,
}

// ---------------------------------------------------------------- errors

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CancelReason {
    ByCaller,
    LeaseLost,
    EngineStopping,
    Shutdown,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VmError {
    /// The engine does not implement this operation (yet).
    Unavailable { op: &'static str },
    Refused { reason: String, fix: String },
    RevisionConflict { expected: Generation, actual: Generation },
    NotOwner,
    NotFound { name: String },
    BadRequest { reason: String },
    Cancelled(CancelReason),
    TimedOut { after: Duration },
}

impl fmt::Display for VmError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            VmError::Unavailable { op } => write!(f, "VM operation not available: {op}"),
            VmError::Refused { reason, fix } => write!(f, "VM refused: {reason}. Fix: {fix}"),
            VmError::RevisionConflict { expected, actual } => {
                write!(f, "revision conflict: expected generation {}, found {}", expected.0, actual.0)
            }
            VmError::NotOwner => write!(f, "not the owner of this resource"),
            VmError::NotFound { name } => write!(f, "no such resource: {name}"),
            VmError::BadRequest { reason } => write!(f, "bad request: {reason}"),
            VmError::Cancelled(r) => write!(f, "cancelled: {r:?}"),
            VmError::TimedOut { after } => write!(f, "timed out after {after:?}"),
        }
    }
}

impl std::error::Error for VmError {}

pub type VmResult<T> = Result<T, VmError>;

// ---------------------------------------------------------------- commands

/// One job. Arguments are an array, never a shell string; the engine passes
/// them to the program unchanged.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JobSpec {
    pub program: String,
    pub args: Vec<String>,
    pub cwd: Option<String>,
    pub env: Vec<(String, String)>,
    pub timeout: Duration,
}

impl JobSpec {
    pub fn validate(&self) -> VmResult<()> {
        let bad = |reason: &str| Err(VmError::BadRequest { reason: reason.into() });
        if self.program.is_empty() {
            return bad("program is empty");
        }
        let has_nul = std::iter::once(&self.program)
            .chain(&self.args)
            .chain(self.env.iter().flat_map(|(k, v)| [k, v]))
            .any(|s| s.contains('\0'));
        if has_nul {
            return bad("NUL byte in program, argument or environment");
        }
        if self.env.iter().any(|(k, _)| k.is_empty() || k.contains('=')) {
            return bad("environment name is empty or contains '='");
        }
        if self.timeout.is_zero() || self.timeout > MAX_JOB_TIMEOUT {
            return bad("timeout must be above zero and at most 6 hours");
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JobResult {
    pub exit_code: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

// ---------------------------------------------------------------- resources

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResourceRef {
    pub owner: OwnerKey,
    pub name: String,
    pub generation: Generation,
}

/// Point-in-time view of the engine. Taking one never starts the engine.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InventorySnapshot {
    pub state: EngineState,
    pub resources: Vec<ResourceRef>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Budget {
    pub memory_mb: u64,
    pub cpus: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Lease {
    pub owner: OwnerKey,
    pub generation: Generation,
    pub ttl: Duration,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InstallStatus {
    Missing { fix: String },
    Installed { version: String },
}

// ---------------------------------------------------------------- ports
// One trait per concern so consumers depend on the slice they use. Defaults
// answer Unavailable: an engine opts in operation by operation.

/// Command routing: run a job inside the VM.
pub trait Commands {
    fn run(&self, _op: &OperationKey, _owner: &OwnerKey, _job: &JobSpec) -> VmResult<JobResult> {
        Err(VmError::Unavailable { op: "run" })
    }
    /// `run` for a look that is no use of the engine (the inventory's listing): refused by one
    /// that sleeps or is on its way there, never a reason to start it again.
    fn run_awake(&self, op: &OperationKey, owner: &OwnerKey, job: &JobSpec) -> VmResult<JobResult> {
        self.run(op, owner, job)
    }
    fn cancel(&self, _op: &OperationKey, _reason: CancelReason) -> VmResult<()> {
        Err(VmError::Unavailable { op: "cancel" })
    }
    /// Get the engine up for a job that is about to run, as `run` itself does: a sleeping one
    /// wakes, a start or stop in flight is waited for. For work that must ask the engine
    /// something before its job (is the image there?). An engine with nothing to wake is up.
    fn wake(&self) -> VmResult<()> {
        Ok(())
    }
    /// Keep the engine up while the guard lives, for work between a [`Commands::wake`] and its
    /// job that is no job of this engine (an image pull and its read-back): nothing else holds
    /// it then, and the idle stop may come in between. An engine with nothing to keep up gives
    /// nothing.
    fn hold(&self) -> Option<Box<dyn std::any::Any + Send>> {
        None
    }
    /// Which of Ducky's machines this engine runs in, for what lies beside it (its Podman client,
    /// its caps, a build of the same image under way).
    fn which(&self) -> super::Machine {
        super::Machine::Shared
    }
}

/// Health: read-only, never wakes a sleeping engine.
pub trait Health {
    fn state(&self) -> EngineState;
}

/// Storage and ownership of named resources.
pub trait Storage {
    fn inventory(&self) -> VmResult<InventorySnapshot> {
        Err(VmError::Unavailable { op: "inventory" })
    }
    fn delete(&self, _op: &OperationKey, _owner: &OwnerKey, _name: &str, _expected: Generation) -> VmResult<()> {
        Err(VmError::Unavailable { op: "delete" })
    }
}

/// Capacity: the budget this engine holds to.
pub trait Capacity {
    fn budget(&self) -> VmResult<Budget> {
        Err(VmError::Unavailable { op: "budget" })
    }
}

/// Service lifecycle and leases that keep the engine awake for an owner.
pub trait Services {
    fn acquire_lease(&self, _owner: &OwnerKey, _ttl: Duration) -> VmResult<Lease> {
        Err(VmError::Unavailable { op: "acquire_lease" })
    }
    fn release_lease(&self, _lease: &Lease) -> VmResult<()> {
        Err(VmError::Unavailable { op: "release_lease" })
    }
}

/// Recovery after a crash or a stale engine.
pub trait Recovery {
    fn recover(&self, _op: &OperationKey) -> VmResult<EngineState> {
        Err(VmError::Unavailable { op: "recover" })
    }
}

/// Installing the engine on this PC.
pub trait Installer {
    fn install_status(&self) -> VmResult<InstallStatus> {
        Err(VmError::Unavailable { op: "install_status" })
    }
    fn install(&self, _op: &OperationKey) -> VmResult<InstallStatus> {
        Err(VmError::Unavailable { op: "install" })
    }
}

// A shared engine (`Arc<T>`) is an engine too, so one instance can be handed out as
// `Box<dyn Engine>` many times.
impl<T: Commands + ?Sized> Commands for std::sync::Arc<T> {
    fn run(&self, op: &OperationKey, owner: &OwnerKey, job: &JobSpec) -> VmResult<JobResult> {
        (**self).run(op, owner, job)
    }
    fn run_awake(&self, op: &OperationKey, owner: &OwnerKey, job: &JobSpec) -> VmResult<JobResult> {
        (**self).run_awake(op, owner, job)
    }
    fn cancel(&self, op: &OperationKey, reason: CancelReason) -> VmResult<()> {
        (**self).cancel(op, reason)
    }
    fn wake(&self) -> VmResult<()> {
        (**self).wake()
    }
    fn hold(&self) -> Option<Box<dyn std::any::Any + Send>> {
        (**self).hold()
    }
    fn which(&self) -> super::Machine {
        (**self).which()
    }
}
impl<T: Health + ?Sized> Health for std::sync::Arc<T> {
    fn state(&self) -> EngineState {
        (**self).state()
    }
}
impl<T: Storage + ?Sized> Storage for std::sync::Arc<T> {
    fn inventory(&self) -> VmResult<InventorySnapshot> {
        (**self).inventory()
    }
    fn delete(&self, op: &OperationKey, owner: &OwnerKey, name: &str, expected: Generation) -> VmResult<()> {
        (**self).delete(op, owner, name, expected)
    }
}
impl<T: Capacity + ?Sized> Capacity for std::sync::Arc<T> {
    fn budget(&self) -> VmResult<Budget> {
        (**self).budget()
    }
}
impl<T: Services + ?Sized> Services for std::sync::Arc<T> {
    fn acquire_lease(&self, owner: &OwnerKey, ttl: Duration) -> VmResult<Lease> {
        (**self).acquire_lease(owner, ttl)
    }
    fn release_lease(&self, lease: &Lease) -> VmResult<()> {
        (**self).release_lease(lease)
    }
}
impl<T: Recovery + ?Sized> Recovery for std::sync::Arc<T> {
    fn recover(&self, op: &OperationKey) -> VmResult<EngineState> {
        (**self).recover(op)
    }
}
impl<T: Installer + ?Sized> Installer for std::sync::Arc<T> {
    fn install_status(&self) -> VmResult<InstallStatus> {
        (**self).install_status()
    }
    fn install(&self, op: &OperationKey) -> VmResult<InstallStatus> {
        (**self).install(op)
    }
}

/// The whole engine. Providers implement the slices above.
pub trait Engine: Commands + Health + Storage + Capacity + Services + Recovery + Installer + Send + Sync {}

impl<T> Engine for T where T: Commands + Health + Storage + Capacity + Services + Recovery + Installer + Send + Sync {}
