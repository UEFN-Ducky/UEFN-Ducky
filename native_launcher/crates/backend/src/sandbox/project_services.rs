//! The app's one sandbox job service (S6.18 wiring). The tab, the agent tools and
//! [`super::project_lifecycle`] start every change through [`operations`], so a retry after a
//! lost reply gets the first job and the journal has one writer.
//!
//! Opened on first use with the VM's engine, a [`FileJournal`] in Ducky's app data and
//! `max_heavy` from the containers budget ([`set_containers_budget`] at app start; automatic
//! otherwise). A journal that can't be opened refuses every job instead of running unjournaled.
//!
//! [`submit`] is the one path for a change to a chat's services (build, pull, transfer, up,
//! down, update, cluster start): checked name, Compose / Kubernetes validators, a fresh
//! registry grant, the cluster gate and a generation recheck, then one journaled job. A
//! failed update or build falls back to the last good image. Pinned digests and grants never
//! reach the answer. [`PodmanInspect`] is the read-only `inspect::Engine` over the VM's Podman.

#![allow(clippy::disallowed_methods)] // sync code only (no async fn here): async callers wrap it in spawn_blocking

use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, ChildStdout, Command, Stdio};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};
use std::time::Duration;

use regex::Regex;
use serde_json::{json, Map, Value};

use super::builds::{reached_outside, CheckedFile};
use super::inspect::{self, Node, NodeKind, RawProcess, Ticket};
use super::kube_check::check_kube;
use super::net_rules::{self, BuildNetwork};
use super::operations::{Action, FileJournal, Job, JobState, Journal, MemJournal, Operations, Request};
use super::settings::Budget as Row;
use super::stack_check::{check_with, Ctx};
use super::inventory;
use super::registry;
use super::runtimes::Target;
use super::tools::agent_reads::{self, Feed};
use super::tools::{agent_actions, InventoryFeed};
use super::vm::build::{contexts, Options, Recording};
use super::vm::{budget, cluster, engine, CancelReason, Engine, EngineState, Generation, Health, JobSpec, OperationKey, OwnerKey, VmError, VmResult};

static OPS: OnceLock<Arc<Operations>> = OnceLock::new();
static CONTAINERS: OnceLock<Row> = OnceLock::new();

/// The job journal. Outside every chat's sandbox folder, so a clear or prune never drops it.
pub fn journal_path() -> PathBuf {
    crate::app_data_dir().join("sandbox-operations.jsonl")
}

/// Heavy job slots: the containers budget's cores (automatic: half the PC's threads, at least 2).
pub fn max_heavy(row: Row) -> usize {
    budget::budget(row, 0, budget::pc_threads()).budget.cpus.max(1) as usize
}

/// App start, once settings are loaded: the containers row [`operations`] opens with.
// ponytail: the slot count is fixed for the run; a budget change applies after a restart.
pub fn set_containers_budget(row: Row) {
    let _ = CONTAINERS.set(row);
}

/// The one [`Operations`] for the whole app. The agent tools get the same one.
pub fn operations() -> &'static Operations {
    install(|| {
        let row = CONTAINERS.get().copied().unwrap_or(Row { memory_gb: 0.0, cores: 0 });
        // The VM, never the bare engine: only the VM runs jobs (`podman`, `service …`,
        // `cluster-start`); the engine's own `run` answers "VM operation not available: run".
        // Each job goes to the machine of its owner's chat.
        let engine: Arc<dyn Engine> = Arc::new(super::vm::ByOwner);
        let journal: Arc<dyn Journal> = match FileJournal::new(journal_path()) {
            Ok(journal) => Arc::new(journal),
            Err(e) => {
                eprintln!("[sandbox] job journal {} unavailable ({e}); sandbox changes are refused", journal_path().display());
                let refuse = MemJournal::default();
                refuse.set_full(true);
                Arc::new(refuse)
            }
        };
        Operations::open(engine, journal, max_heavy(row))
    })
}

fn install(make: impl FnOnce() -> Operations) -> &'static Operations {
    OPS.get_or_init(|| {
        let ops = Arc::new(make());
        agent_actions::connect_operations(Arc::clone(&ops));
        ops
    })
}

// ---------------------------------------------------------------- service changes

const JOB_TIMEOUT: Duration = Duration::from_secs(3600);
static NAME: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[a-z0-9][a-z0-9_.-]{0,62}$").expect("name"));
static DIGEST: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"sha256:[0-9a-f]{12,64}").expect("digest"));

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verb {
    Build,
    Pull,
    Transfer,
    Up,
    /// Stops the service's container and keeps it (compose `stop`); [`Verb::Down`] removes it.
    Stop,
    Down,
    Update,
    Restart,
    ClusterStart,
}

impl Verb {
    pub fn word(self) -> &'static str {
        match self {
            Verb::Build => "build",
            Verb::Pull => "pull",
            Verb::Transfer => "transfer",
            Verb::Up => "up",
            Verb::Stop => "stop",
            Verb::Down => "down",
            Verb::Update => "update",
            Verb::Restart => "restart",
            Verb::ClusterStart => "cluster-start",
        }
    }
    fn heavy(self) -> bool {
        matches!(self, Verb::Build | Verb::Pull | Verb::Transfer | Verb::ClusterStart)
    }
}

/// The project files a change carries, checked before any job starts.
#[derive(Clone, Debug)]
pub enum Input {
    None,
    /// A resolved compose model, the sandbox folder its paths stay in and the shared networks
    /// its chat joined. `source` is the model as resolved from the files, with what a checked
    /// copy no longer has (its links to AI models); Null when `model` is that itself. `file` is
    /// the first compose file from the sandbox folder on, "" when there is none.
    Compose { model: Value, root: PathBuf, joined: Vec<String>, source: Value, file: String },
    Kube { yaml: String, dir: PathBuf },
}

/// One change to a chat's service, from a tab click or an agent tool.
#[derive(Clone, Debug)]
pub struct Change {
    /// The caller's request id: the same id is the same job, however often it is sent.
    pub request: String,
    pub owner: OwnerKey,
    pub resource: String,
    /// The generation the caller previewed (0: it does not exist yet).
    pub seen: Generation,
    pub verb: Verb,
    /// Checked engine arguments; never secrets.
    pub args: Vec<String>,
    pub input: Input,
    /// A registry grant id for a private pull; handed to the job in its environment only.
    pub grant: Option<String>,
    /// The image to go back to when an update or build fails.
    pub last_good: Option<String>,
    pub temps: Vec<String>,
}

impl Change {
    fn key(&self) -> OperationKey {
        OperationKey(format!("{}/{}/{}/{}@{}", self.verb.word(), self.request, self.owner.sandbox, self.resource, self.seen.0))
    }
}

/// What a change is checked against right before it starts.
pub trait Checks {
    /// The resource's generation now (0: absent), from the inventory; never wakes the engine.
    fn generation(&self, owner: &OwnerKey, resource: &str) -> Result<Generation, String>;
    /// The grant is still valid for this owner.
    fn grant(&self, owner: &OwnerKey, grant: &str) -> bool;
    /// A cluster may start now; Err is the refusal with its fix.
    fn cluster(&self) -> Result<(), String>;
    /// `image` (`ducky-<short>/<tag>`) is a build this chat made, as `sandbox_run` counts it
    /// (`containers::run_name`). None counts until asked.
    fn built(&self, _owner: &OwnerKey, _image: &str) -> bool {
        false
    }
}

/// Check `change` and run it as one journaled job (plus the last-good fallback when it
/// fails). A retry of the same request answers the first jobs without checking again.
///
/// Callers (the Sandbox tab and the agent tools alike) pass [`operations()`] and [`checks()`]:
/// `submit(operations(), checks(), change)`. Tests pass their own.
pub fn submit(ops: &Operations, checks: &dyn Checks, change: Change) -> Result<Value, String> {
    let key = change.key();
    let fallback_key = OperationKey(format!("{}#last-good", key.0));
    let grant = change.grant.as_deref();
    let jobs = ops.list(&change.owner.chat);
    if let Some(first) = jobs.iter().find(|j| j.key == key) {
        return Ok(answer(first, jobs.iter().find(|j| j.key == fallback_key), grant));
    }

    if !NAME.is_match(&change.resource) {
        return Err(format!("{:?} is not a service name (lowercase letters, digits, . _ -)", change.resource));
    }
    own_images(&change, checks)?;
    let payload = match &change.input {
        Input::None => None,
        Input::Compose { model, root, joined, source, file } => Some(compose_payload(model, root, joined, &change.owner, source, file)?),
        Input::Kube { yaml, dir } => Some(check_kube(yaml, dir, &change.owner)?),
    };
    if let Some(g) = grant {
        if !checks.grant(&change.owner, g) {
            return Err("the registry sign-in for this pull expired or was withdrawn; sign in again".into());
        }
    }
    if change.verb == Verb::ClusterStart {
        checks.cluster()?;
    }
    let now = checks.generation(&change.owner, &change.resource)?;
    if now != change.seen {
        return Err(format!("{} changed since the preview (generation {} → {}); preview again", change.resource, change.seen.0, now.0));
    }

    // The stack ledger, as `stack_up` keeps it: the agent's clear and the tab's project actions
    // find the project (the page's apply wrote none, so a clear removed nothing).
    if let (false, Input::Compose { file, .. }, Some(payload)) = (cfg!(test), &change.input, &payload) {
        record_stack(&change.owner, payload, file)?;
    }
    let mut args = vec![change.verb.word().to_string(), change.resource.clone()];
    args.extend(change.args.iter().cloned());
    args.extend(payload);
    let env = grant.map(|g| vec![("DUCKY_REGISTRY_GRANT".to_string(), g.to_string())]).unwrap_or_default();
    let request = |key: OperationKey, args: Vec<String>, heavy: bool| Request {
        key,
        owner: change.owner.clone(),
        resource: change.resource.clone(),
        generation: change.seen,
        action: Action::Run(JobSpec { program: "service".into(), args, cwd: None, env: env.clone(), timeout: JOB_TIMEOUT }),
        heavy,
        temps: change.temps.clone(),
    };
    let first = ops.start(request(key, args, change.verb.heavy())).map_err(|e| e.to_string())?;

    let fallback = match (&first.state, &change.last_good) {
        (JobState::Failed(_), Some(image)) if matches!(change.verb, Verb::Update | Verb::Build) => {
            let args = vec!["up".into(), change.resource.clone(), "--image".into(), image.clone()];
            Some(ops.start(request(fallback_key, args, false)).map_err(|e| e.to_string())?)
        }
        _ => None,
    };
    Ok(answer(&first, fallback.as_ref(), grant))
}

/// Another chat's built image (`ducky-<chat>/<tag>`) is refused as a single `sandbox_run`
/// refuses it (`names::qualify`): a stack could otherwise run what another chat built. This
/// chat's own images and public ones pass unchanged: the files run as they were written.
fn own_images(change: &Change, checks: &dyn Checks) -> Result<(), String> {
    use super::vm::names;
    let built = |name: &str| checks.built(&change.owner, name);
    match &change.input {
        Input::None => Ok(()),
        Input::Compose { model, .. } => {
            for service in model.get("services").and_then(Value::as_object).into_iter().flatten().map(|(_, s)| s) {
                // A `build:` service runs this chat's own build (`compose_payload` names it).
                if service.get("build").is_some_and(Value::is_object) {
                    continue;
                }
                let Some(image) = service.get("image").and_then(Value::as_str).filter(|i| !i.is_empty() && !i.contains("${")) else { continue };
                names::qualify(&change.owner, image, built)?;
            }
            Ok(())
        }
        Input::Kube { yaml, .. } => names::qualify_images(yaml, &change.owner, built).map(drop),
    }
}

/// The checked compose copy a job carries, made Ducky's as `stack_up` makes its own: every
/// service carries its chat (`stacks::attach_owner`), so the tab lists its rows under that
/// chat and a clear finds them; a `build:` service is named [`build_image`], which
/// [`jobs_held`] builds before `up` (compose's own default name was never built).
///
/// `stacks::ready_model` then gives it what `stack_up` gives a stack: caps, the project's
/// network rule, its devices and synced folders. An error starts nothing.
fn compose_payload(model: &Value, root: &Path, joined: &[String], owner: &OwnerKey, source: &Value, file: &str) -> Result<String, String> {
    if cfg!(test) {
        // No VM and no person's settings in a unit test.
        return payload_with(model, root, joined, owner, |_, checked| Ok(checked.clone()));
    }
    payload_with(model, root, joined, owner, |given, checked| {
        use super::vm::Commands as _;
        // While the machine sleeps no caps level is decided: the services would come up without caps.
        let machine = super::vm::machine_of(&owner.chat);
        super::vm::vm_of(&machine).wake().map_err(|error| error.to_string())?;
        let cap_mb = super::resource_control::budgets().containers.memory_mb;
        let file = root.join(if file.is_empty() { "compose.yaml" } else { file });
        super::vm::stacks::ready_model(&owner.chat, &owner.sandbox, &file, &with_model_links(given, source), checked, super::vm::caps_level(&machine), cap_mb).map(|(ready, _)| ready)
    })
}

/// `given` with the links to AI models that `source` (the files as resolved) has: the check took
/// them out of the copy the page keeps, and a start needs them.
fn with_model_links(given: &Value, source: &Value) -> Value {
    let mut given = given.clone();
    let Some(models) = source.get("models").filter(|models| models.is_object()) else { return given };
    given["models"] = models.clone();
    for (name, service) in source.get("services").and_then(Value::as_object).into_iter().flatten() {
        let linked = given.get_mut("services").and_then(|all| all.get_mut(name)).filter(|own| own.is_object());
        if let (Some(links), Some(own)) = (service.get("models"), linked) {
            own["models"] = links.clone();
        }
    }
    given
}

/// The engine names of `chat`'s own volumes: what a file may use as `external`. A unit test
/// never reads this install's.
fn own_volumes(chat: &str) -> Vec<String> {
    if cfg!(test) {
        return Vec::new();
    }
    super::containers::live_volumes().map(|all| all.list(chat).into_iter().map(|v| v.engine).collect()).unwrap_or_default()
}

/// The page's model is its preview's checked copy, whose binds and files are the machine's
/// paths already (`/ducky/data/…` on Windows): as this PC names them again, so the check and
/// the synced folders see where they are. Checked after this, so it opens no other folder.
fn on_this_pc(model: &Value) -> Value {
    use super::vm::paths::MACHINE_ROOT;
    let mut model = model.clone();
    if !cfg!(windows) {
        return model; // the same path in the machine
    }
    let root = super::paths::root();
    let back = |path: Option<&mut Value>| {
        let Some(path) = path else { return };
        let below = path.as_str().and_then(|p| p.strip_prefix(MACHINE_ROOT)).filter(|rest| rest.is_empty() || rest.starts_with('/')).map(|rest| root.join(rest.trim_start_matches('/')));
        if let Some(below) = below {
            *path = json!(below.to_string_lossy());
        }
    };
    for service in model.get_mut("services").and_then(Value::as_object_mut).into_iter().flat_map(|all| all.values_mut()) {
        for volume in service.get_mut("volumes").and_then(Value::as_array_mut).into_iter().flatten().filter(|volume| volume["type"] == "bind") {
            back(volume.get_mut("source"));
        }
    }
    for top in ["secrets", "configs"] {
        for item in model.get_mut(top).and_then(Value::as_object_mut).into_iter().flat_map(|all| all.values_mut()) {
            back(item.get_mut("file"));
        }
    }
    model
}

/// [`compose_payload`] with `ready` (given, checked) in the place of `stacks::ready_model`.
fn payload_with(model: &Value, root: &Path, joined: &[String], owner: &OwnerKey, ready: impl FnOnce(&Value, &Value) -> Result<Value, String>) -> Result<String, String> {
    let given = on_this_pc(model);
    let volumes = own_volumes(&owner.chat);
    let (mut checked, _) = check_with(&given, &Ctx { root, joined, volumes: &volumes })?;
    // As `stack_up`: the chat's shared networks reach every service.
    super::vm::stacks::attach_networks(&mut checked, joined);
    super::vm::stacks::attach_owner(&mut checked, &owner.chat);
    for (name, service) in checked.get_mut("services").and_then(Value::as_object_mut).into_iter().flatten() {
        if service.get("build").is_some_and(Value::is_object) {
            service["image"] = json!(build_image(owner, name));
        }
        // As `stack_up`: compose fetches nothing itself, past the registry rules.
        service["pull_policy"] = json!("never");
    }
    Ok(ready(&given, &checked)?.to_string())
}

/// Where a compose service's build lands: the chat's own image name (`vm::build::image_name`),
/// in Podman's local store, so `up --pull never` finds it.
fn build_image(owner: &OwnerKey, service: &str) -> String {
    format!("localhost/{}", super::vm::build::image_name(owner, service))
}

/// The owner's compose project in the stack ledger (`stacks::Stacks::record_up`), with the
/// `file` it came from: its jobs and the services of an inactive profile are read there.
fn record_stack(owner: &OwnerKey, payload: &str, file: &str) -> Result<(), String> {
    use super::vm::stacks::{production, project_name, Stack};
    let model: Value = serde_json::from_str(payload).map_err(|error| format!("the checked compose copy is not JSON: {error}"))?;
    let stacks = production()?;
    let services = model.get("services").and_then(Value::as_object).map(|s| s.keys().cloned().collect()).unwrap_or_default();
    let stack = Stack { chat: owner.chat.clone(), name: owner.sandbox.clone(), project: project_name(&owner.chat, &owner.sandbox), digest: stacks.store_checked(&model)?, file: file.into(), services };
    stacks.record_up(stack)
}

/// `work` on its own thread: its answer when it ends within `wait`, else `pending()` (the work
/// goes on).
pub fn within(wait: Duration, work: impl FnOnce() -> Value + Send + 'static, pending: impl FnOnce() -> Value) -> Value {
    let (sent, got) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = sent.send(work());
    });
    got.recv_timeout(wait).unwrap_or_else(|_| pending())
}

/// The jobs `chat`'s requests `{token}/<service>` started so far, as [`submit`] answers each.
pub fn started(ops: &Operations, chat: &str, token: &str) -> Vec<Value> {
    if token.is_empty() {
        return Vec::new();
    }
    let mark = format!("/{token}/");
    ops.list(chat).iter().filter(|j| j.key.0.contains(&mark) && !j.key.0.ends_with("#last-good")).map(|j| answer(j, None, None)).collect()
}

fn answer(first: &Job, fallback: Option<&Job>, grant: Option<&str>) -> Value {
    json!({"job": job_json(first, grant), "fallback": fallback.map(|j| job_json(j, grant))})
}

/// A job for the tab or a tool: digests and the grant redacted out of every text.
pub fn job_json(job: &Job, grant: Option<&str>) -> Value {
    let clean = |s: &str| {
        let s = DIGEST.replace_all(s, "sha256:[pinned]").into_owned();
        match grant.filter(|g| !g.is_empty()) {
            Some(g) => s.replace(g, "[grant]"),
            None => s,
        }
    };
    let (state, detail) = match &job.state {
        JobState::Queued => ("queued", String::new()),
        JobState::Running => ("running", String::new()),
        JobState::Succeeded => ("succeeded", String::new()),
        JobState::Failed(d) => ("failed", clean(d)),
        JobState::Cancelled => ("cancelled", String::new()),
        JobState::Interrupted => ("interrupted", String::new()),
        JobState::Uncertain(d) => ("uncertain", clean(d)),
    };
    json!({
        "id": job.id, "resource": job.resource, "state": state, "detail": detail,
        "progress": job.progress.iter().map(|l| clean(l)).collect::<Vec<_>>(),
        "exit_code": job.outcome.as_ref().map(|o| o.exit_code),
        "stdout": job.outcome.as_ref().map(|o| clean(&o.stdout)),
        "stderr": job.outcome.as_ref().map(|o| clean(&o.stderr)),
    })
}

// ---------------------------------------------------------------- production checks

static CLUSTERS: Mutex<Row> = Mutex::new(Row { memory_gb: 0.0, cores: 0 });

/// At start-up and after each save: the clusters row [`checks`] holds a cluster start to.
/// Replaced each time, so a lowered budget counts from the save, not the next start.
pub fn set_clusters_budget(row: Row) {
    *CLUSTERS.lock().unwrap_or_else(|p| p.into_inner()) = row;
}

fn clusters_budget() -> Row {
    *CLUSTERS.lock().unwrap_or_else(|p| p.into_inner())
}

type FeedSource = Box<dyn Fn() -> Option<Arc<dyn Feed>> + Send + Sync>;
type GrantStore = Box<dyn Fn(&OwnerKey, &str) -> bool + Send + Sync>;

/// [`Checks`] over what is on main. Every read is cached or local: nothing probes or wakes
/// the engine. A source that is missing fails closed.
pub struct ProdChecks {
    /// The reads' feed: a connected feed, else the shared inventory's cached rows.
    feed: FeedSource,
    /// None: no grant store to ask, so every grant is refused. A store that can't be read
    /// answers false (`Registry::has_grant`).
    grants: Option<GrantStore>,
    facts: Box<dyn Fn() -> cluster::Facts + Send + Sync>,
}

impl Checks for ProdChecks {
    fn generation(&self, owner: &OwnerKey, resource: &str) -> Result<Generation, String> {
        let Some(feed) = (self.feed)() else { return Ok(Generation(0)) };
        let found = feed.resources().into_iter().find(|r| {
            r.owner_chat == owner.chat && r.name == resource && (r.project.is_empty() || r.project == owner.sandbox)
        });
        Ok(Generation(found.map_or(0, |r| r.generation)))
    }

    fn grant(&self, owner: &OwnerKey, grant: &str) -> bool {
        self.grants.as_ref().is_some_and(|known| known(owner, grant))
    }

    fn cluster(&self) -> Result<(), String> {
        let facts = (self.facts)();
        if let Some(why) = cluster::refusal(&facts) {
            return Err(why);
        }
        let need = budget::cluster_budget(clusters_budget()).budget.memory_mb;
        let pc_mb = facts.memory_bytes / (1024 * 1024);
        if pc_mb != 0 && need >= pc_mb {
            return Err(format!("the clusters budget ({need} MB) doesn't fit in this PC's {pc_mb} MB; lower it in Settings → Sandbox"));
        }
        Ok(())
    }

    /// A succeeded build of that target in the chat's history, or its `-rollback` (the
    /// `previous_image` a rebuild answers): the rule `containers::run_name` runs by.
    fn built(&self, owner: &OwnerKey, image: &str) -> bool {
        super::builds::history(&owner.chat).records.iter().any(|r| r.result == "succeeded" && (r.target == image || super::vm::build::rollback_name(&r.target) == image))
    }
}

/// What a cluster start can be judged on without I/O: target and memory. WSL's version and
/// readiness are async; `ClusterMachine::start_cluster` checks them itself before creating.
fn local_facts() -> cluster::Facts {
    cluster::Facts { target: Target::current(), memory_bytes: crate::proc::memory().0, wsl_reason: None, wsl_version: Some(cluster::MIN_WSL_ROOTFUL) }
}

/// The one [`Checks`] the tab and the agent tools pass to [`submit`].
pub fn checks() -> &'static dyn Checks {
    static CHECKS: OnceLock<ProdChecks> = OnceLock::new();
    CHECKS.get_or_init(|| ProdChecks {
        feed: Box::new(|| agent_reads::feed().or_else(|| inventory::shared().map(|inv| Arc::new(InventoryFeed(inv)) as Arc<dyn Feed>))),
        grants: Some(Box::new(|owner, grant| registry::shared().has_grant(owner, grant))),
        facts: Box::new(local_facts),
    })
}

// ---------------------------------------------------------------- service jobs → podman

/// One `service` job (from [`submit`] or `agent_actions`) as the `podman` jobs that do it, in
/// order. Apart from a build's record (below) it changes nothing. Every compose call is pinned to the owner's project
/// (`stacks::project_name(chat, sandbox)`), so another chat's same-named service is never
/// reached. The checked compose payload goes where `stacks` keeps it (its checked copy,
/// `-f <root>/checked/<sha256>.json`; the caller stores it with `Stacks::store_checked`
/// first). The job's environment (`DUCKY_REGISTRY_GRANT`) is carried as is and never becomes
/// an argument. Like `stacks`, nothing builds or pulls implicitly and `down` never takes `-v`.
///
/// `create`/`rebuild <svc> --image <ref>` become `containers::service_steps` (which resolves
/// the image to its digest first), each step with this job's cwd, env and timeout.
///
/// A build (`build`, `create`/`rebuild --files`) is recorded like `vm::build::build`: an
/// image intent is reserved in the resources index as the steps are made (the VM's job
/// runner calls this right before it runs them), and the build carries the record's token
/// as its label and its reserved name as a second tag, next to the service's own tag. The
/// steps are plain podman, so nothing confirms here: the Storage disk confirms the image
/// when it lists it (`vm::build::confirm_reported`). A build that fails leaves the intent,
/// never a Ready record.
pub fn service_jobs(job: &JobSpec, owner: &OwnerKey) -> Result<Vec<JobSpec>, String> {
    // A unit test never writes this install's index; `jobs_recorded` takes a test's own.
    let recording = (!cfg!(test)).then(|| Recording::of(&super::vm::machine_of(&owner.chat)));
    let ledgered;
    let job = if cfg!(test) { job } else {
        ledgered = with_ledger_copy(job, owner);
        &ledgered
    };
    let mut held = Held::default();
    if !cfg!(test) {
        store_payload(job)?;
        if let [verb, svc, rest @ ..] = job.args.as_slice() {
            let copy = rest.last().filter(|a| a.starts_with('{'));
            same_walls(owner, verb, svc, copy)?;
            if copy.is_none() && matches!(verb.as_str(), "recover" | "start" | "restart") {
                if let Some(steps) = off_the_open_network(job, owner, verb, svc)? {
                    return Ok(steps);
                }
            }
            if verb == "up" || verb == "update" || (verb == "build" && copy.is_some()) {
                // `up --pull never` never fetches (and brings the service's dependencies up
                // too): every image the project runs is pulled first, as `stack_up` pulls them.
                pull_images(owner, &run_images(rest.last()))?;
                held = ready_builds(rest.last(), owner, svc)?;
            }
            // A build of the job's own folder. No rule: as before, its files are not even read.
            let from_files = (verb == "build" && copy.is_none()) || (matches!(verb.as_str(), "create" | "rebuild") && rest.first().is_some_and(|a| a == "--files"));
            if let Some(folder) = job.cwd.as_deref().filter(|_| from_files) {
                if !net_rules::rules_for(&owner.chat)?.is_open() {
                    let file = super::build_checks::default_dockerfile(Path::new(folder));
                    held = hold_build(owner, None, &dockerfile_text(&file)?, None)?.0;
                }
                held.marker = Some(next_marker(owner));
            }
        }
    }
    jobs_held(job, owner, &super::containers::service_steps, recording.as_ref(), &held)
}

/// The verbs that act on a compose project's service through its compose copy.
const PROJECT_VERBS: [&str; 8] = ["up", "update", "build", "recover", "start", "stop", "restart", "down"];

/// Before a verb that starts something: with a network rule its gate is up, and what starts was
/// made behind it. The ledger's copy or a container may be older than the rule and would start
/// open. Without a rule nothing is asked.
fn same_walls(owner: &OwnerKey, verb: &str, svc: &str, copy: Option<&String>) -> Result<(), String> {
    match (verb, copy) {
        ("up" | "update" | "build" | "recover" | "start" | "restart", Some(copy)) => {
            if behind_gate(copy, &net_rules::flags(&owner.chat, &owner.sandbox)?) {
                return Ok(());
            }
            Err(format!("The project '{}' came up before this chat got its network rule. Start it again from its compose file; nothing was started.", owner.sandbox))
        }
        ("recover" | "start" | "restart", None) => net_rules::before_start(&owner.chat, &own_container(owner, svc)),
        _ => Ok(()),
    }
}

/// A lone container from before the home network was closed to containers never starts as it is:
/// it is made again on the closed network and started, as the tab's Start does
/// (`containers::start_live`), or refused with the reason. None: it is on no open network, and
/// the usual step starts it. Else the one step left, which finds it running.
fn off_the_open_network(job: &JobSpec, owner: &OwnerKey, verb: &str, svc: &str) -> Result<Option<Vec<JobSpec>>, String> {
    let vm = super::vm::vm_of(&super::vm::machine_of(&owner.chat));
    let engine: &dyn Engine = &*vm;
    engine.wake().map_err(|error| error.to_string())?;
    let container = own_container(owner, svc);
    if !super::containers::on_open_network(engine, &owner.chat, &container)? {
        return Ok(None);
    }
    let done = if verb == "restart" { super::containers::restart_live(&owner.chat, &container) } else { super::containers::start_live(&owner.chat, &container) };
    if done["ok"] != true {
        return Err(done["error"].as_str().unwrap_or("It was not started.").to_string());
    }
    let now = super::containers::container_now(&owner.chat, &container);
    Ok(Some(vec![JobSpec { program: "podman".into(), args: vec!["start".into(), now], cwd: job.cwd.clone(), env: Vec::new(), timeout: job.timeout }]))
}

/// Whether the checked copy names the network the rule's `flags` do; no such flag is no rule.
fn behind_gate(copy: &str, flags: &[String]) -> bool {
    let Some(at) = flags.iter().position(|flag| flag == "--network") else { return true };
    let model: Value = serde_json::from_str(copy).unwrap_or_default();
    flags.get(at + 1).is_some_and(|gate| model["networks"].get(gate.as_str()).is_some())
}

/// Pulls the ones of `images` the VM lacks, by the rules of a single run (`run_image::RULES`):
/// allowed images, and a registry the project may reach. The engine pulls, not a container, so
/// the gate alone would not hold it.
pub(crate) fn pull_images(owner: &OwnerKey, images: &[String]) -> Result<(), String> {
    use super::vm::run_image::{image_ok, ready_image, RULES};
    use super::vm::Commands as _;
    super::vm::vm_of(&super::vm::machine_of(&owner.chat)).wake().map_err(|error| error.to_string())?;
    let built = super::builds::history(&owner.chat);
    for image in images {
        image_ok(image)?;
        let full = super::containers::run_name(owner, image, &built)?;
        ready_image(registry::shared(), &RULES, owner, &owner.sandbox, &full, super::builds::BASE_PULL_TIMEOUT).map_err(|why| format!("{image} can't be used: {why}"))?;
    }
    Ok(())
}

/// The rules for a pull the engine does as a step of a job, asked before it: the image is on the
/// project's list, and its registry may be reached.
fn may_pull(rules: &super::vm::run_image::Rules, owner: &OwnerKey, image: &str) -> Result<(), String> {
    (rules.listed)(&owner.chat, image)?;
    let r = registry::Reference::parse(image);
    if r.is_local() { Ok(()) } else { (rules.may_reach)(&owner.chat, &owner.sandbox, &r.registry) }
}

/// A Compose page button on a project's service carries no compose copy: the stack ledger's
/// (the apply wrote it) is added, so compose acts on that project and not on a lone
/// container of the same name.
fn with_ledger_copy(job: &JobSpec, owner: &OwnerKey) -> JobSpec {
    let mut job = job.clone();
    let (verb, svc) = match job.args.as_slice() {
        [verb, svc, rest @ ..] if PROJECT_VERBS.contains(&verb.as_str()) && !rest.last().is_some_and(|a| a.starts_with('{')) => (verb.clone(), svc.clone()),
        _ => return job,
    };
    let Ok(stacks) = super::vm::stacks::production() else { return job };
    let Some(stack) = stacks.mine(&owner.chat).into_iter().find(|s| s.name == owner.sandbox && s.services.contains(&svc)) else { return job };
    match stacks.read_checked(&stack.digest) {
        Ok(text) => job.args.push(text),
        Err(why) => eprintln!("[sandbox] {verb} {svc}: the project's compose copy is gone ({why}); acting on the container alone"),
    }
    job
}

/// The images the checked copy `payload` runs, once each; a `build:` service's own image is
/// built, never pulled.
fn run_images(payload: Option<&String>) -> Vec<String> {
    let model: Value = payload.and_then(|p| serde_json::from_str(p).ok()).unwrap_or_default();
    let mut out: Vec<String> = Vec::new();
    for service in model["services"].as_object().into_iter().flat_map(|s| s.values()).filter(|s| s.get("build").is_none()) {
        if let Some(image) = service["image"].as_str().filter(|i| !i.is_empty() && !out.iter().any(|seen| seen == i)) {
            out.push(image.to_string());
        }
    }
    out
}

/// A `build:` service of the checked copy, as its build step needs it.
struct ServiceBuild {
    image: String,
    context: PathBuf,
    dockerfile: Option<PathBuf>,
    /// The Dockerfile's text when the compose file holds it itself.
    inline: Option<String>,
    /// `--target=` and `--build-arg=` flags, one word each.
    flags: Vec<String>,
    no_cache: bool,
    /// Every other key of its `build` part, as `sandbox_image_build` takes them.
    options: Options,
}

/// A `build` part's keys beyond context, Dockerfile, target and arguments, in the shapes
/// `stack_check::build_keys` leaves them in.
fn build_options(build: &Map<String, Value>) -> Options {
    let word = |value: &Value| value.as_str().map_or_else(|| if value.is_null() { String::new() } else { value.to_string() }, String::from);
    let list = |value: Option<&Value>| -> Vec<String> {
        match value {
            Some(Value::Array(all)) => all.iter().map(word).collect(),
            Some(Value::String(one)) => vec![one.clone()],
            _ => Vec::new(),
        }
    };
    let pairs = |key: &str| -> BTreeMap<String, String> {
        match build.get(key) {
            Some(Value::Object(map)) => map.iter().map(|(name, value)| (name.clone(), word(value))).collect(),
            all => list(all).iter().map(|pair| pair.split_once('=').map_or((pair.clone(), String::new()), |(name, value)| (name.to_string(), value.to_string()))).collect(),
        }
    };
    let ulimit = |(name, limit): (&String, &Value)| {
        let side = |key: &str, other: &str| limit.get(key).or_else(|| limit.get(other)).unwrap_or(limit);
        format!("{name}={}:{}", word(side("soft", "hard")), word(side("hard", "soft")))
    };
    let hosts: Vec<String> = match build.get("extra_hosts") {
        Some(Value::Object(map)) => map.iter().flat_map(|(host, to)| list(Some(to)).into_iter().map(move |to| format!("{host}={to}"))).collect(),
        all => list(all),
    };
    Options {
        secrets: build.get("secrets").and_then(Value::as_array).into_iter().flatten().filter_map(|secret| secret["source"].as_str().or(secret.as_str())).map(String::from).collect(),
        ssh: list(build.get("ssh")).into_iter().next(),
        cache_repo: list(build.get("cache_from")).into_iter().next(),
        platforms: list(build.get("platforms")),
        labels: pairs("labels"),
        contexts: pairs("additional_contexts"),
        tags: list(build.get("tags")),
        pull: build.get("pull") == Some(&Value::Bool(true)),
        add_host: hosts,
        shm_size: build.get("shm_size").map(word),
        ulimits: build.get("ulimits").and_then(Value::as_object).into_iter().flatten().map(ulimit).collect(),
        network: build.get("network").map(word),
        ..Options::default()
    }
}

/// `svc`'s build in the checked copy `payload`, when it has one.
fn service_build(payload: Option<&String>, owner: &OwnerKey, svc: &str) -> Option<ServiceBuild> {
    let model: Value = serde_json::from_str(payload?).ok()?;
    let service = &model["services"][svc];
    let build = service["build"].as_object()?;
    let context = PathBuf::from(build.get("context").and_then(Value::as_str).unwrap_or("."));
    let dockerfile = build.get("dockerfile").and_then(Value::as_str).map(|file| context.join(file));
    let mut flags: Vec<String> = build.get("target").and_then(Value::as_str).map(|t| format!("--target={t}")).into_iter().collect();
    for (key, value) in build.get("args").and_then(Value::as_object).into_iter().flatten() {
        if let Some(value) = value.as_str() {
            flags.push(format!("--build-arg={key}={value}"));
        }
    }
    let image = service["image"].as_str().map_or_else(|| build_image(owner, svc), String::from);
    let inline = build.get("dockerfile_inline").and_then(Value::as_str).map(String::from);
    let no_cache = build.get("no_cache") == Some(&Value::Bool(true));
    Some(ServiceBuild { image, context, dockerfile, inline, flags, no_cache, options: build_options(build) })
}

/// The services whose images `svc`'s build needs (`additional_contexts: service:<name>`), each
/// before the one that builds on it, `svc` last. Empty when `svc` has no build.
fn build_order(payload: Option<&String>, owner: &OwnerKey, svc: &str) -> Result<Vec<String>, String> {
    let model: Value = payload.and_then(|text| serde_json::from_str(text).ok()).unwrap_or_default();
    let needs: BTreeMap<String, Vec<String>> = model["services"]
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(name, _)| service_build(payload, owner, name).map(|build| (name.clone(), contexts::services(&build.options))))
        .collect();
    if !needs.contains_key(svc) {
        return Ok(Vec::new());
    }
    let order = contexts::service_order(&needs)?;
    let (mut wanted, mut next) = (BTreeSet::new(), vec![svc.to_string()]);
    while let Some(name) = next.pop() {
        next.extend(needs.get(&name).cloned().unwrap_or_default());
        wanted.insert(name);
    }
    Ok(order.into_iter().filter(|name| wanted.contains(name)).collect())
}

/// [`ready_build`] for `svc` and every service its build builds on.
fn ready_builds(payload: Option<&String>, owner: &OwnerKey, svc: &str) -> Result<Held, String> {
    let order = build_order(payload, owner, svc)?;
    let image = |name: &str| order.iter().any(|one| one == name).then(|| service_build(payload, owner, name)).flatten().map(|build| build.image);
    let (mut all, mut first) = (Held::default(), Vec::new());
    for name in &order {
        let Some(build) = service_build(payload, owner, name) else { continue };
        let held = ready_build(&build, owner, &image)?;
        if name == svc {
            all = held;
        } else {
            first.push((name.clone(), held));
        }
    }
    all.first = first;
    Ok(all)
}

/// A service runs on one platform: the VM's own (`host`) when its build names it, which needs no
/// word, else the first it names.
fn one_platform(platforms: &[String], host: &str) -> Vec<String> {
    if platforms.iter().any(|platform| platform == host) { Vec::new() } else { platforms.iter().take(1).cloned().collect() }
}

/// What a service build needs before its steps run, as `sandbox_image_build` checks it: no link
/// in the context leaves the chat's sandbox, the bases are allowed, and the ones the VM lacks
/// are pulled through the registry's rules (`podman build --pull=never` never fetches); its
/// secrets, key and registry login are in the VM's memory until the job ends ([`StepFiles`]).
/// `built` is the image of a service this job builds before. Answers every flag the build gets
/// from its keys and from the project's network rule.
fn ready_build(build: &ServiceBuild, owner: &OwnerKey, built: &dyn Fn(&str) -> Option<String>) -> Result<Held, String> {
    use super::vm::build::{bases_of, builder, option_args, seen_by_build, ssh, stage_for, staged_args, Call};
    let vm = super::vm::vm_of(&super::vm::machine_of(&owner.chat));
    let engine: &dyn Engine = &*vm;
    let sandbox = super::paths::sandbox_dir(&owner.chat, false)?;
    super::builds::links_stay_inside(&build.context, &owner.chat)?;
    let text = match &build.inline {
        Some(text) => text.clone(),
        None => dockerfile_text(&build.dockerfile.clone().unwrap_or_else(|| super::build_checks::default_dockerfile(&build.context)))?,
    };
    let mut options = contexts::resolve(&build.options, &contexts::Place { sandbox: &sandbox, conv_id: &owner.chat, to_box: &seen_by_build, service: built })?;
    if options.ssh.is_some() {
        options.ssh = super::builds::saved_key(options.ssh.take(), &ssh::Keys::this_ducky().names()?)?;
    }
    let mut bases = bases_of(&text, &options);
    // What this very job builds first is not there yet, and needs no registry.
    let made: Vec<String> = contexts::services(&build.options).iter().filter_map(|name| built(name)).collect();
    bases.retain(|base| !made.contains(base));
    super::tools::bases_ok(&bases)?;
    let hist = super::builds::history(&owner.chat);
    super::builds::fetch_bases(registry::shared(), owner, &bases, &hist)?;
    if options.pull || !options.platforms.is_empty() {
        let (_, host) = builder(engine, owner);
        options.platforms = one_platform(&options.platforms, &host);
        if !options.platforms.is_empty() {
            super::emulation::ensure(&engine.which(), &options.platforms, &host)?;
        }
        let lists = super::builds::fetch_more(registry::shared(), owner, &bases, &hist, &options, &host)?;
        options.contexts.extend(lists);
    }
    let (mut held, network, dns) = hold_build(owner, build.dockerfile.as_deref(), &text, options.cache_repo.as_deref())?;
    if build.inline.is_some() && held.dockerfile.is_none() {
        let file = CheckedFile::write(&text)?;
        held.dockerfile = Some(in_vm(&file.0)?);
        keep_for_job(file);
    }
    let mut flags = option_args(&options, &owner.chat, &Call { network, dns, ..Call::default() })?;
    let named: Vec<String> = bases.iter().filter(|base| !base.contains('$')).filter_map(|base| super::containers::run_name(owner, base, &hist).ok()).collect();
    if let Some(staged) = stage_for(engine, owner, &options, &named)? {
        flags.extend(staged_args(Some(&staged)));
        flags = staged.fill(flags);
        keep_for_job(staged);
    }
    held.network = flags;
    held.marker = Some(next_marker(owner));
    Ok(held)
}

/// The mark by which a cancel finds this one build in the VM (`vm::build::stop_job`). A service
/// build has no number in the chat's history, so it counts from the clock: never one of those.
fn next_marker(owner: &OwnerKey) -> String {
    static LAST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64);
    let last = LAST.fetch_max(now, std::sync::atomic::Ordering::Relaxed);
    let number = if last < now { now } else { LAST.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1 };
    super::vm::build::marker(owner, number)
}

fn dockerfile_text(file: &Path) -> Result<String, String> {
    std::fs::read_to_string(file).map_err(|error| format!("{}: {error}", file.display()))
}

/// What holds a service's build to its project's network rule and carries its own build keys.
/// Empty without either: the build step is what it always was.
#[derive(Debug, Default, PartialEq)]
struct Held {
    /// The checked copy of the Dockerfile, as the build in the VM reads it.
    dockerfile: Option<String>,
    /// `vm::build::network_args`, or all of `vm::build::option_args`, them among it.
    network: Vec<String>,
    /// `vm::build::marker`: a cancel ends the build in the VM by it.
    marker: Option<String>,
    /// The services to build before this one, in their order.
    first: Vec<(String, Held)>,
}

/// `text`, the Dockerfile `named` (None: the folder's own), held to `owner`'s network rule, and
/// that rule's network and name server. `cache`: the shared cache the build reads.
fn hold_build(owner: &OwnerKey, named: Option<&Path>, text: &str, cache: Option<&str>) -> Result<(Held, BuildNetwork, Option<String>), String> {
    // ponytail: a step list has no output of its own, so the notes go to Ducky's log.
    for note in reached_outside(owner, named, text, cache)? {
        eprintln!("[sandbox] {}'s service build: {note}", owner.sandbox);
    }
    // Asked last: a rule makes sure its gate is up, and the bases have woken the VM by now.
    let network = net_rules::for_build(&owner.chat, &owner.sandbox);
    let dns = if matches!(network, BuildNetwork::Helper(_)) { net_rules::build_dns(&owner.chat) } else { None };
    let (held, file) = held_by(&network, dns.as_deref(), text)?;
    if let Some(file) = file {
        keep_for_job(file);
    }
    Ok((held, network, dns))
}

/// [`Held`] under `network`, with the file its Dockerfile is in (gone when that is dropped).
fn held_by(network: &BuildNetwork, dns: Option<&str>, text: &str) -> Result<(Held, Option<CheckedFile>), String> {
    if *network == BuildNetwork::Open {
        return Ok((Held::default(), None));
    }
    let file = CheckedFile::write(text)?;
    let dockerfile = in_vm(&file.0)?;
    Ok((Held { dockerfile: Some(dockerfile), network: super::vm::build::network_args(network, dns), ..Held::default() }, Some(file)))
}

thread_local! {
    /// What this thread's service job made for its steps.
    static KEPT: std::cell::RefCell<Vec<Box<dyn std::any::Any>>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Keeps `made` (a checked Dockerfile, a build's secrets in the VM) until its job is over: the
/// steps only name it, and Podman reads it when the VM's job runner comes to them. The runner
/// makes the steps and runs them on one thread, and holds a [`StepFiles`] meanwhile.
fn keep_for_job(made: impl std::any::Any) {
    KEPT.with(|kept| kept.borrow_mut().push(Box::new(made)));
}

/// Held by the VM's job runner around one service job: dropped, everything [`keep_for_job`] kept
/// for it goes.
pub struct StepFiles;

impl Drop for StepFiles {
    fn drop(&mut self) {
        // Taken out first: a secret's removal is a call into the VM.
        drop(KEPT.with(|kept| std::mem::take(&mut *kept.borrow_mut())));
    }
}

/// A build's folder or file as the build in the VM sees it.
fn in_vm(path: &Path) -> Result<String, String> {
    super::vm::build::seen_by_build(path).ok_or_else(|| format!("Ducky's Linux VM can't see '{}'.", path.display()))
}

/// Writes the checked payload `submit` appended to the stack store, so the `-f` path
/// [`jobs_held`] names exists when compose opens it. Its name must be the payload's own hash.
fn store_payload(job: &JobSpec) -> Result<(), String> {
    use sha2::{Digest, Sha256};
    let Some(payload) = job.args.get(2..).and_then(<[String]>::last).filter(|a| a.starts_with('{')) else { return Ok(()) };
    let model: Value = serde_json::from_str(payload).map_err(|error| format!("the checked compose copy is not JSON: {error}"))?;
    let stored = super::vm::stacks::production()?.store_checked(&model)?;
    let named: String = Sha256::digest(payload.as_bytes()).iter().map(|b| format!("{b:02x}")).collect();
    if stored != named {
        return Err("the checked compose copy changed when it was stored; preview again".into());
    }
    Ok(())
}

/// The chat's container for `svc`: its full name as `sandbox_container_create` answered it
/// (`ducky-<chat>-web`), or the service name it was made from. Any other name gets this chat's
/// prefix, so another chat's container is never reached.
fn own_container(owner: &OwnerKey, svc: &str) -> String {
    let mine = super::containers::service_container(owner, "");
    if svc.starts_with(&mine) && svc.len() > mine.len() { svc.to_string() } else { super::containers::service_container(owner, svc) }
}

/// `containers::service_steps`' shape: (owner, project, verb, service, image) → podman argument lists.
type ImageSteps<'a> = dyn Fn(&OwnerKey, &str, &str, &str, &str) -> Result<Vec<Vec<String>>, String> + 'a;

#[cfg(test)]
fn jobs_with(job: &JobSpec, owner: &OwnerKey, image_steps: &ImageSteps<'_>) -> Result<Vec<JobSpec>, String> {
    jobs_recorded(job, owner, image_steps, None)
}

#[cfg(test)]
fn jobs_recorded(job: &JobSpec, owner: &OwnerKey, image_steps: &ImageSteps<'_>, recording: Option<&Recording>) -> Result<Vec<JobSpec>, String> {
    jobs_held(job, owner, image_steps, recording, &Held::default())
}

/// [`service_jobs`] with the image steps, the index and the network rule's hold on a build
/// passed in. No index, or one that can't take the record, builds unrecorded: the image works
/// as before and cleanup never offers it.
fn jobs_held(job: &JobSpec, owner: &OwnerKey, image_steps: &ImageSteps<'_>, recording: Option<&Recording>, held: &Held) -> Result<Vec<JobSpec>, String> {
    use super::vm::build::{build_args, image_name, marked_args, record_build, start};
    use super::vm::run_image::image_ok;
    use super::vm::stacks::{default_root, project_name};
    use sha2::{Digest, Sha256};

    if job.program != "service" {
        return Err(format!("not a service job: {}", job.program));
    }
    let (verb, svc, rest) = match job.args.as_slice() {
        [verb, svc, rest @ ..] => (verb.as_str(), svc.as_str(), rest),
        _ => return Err("a service job needs a verb and a service".into()),
    };
    if !NAME.is_match(svc) {
        return Err(format!("{svc:?} is not a service name"));
    }
    let podman = |args: Vec<String>| JobSpec { program: "podman".into(), args, cwd: job.cwd.clone(), env: job.env.clone(), timeout: job.timeout };
    let project = project_name(&owner.chat, &owner.sandbox);
    let compose = |file: Option<&str>, tail: &[&str]| {
        let mut args = vec!["compose".to_string(), "-p".into(), project.clone()];
        if let Some(f) = file {
            args.extend(["-f".to_string(), f.to_string()]);
        }
        args.extend(tail.iter().map(|s| s.to_string()));
        args
    };
    // The checked copy `submit` appended (a JSON model), as stacks stores it.
    let checked = rest.last().filter(|a| a.starts_with('{')).map(|payload| {
        let digest: String = Sha256::digest(payload.as_bytes()).iter().map(|b| format!("{b:02x}")).collect();
        default_root().join("checked").join(format!("{digest}.json")).to_string_lossy().into_owned()
    });
    let up = |extra: &[&str]| {
        let mut tail = vec!["up", "-d", "--no-build", "--pull", "never"];
        tail.extend_from_slice(extra);
        tail.push(svc);
        compose(checked.as_deref(), &tail)
    };
    let recorded = |args: Vec<String>| -> Vec<String> {
        match recording.map(|recording| record_build(recording, owner, svc, args.clone())) {
            Some(Ok((recorded, _))) => recorded,
            // ponytail: a step list has no output of its own, so the reason goes to Ducky's log.
            Some(Err(why)) => {
                eprintln!("[sandbox] {svc}'s image is built unrecorded, so storage cleanup won't offer it: {why}");
                args
            }
            None => args,
        }
    };
    let no_cache = rest.iter().any(|a| a == "--no-cache");
    let marked = |args: Vec<String>, held: &Held| match &held.marker {
        Some(marker) => marked_args(args, marker),
        None => args,
    };
    // Every build ends in `start`: inside the chat's machine, on the bridge its rules hold.
    let which = super::vm::machine_of(&owner.chat);
    let build = || -> Result<JobSpec, String> {
        let Some(folder) = job.cwd.as_deref() else {
            return Err(format!("{verb} {svc}: a build needs the project folder as the job's cwd"));
        };
        let args = build_args(&image_name(owner, svc), held.dockerfile.as_deref(), &in_vm(Path::new(folder))?, no_cache);
        Ok(podman(start(&which, marked(recorded(before_folder(args, held.network.clone())), held))))
    };
    // A `build:` service of the checked copy: built into its image, with its other tags.
    let one = |name: &str, held: &Held| -> Result<Vec<JobSpec>, String> {
        let Some(b) = service_build(rest.last(), owner, name) else { return Ok(Vec::new()) };
        let dockerfile = match &held.dockerfile {
            Some(checked) => Some(checked.clone()),
            None => b.dockerfile.as_deref().map(in_vm).transpose()?,
        };
        let args = build_args(&b.image, dockerfile.as_deref(), &in_vm(&b.context)?, b.no_cache || (no_cache && name == svc));
        let args = before_folder(args, b.flags.into_iter().chain(held.network.iter().cloned()).collect());
        let tags = b.options.tags.iter().map(|tag| podman(vec!["tag".into(), b.image.clone(), image_name(owner, tag)]));
        Ok(std::iter::once(podman(start(&which, marked(recorded(args), held)))).chain(tags).collect())
    };
    // Before `up` reads it, and after the ones it builds on.
    let built = || -> Result<Vec<JobSpec>, String> {
        let mut steps = Vec::new();
        for (name, held) in &held.first {
            steps.extend(one(name, held)?);
        }
        steps.extend(one(svc, held)?);
        Ok(steps)
    };
    Ok(match verb {
        "up" => built()?.into_iter().chain([podman(up(&[]))]).collect(),
        "update" => built()?.into_iter().chain([podman(up(&["--force-recreate", "--no-deps"]))]).collect(),
        // One service is one container (`containers::service_container`): plain podman. `podman
        // compose` here ran the PC's own Docker Desktop docker-compose as Podman's external
        // provider (S9.23). A name is always this chat's own container.
        // A compose project's service (its copy came along): compose acts on that project.
        // Recover: a project's service comes up from its copy; a lone container has no compose
        // file, so it is started again.
        "recover" if checked.is_some() => vec![podman(up(&[]))],
        "recover" => vec![podman(vec!["start".to_string(), own_container(owner, svc)])],
        "start" | "stop" | "restart" if checked.is_some() => vec![podman(compose(checked.as_deref(), &[verb, svc]))],
        "start" | "stop" | "restart" => vec![podman(vec![verb.to_string(), own_container(owner, svc)])],
        "down" if svc == owner.sandbox => vec![podman(compose(checked.as_deref(), &["down", "--remove-orphans"]))],
        "down" => vec![podman(compose(checked.as_deref(), &["rm", "--stop", "--force", svc]))],
        "pull" => {
            let reference = rest.first().map_or(svc, String::as_str);
            image_ok(reference)?;
            may_pull(&super::vm::run_image::RULES, owner, reference)?;
            vec![podman(vec!["pull".into(), reference.into()])]
        }
        // A project's service: built, then made again from the project's copy, walls and all.
        "build" if checked.is_some() => {
            let mut steps = built()?;
            if steps.is_empty() {
                return Err(format!("build {svc}: its compose file has no build part; use update instead"));
            }
            steps.push(podman(up(&["--force-recreate", "--no-deps"])));
            steps
        }
        "build" => vec![build()?],
        "create" | "rebuild" if rest.first().is_some_and(|a| a == "--files") => {
            vec![build()?, podman(compose(None, &["up", "-d", "--no-build", "--pull", "never", "--force-recreate", "--no-deps", svc]))]
        }
        "create" | "rebuild" => match rest {
            // The project is the owner's sandbox, as the inventory matches `ducky.project`.
            [flag, image, ..] if flag == "--image" => image_steps(owner, &owner.sandbox, verb, svc, image)?.into_iter().map(&podman).collect(),
            _ => return Err(format!("{verb} {svc}: needs --files or --image <ref>")),
        },
        // The job runner in sandbox/vm.rs runs transfer itself (the image archive store)
        // before it calls service_jobs; one reaching here is refused.
        "transfer" => return Err(format!("transfer {svc}: image archives go through image_archive's ImageStore, not podman arguments")),
        // The job runner in sandbox/vm.rs runs cluster-start itself (the cluster machine)
        // before it calls service_jobs; one reaching here is refused.
        "cluster-start" => return Err(format!("cluster-start {svc}: clusters are kind clusters run by vm::cluster::ClusterMachine, not podman")),
        other => return Err(format!("unknown service verb {other:?}")),
    })
}

/// `podman build` arguments with `more` ahead of the build folder, which comes last.
fn before_folder(mut args: Vec<String>, more: Vec<String>) -> Vec<String> {
    let at = args.len().saturating_sub(1);
    args.splice(at..at, more);
    args
}

/// The steps that put a service back when its job ended early: a `rebuild --image`
/// (`containers::rebuild_undo`, with the job's cwd, env and timeout). Every other verb has
/// none: its steps never leave the service down between them.
pub fn undo_jobs(job: &JobSpec, owner: &OwnerKey) -> Vec<JobSpec> {
    match job.args.as_slice() {
        [verb, svc, flag, ..] if job.program == "service" && verb == "rebuild" && flag == "--image" && NAME.is_match(svc) => super::containers::rebuild_undo(owner, svc)
            .into_iter()
            .map(|args| JobSpec { program: "podman".into(), args, cwd: job.cwd.clone(), env: job.env.clone(), timeout: job.timeout })
            .collect(),
        _ => Vec::new(),
    }
}

// ---------------------------------------------------------------- read-only inspection

/// A Podman call whose stdout is streamed. Production is [`CommandPodman`].
pub trait Podman: Send + Sync {
    fn stream(&self, args: &[&str]) -> Result<Box<dyn Read>, String>;

    /// A call that reads `input` on its stdin; Ok once it ended well.
    fn feed(&self, _args: &[&str], _input: &mut dyn Read) -> Result<(), String> {
        Err("this engine takes no input".into())
    }
}

/// Podman through the VM's command builder (`EngineCmd::command`).
pub struct CommandPodman(pub Box<dyn Fn(&[&str]) -> Command + Send + Sync>);

impl Podman for CommandPodman {
    fn stream(&self, args: &[&str]) -> Result<Box<dyn Read>, String> {
        let mut child = (self.0)(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().map_err(|e| format!("podman did not start: {e}"))?;
        let out = child.stdout.take().ok_or("podman gave no output")?;
        let err = child.stderr.take();
        Ok(Box::new(ChildOut { child, out, err }))
    }

    // ponytail: stderr is read only after the input, as in `ChildOut`; fine for podman's short errors.
    fn feed(&self, args: &[&str], input: &mut dyn Read) -> Result<(), String> {
        let mut child = (self.0)(args).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::piped()).spawn().map_err(|e| format!("podman did not start: {e}"))?;
        let sent = child.stdin.take().ok_or_else(|| "podman took no input".to_string()).and_then(|mut stdin| pump(input, &mut stdin));
        if let Err(why) = sent {
            // The source failed: podman must not take what came so far for the whole copy.
            let _ = child.kill();
            let _ = child.wait();
            return Err(why);
        }
        let out = child.wait_with_output().map_err(|e| format!("podman did not end: {e}"))?;
        if out.status.success() {
            return Ok(());
        }
        Err(format!("podman exited {}: {}", out.status, String::from_utf8_lossy(&out.stderr).trim()))
    }
}

/// `input` into `out`. Only a failing `input` is an error: when podman stops reading, its own
/// exit says why.
fn pump(input: &mut dyn Read, out: &mut dyn Write) -> Result<(), String> {
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = match input.read(&mut buf) {
            Ok(0) => return Ok(()),
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(format!("the copy stopped: {e}")),
        };
        if out.write_all(&buf[..n]).is_err() {
            return Ok(());
        }
    }
}

/// The stream: a non-zero exit is an error at its end; dropping it early stops podman.
// ponytail: stderr is read only after exit; fine for podman's short errors.
struct ChildOut {
    child: Child,
    out: ChildStdout,
    err: Option<ChildStderr>,
}

impl Read for ChildOut {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.out.read(buf)?;
        if n == 0 && !buf.is_empty() {
            let status = self.child.wait()?;
            if !status.success() {
                let mut text = String::new();
                if let Some(mut e) = self.err.take() {
                    let _ = e.read_to_string(&mut text);
                }
                return Err(io::Error::other(format!("podman exited {status}: {}", text.trim())));
            }
        }
        Ok(n)
    }
}

impl Drop for ChildOut {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// [`inspect::Engine`] over the VM's Podman. Only `container inspect`, `top` and `cp <id>:<path> -`
/// (the archive read, to stdout) are ever run through `call`: no exec, start or write, and
/// nothing runs unless the engine is already Ready. The panel reaches it through `inspect::Ctx`;
/// it is never an agent tool. The one write is [`PodmanInspect::copy_in`], which `inspect::Engine`
/// does not have: only `copy_in.rs` calls it, after its own checks.
pub struct PodmanInspect {
    pub podman: Box<dyn Podman>,
    pub engine_id: String,
    /// Health read; never wakes the engine.
    pub state: Box<dyn Fn() -> EngineState + Send + Sync>,
}

fn exact(id: &str) -> VmResult<()> {
    if id.len() == 64 && id.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) {
        Ok(())
    } else {
        Err(VmError::BadRequest { reason: "inspection needs the exact 64-character container id".into() })
    }
}

/// Podman saying the PATH is not there. Only words about a file: "not found" alone also
/// covers a missing connection, socket or program, and calling those "no such file or
/// folder" hid why every path of a running container read as missing (S9.23 rerun 4).
/// "... could not be found on the host" is the client's side failing, not the container's
/// path: Windows' podman.exe once mapped `cp ... -` to a host `/dev/stdout` (S9.23 rerun 5).
fn missing(text: &str) -> bool {
    let t = text.to_lowercase();
    ["no such file", "could not find", "does not exist"].iter().any(|k| t.contains(k)) && !t.contains("no such container") && !t.contains("on the host")
}

/// The argv the client runs for a copy. On Windows `podman.exe cp <src> -` maps `-` to a host
/// `/dev/stdout` that isn't there, so the archive is streamed by the machine's own Podman over
/// `podman machine ssh` (one quoted remote line, as compose's guest calls do). A copy in
/// (`cp - <dst>`) takes the same way, its archive on stdin, and so does a whole container's
/// archive (`export`).
fn route(os: engine::Os, machine: &str, args: &[&str]) -> Vec<String> {
    match (os, args) {
        (engine::Os::Windows, ["cp", from, to]) if *from == "-" || *to == "-" => {
            let line = ["podman", "cp", from, to].map(super::vm::names::sh_quote).join(" ");
            vec!["machine".into(), "ssh".into(), machine.into(), line]
        }
        (engine::Os::Windows, ["export", id]) => {
            let line = ["podman", "export", id].map(super::vm::names::sh_quote).join(" ");
            vec!["machine".into(), "ssh".into(), machine.into(), line]
        }
        _ => args.iter().map(|a| a.to_string()).collect(),
    }
}

fn engine_err(text: impl ToString) -> VmError {
    VmError::Refused { reason: text.to_string(), fix: "refresh, or check the sandbox's services".into() }
}

impl PodmanInspect {
    fn call(&self, args: &[&str]) -> VmResult<Box<dyn Read>> {
        if (self.state)() != EngineState::Ready {
            return Err(VmError::Refused { reason: "the container engine is not running".into(), fix: "start the sandbox's services first".into() });
        }
        let read_only = matches!(args, ["container", "inspect", ..] | ["top", ..]) || matches!(args, ["cp", src, "-"] if src.contains(':'));
        if !read_only {
            return Err(VmError::BadRequest { reason: "inspection only reads".into() });
        }
        self.podman.stream(args).map_err(engine_err)
    }

    /// Unpacks the archive `tar` into the folder `dir` of container `id`, running or stopped.
    /// The caller has checked whose container it is and where `dir` leads (`copy_in.rs`).
    pub fn copy_in(&self, id: &str, dir: &str, tar: &mut dyn Read) -> VmResult<()> {
        exact(id)?;
        if !dir.starts_with('/') || dir.chars().any(char::is_control) {
            return Err(VmError::BadRequest { reason: "a copy needs an absolute folder in the container".into() });
        }
        if (self.state)() != EngineState::Ready {
            return Err(VmError::Refused { reason: "the container engine is not running".into(), fix: "start the sandbox's services first".into() });
        }
        self.podman.feed(&["cp", "-", &format!("{id}:{dir}")], tar).map_err(engine_err)
    }

    /// The archive of `path` in container `id`, or None when the path or id is gone.
    fn archive(&self, id: &str, path: &str) -> VmResult<Option<(Box<dyn Read>, Head)>> {
        exact(id)?;
        let src = format!("{id}:{path}");
        let mut r = match self.call(&["cp", &src, "-"]) {
            Ok(r) => r,
            Err(VmError::Refused { reason, .. }) if missing(&reason) => return Ok(None),
            Err(e) => return Err(e),
        };
        match next_head(&mut *r) {
            Ok(Some(h)) => Ok(Some((r, h))),
            Ok(None) => Ok(None),
            Err(e) if missing(&e.to_string()) => Ok(None),
            Err(e) => Err(engine_err(e)),
        }
    }
}

impl inspect::Engine for PodmanInspect {
    fn engine_id(&self) -> String {
        self.engine_id.clone()
    }

    fn state(&self) -> EngineState {
        (self.state)()
    }

    fn inspect(&self, id: &str) -> VmResult<Option<Value>> {
        exact(id)?;
        let mut text = String::new();
        let read = self.call(&["container", "inspect", "--format", "json", id]).and_then(|mut r| r.read_to_string(&mut text).map_err(engine_err));
        match read {
            Ok(_) => {}
            Err(VmError::Refused { reason, .. }) if missing(&reason) => return Ok(None),
            Err(e) => return Err(e),
        }
        let v: Value = serde_json::from_str(&text).map_err(|e| engine_err(format!("unreadable inspect answer: {e}")))?;
        let doc = v.as_array().and_then(|a| a.first()).cloned().unwrap_or(v);
        // Podman matches id prefixes: only the exact id counts.
        Ok((doc.get("Id").and_then(Value::as_str) == Some(id)).then_some(doc))
    }

    fn processes(&self, id: &str, limit: usize) -> VmResult<Vec<RawProcess>> {
        exact(id)?;
        let mut text = String::new();
        self.call(&["top", id, "pid", "args"])?.read_to_string(&mut text).map_err(engine_err)?;
        Ok(text
            .lines()
            .skip(1)
            .filter_map(|l| {
                let (pid, command) = l.trim().split_once(char::is_whitespace)?;
                Some(RawProcess { pid: pid.parse().ok()?, command: command.trim().into(), memory_mb: None, cpu_percent: None })
            })
            .take(limit)
            .collect())
    }

    fn stat(&self, id: &str, path: &str) -> VmResult<Option<Node>> {
        Ok(self.archive(id, path)?.map(|(_, h)| h.node(base(&h.path))))
    }

    // ponytail: the archive streams the whole subtree, read until `limit` children; the REST
    // archive endpoint costs the same, a guest-side lister would not.
    fn list(&self, id: &str, path: &str, limit: usize) -> VmResult<Vec<Node>> {
        let Some((mut r, first)) = self.archive(id, path)? else { return Ok(Vec::new()) };
        // The root's archive names its children `./etc` (which `next_head` reads as `etc`) or
        // `etc` with no entry for `/` itself: no prefix, and the first entry may be a child.
        // With `./` as the prefix every child was dropped and `/` listed nothing (S9.23 rerun 4).
        let root = path.trim_end_matches('/').is_empty();
        let prefix = if root || first.path == "." { String::new() } else { format!("{}/", first.path) };
        let child = |h: &Head| h.path.strip_prefix(&prefix).filter(|rest| !rest.is_empty() && *rest != "." && !rest.contains('/')).map(|rest| h.node(rest.to_string()));
        let mut out: Vec<Node> = child(&first).into_iter().collect();
        skip(&mut *r, padded(first.data)).map_err(engine_err)?;
        while out.len() < limit {
            let Some(h) = next_head(&mut *r).map_err(engine_err)? else { break };
            skip(&mut *r, padded(h.data)).map_err(engine_err)?;
            out.extend(child(&h));
        }
        Ok(out)
    }

    fn read(&self, id: &str, path: &str, max: usize, ticket: &Ticket) -> VmResult<Vec<u8>> {
        let (mut r, h) = self.archive(id, path)?.ok_or_else(|| VmError::NotFound { name: path.into() })?;
        if h.kind != NodeKind::File {
            return Err(VmError::BadRequest { reason: format!("{path} is not a regular file") });
        }
        let want = h.data.min(max as u64) as usize;
        let mut out = Vec::with_capacity(want.min(1 << 16));
        let mut buf = [0u8; 8192];
        while out.len() < want {
            if ticket.cancelled() {
                return Err(VmError::Cancelled(CancelReason::ByCaller));
            }
            let n = r.read(&mut buf[..(want - out.len()).min(8192)]).map_err(engine_err)?;
            if n == 0 {
                break;
            }
            out.extend_from_slice(&buf[..n]);
        }
        Ok(out)
    }

    fn confined_reads(&self) -> bool {
        true // `podman cp` resolves every path inside the container's root
    }
}

/// The Inspect pane's engine for `which` machine: its own Podman client and profile
/// (`engine::podman`), its name as the engine id, and its health read (never wakes it). Building
/// this runs nothing.
pub fn inspect_engine(which: &super::vm::Machine) -> PodmanInspect {
    let vm = engine::engine_of(which);
    let (os, machine) = (vm.os(), vm.machine().to_string());
    let cmd = engine::podman(os, &engine::Paths::of(which), &machine);
    let health = Arc::clone(&vm);
    PodmanInspect {
        podman: Box::new(CommandPodman(Box::new(move |args: &[&str]| cmd.command(&route(os, &machine, args))))),
        engine_id: vm.machine().to_string(),
        state: Box::new(move || Health::state(&*health)),
    }
}

// --- just enough tar to read the archive stream

struct Head {
    path: String,
    kind: NodeKind,
    /// Data bytes after the header.
    data: u64,
    link: Option<String>,
}

impl Head {
    fn node(&self, name: String) -> Node {
        Node { name, kind: self.kind, size: if self.kind == NodeKind::File { self.data } else { 0 }, link: self.link.clone() }
    }
}

fn base(path: &str) -> String {
    path.rsplit('/').next().unwrap_or(path).to_string()
}

fn padded(size: u64) -> u64 {
    size.div_ceil(512) * 512
}

fn skip(r: &mut dyn Read, n: u64) -> io::Result<()> {
    io::copy(&mut Read::take(r, n), &mut io::sink()).map(|_| ())
}

fn field(f: &[u8]) -> String {
    String::from_utf8_lossy(&f[..f.iter().position(|b| *b == 0).unwrap_or(f.len())]).into_owned()
}

fn octal(f: &[u8]) -> u64 {
    u64::from_str_radix(field(f).trim(), 8).unwrap_or(0)
}

fn block(r: &mut dyn Read, buf: &mut [u8; 512]) -> io::Result<bool> {
    let mut got = 0;
    while got < buf.len() {
        match r.read(&mut buf[got..])? {
            0 if got == 0 => return Ok(false),
            0 => return Err(io::ErrorKind::UnexpectedEof.into()),
            n => got += n,
        }
    }
    Ok(true)
}

fn next_head(r: &mut dyn Read) -> io::Result<Option<Head>> {
    let mut long: Option<String> = None;
    let mut h = [0u8; 512];
    loop {
        if !block(r, &mut h)? || h.iter().all(|b| *b == 0) {
            return Ok(None);
        }
        let size = octal(&h[124..136]);
        let flag = h[156];
        if flag == b'x' || flag == b'L' {
            let mut body = Vec::new();
            Read::take(&mut *r, size).read_to_end(&mut body)?;
            skip(r, padded(size) - size)?;
            long = if flag == b'L' { Some(field(&body)) } else { pax_path(&body).or(long) };
            continue;
        }
        let path = long.take().unwrap_or_else(|| {
            let (prefix, name) = (field(&h[345..500]), field(&h[..100]));
            if prefix.is_empty() { name } else { format!("{prefix}/{name}") }
        });
        let kind = match flag {
            b'5' => NodeKind::Dir,
            b'0' | 0 | b'7' | b'1' => NodeKind::File,
            b'2' => NodeKind::Link,
            _ => NodeKind::Special,
        };
        let path = path.trim_start_matches("./").trim_end_matches('/').to_string();
        return Ok(Some(Head { path: if path.is_empty() { ".".into() } else { path }, kind, data: size, link: (flag == b'2').then(|| field(&h[157..257])) }));
    }
}

fn pax_path(body: &[u8]) -> Option<String> {
    String::from_utf8_lossy(body).lines().find_map(|l| l.split_once(' ')?.1.strip_prefix("path=").map(str::to_string))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::vm::caps::CapsLevel;
    use crate::sandbox::vm::{Capacity, Commands, Health, Installer, InventorySnapshot, JobResult, Recovery, ResourceRef, Services, Storage};
    use std::collections::HashSet;
    use std::io::Cursor;
    use std::sync::{Condvar, Mutex, MutexGuard};

    struct Idle;
    impl Commands for Idle {}
    impl Storage for Idle {}
    impl Capacity for Idle {}
    impl Services for Idle {}
    impl Recovery for Idle {}
    impl Installer for Idle {}
    impl Health for Idle {
        fn state(&self) -> EngineState {
            EngineState::Sleeping
        }
    }

    #[test]
    fn the_tab_and_the_tools_share_one_operations() {
        let tab = install(|| Operations::open(Arc::new(Idle), Arc::new(MemJournal::default()), 1));
        let tools = agent_actions::operations().expect("the tools were handed the operations");
        assert!(std::ptr::eq(tab, &*tools));
        assert!(std::ptr::eq(tab, operations()), "a second call must not open another");
    }

    #[test]
    fn the_apps_operations_run_their_jobs_on_the_vm() {
        // An engine that never opted in answers every job like this: what GitHub's Ubuntu
        // runner got for `cluster-start` while the operations held the bare engine.
        let job = JobSpec { program: "service".into(), args: vec!["cluster-start".into(), "dev".into()], cwd: None, env: Vec::new(), timeout: JOB_TIMEOUT };
        let said = Idle.run(&OperationKey("k".into()), &OwnerKey::new("ducky", "chat"), &job).unwrap_err();
        assert_eq!(said.to_string(), "VM operation not available: run");
        let source = include_str!("project_services.rs");
        let body = &source[source.find("pub fn operations()").unwrap()..source.find("fn install(make").unwrap()];
        assert!(body.contains("= Arc::new(super::vm::ByOwner);"), "the VM of the job's chat runs it (vm.rs `impl Commands for ByOwner`)");
        assert!(!body.contains("= engine::global()"), "the bare engine's `run` is the Unavailable default");
    }

    #[test]
    fn heavy_slots_follow_the_containers_budget() {
        assert_eq!(max_heavy(Row { memory_gb: 0.0, cores: 3 }), 3);
        assert!(max_heavy(Row { memory_gb: 0.0, cores: 0 }) >= 2, "automatic is at least 2");
    }

    // --- service changes ---------------------------------------------------------------

    const SHA: &str = "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    #[derive(Default)]
    struct S {
        resources: Vec<ResourceRef>,
        /// `verb resource` of every run, in order.
        runs: Vec<String>,
        fail: HashSet<String>,
        block: bool,
        entered: u32,
        cancelled: HashSet<String>,
    }

    #[derive(Default)]
    struct Eng {
        s: Mutex<S>,
        cv: Condvar,
    }

    impl Eng {
        fn with(names: &[&str]) -> Arc<Eng> {
            let e = Eng::default();
            e.s().resources = names.iter().map(|n| ResourceRef { owner: me(), name: n.to_string(), generation: Generation(1) }).collect();
            Arc::new(e)
        }
        fn s(&self) -> MutexGuard<'_, S> {
            self.s.lock().unwrap()
        }
        fn gen(&self, name: &str) -> u64 {
            self.s().resources.iter().find(|r| r.name == name).map_or(0, |r| r.generation.0)
        }
    }

    impl Commands for Eng {
        fn run(&self, op: &OperationKey, owner: &OwnerKey, job: &JobSpec) -> VmResult<JobResult> {
            let mut s = self.s();
            let what = format!("{} {}", job.args[0], job.args[1]);
            s.runs.push(what.clone());
            s.entered += 1;
            self.cv.notify_all();
            while s.block && !s.cancelled.contains(&op.0) {
                s = self.cv.wait(s).unwrap();
            }
            if s.cancelled.remove(&op.0) {
                return Err(VmError::Cancelled(CancelReason::ByCaller));
            }
            if s.fail.contains(&what) {
                return Err(VmError::Refused { reason: format!("{what} failed pulling {SHA}"), fix: "retry".into() });
            }
            let name = job.args[1].clone();
            match s.resources.iter_mut().find(|r| &r.owner == owner && r.name == name) {
                Some(r) => r.generation.0 += 1,
                None => s.resources.push(ResourceRef { owner: owner.clone(), name, generation: Generation(1) }),
            }
            let grant = job.env.first().map(|(_, v)| v.as_str()).unwrap_or("");
            Ok(JobResult { exit_code: 0, stdout: format!("pulled {SHA} with {grant}").into_bytes(), stderr: Vec::new() })
        }
        fn cancel(&self, op: &OperationKey, _: CancelReason) -> VmResult<()> {
            self.s().cancelled.insert(op.0.clone());
            self.cv.notify_all();
            Ok(())
        }
    }
    impl Health for Eng {
        fn state(&self) -> EngineState {
            EngineState::Ready
        }
    }
    impl Storage for Eng {
        fn inventory(&self) -> VmResult<InventorySnapshot> {
            Ok(InventorySnapshot { state: EngineState::Ready, resources: self.s().resources.clone() })
        }
    }
    impl Capacity for Eng {}
    impl Services for Eng {}
    impl Recovery for Eng {}
    impl Installer for Eng {}

    struct Ck {
        eng: Arc<Eng>,
        grants: HashSet<String>,
        cluster: Result<(), String>,
        /// The chat's own succeeded builds.
        built: Vec<String>,
    }

    impl Checks for Ck {
        fn generation(&self, _: &OwnerKey, resource: &str) -> Result<Generation, String> {
            Ok(Generation(self.eng.gen(resource)))
        }
        fn grant(&self, _: &OwnerKey, grant: &str) -> bool {
            self.grants.contains(grant)
        }
        fn cluster(&self) -> Result<(), String> {
            self.cluster.clone()
        }
        fn built(&self, _: &OwnerKey, image: &str) -> bool {
            self.built.iter().any(|b| b == image)
        }
    }

    fn me() -> OwnerKey {
        OwnerKey::new("chat-1", "box-1")
    }

    fn setup(names: &[&str]) -> (Arc<Eng>, Arc<Operations>, Ck) {
        let eng = Eng::with(names);
        let ops = Arc::new(Operations::open(eng.clone(), Arc::new(MemJournal::default()), 2));
        let ck = Ck { eng: eng.clone(), grants: HashSet::new(), cluster: Ok(()), built: Vec::new() };
        (eng, ops, ck)
    }

    fn change(verb: Verb, resource: &str, seen: u64) -> Change {
        Change {
            request: "r1".into(),
            owner: me(),
            resource: resource.into(),
            seen: Generation(seen),
            verb,
            args: Vec::new(),
            input: Input::None,
            grant: None,
            last_good: None,
            temps: Vec::new(),
        }
    }

    fn state(v: &Value, which: &str) -> String {
        v[which]["state"].as_str().unwrap_or("none").to_string()
    }

    #[test]
    fn a_retried_build_returns_the_first_job() {
        let (eng, ops, ck) = setup(&[]);
        let a = submit(&ops, &ck, change(Verb::Build, "web", 0)).unwrap();
        assert_eq!(eng.gen("web"), 1, "the build bumped the generation");
        let b = submit(&ops, &ck, change(Verb::Build, "web", 0)).unwrap();
        assert_eq!(a, b, "the retry is answered from the first job, not refused as stale");
        assert_eq!(eng.s().runs, ["build web"]);
    }

    #[test]
    fn rebuilding_one_service_leaves_the_database_and_its_order_alone() {
        let (eng, ops, ck) = setup(&["api", "db"]);
        let out = submit(&ops, &ck, change(Verb::Build, "api", 1)).unwrap();
        assert_eq!(state(&out, "job"), "succeeded");
        assert_eq!(eng.s().runs, ["build api"]);
        assert_eq!((eng.gen("api"), eng.gen("db")), (2, 1), "db was never touched");
    }

    #[test]
    fn an_invalid_compose_file_starts_nothing() {
        let (eng, ops, ck) = setup(&[]);
        let mut c = change(Verb::Up, "shop", 0);
        c.input = Input::Compose { model: json!({"name": "shop", "volumes": {"data": {"external": true}}}), root: std::env::temp_dir(), joined: Vec::new(), source: Value::Null, file: String::new() };
        let err = submit(&ops, &ck, c).unwrap_err();
        assert!(err.contains("external volume"), "{err}");
        assert!(eng.s().runs.is_empty() && ops.list("chat-1").is_empty());
    }

    #[test]
    fn another_chats_image_in_a_compose_file_starts_nothing() {
        let (eng, ops, mut ck) = setup(&[]);
        let mine = crate::sandbox::vm::build::image_name(&me(), "api:1");
        let theirs = crate::sandbox::vm::build::image_name(&OwnerKey::new("chat-9", "box-1"), "api:1");
        let compose = |image: &str| Input::Compose { model: json!({"name": "shop", "services": {"web": {"image": "nginx:1.27"}, "api": {"image": image}}}), root: std::env::temp_dir(), joined: Vec::new(), source: Value::Null, file: String::new() };
        let mut c = change(Verb::Up, "shop", 0);
        c.input = compose(&theirs);
        let err = submit(&ops, &ck, c).unwrap_err();
        assert!(err.contains(&theirs) && err.contains("not one of this chat's images") && err.contains("Build it here first"), "{err}");
        assert!(eng.s().runs.is_empty() && ops.list("chat-1").is_empty(), "nothing started");
        // The chat's own build and a public image run as before.
        ck.built.push(mine.clone());
        let mut c = change(Verb::Up, "shop", 0);
        c.input = compose(&mine);
        assert!(submit(&ops, &ck, c).is_ok());
        assert_eq!(eng.s().runs.len(), 1);
    }

    #[test]
    fn another_chats_image_in_a_kubernetes_file_starts_nothing() {
        let (eng, ops, ck) = setup(&[]);
        let theirs = crate::sandbox::vm::build::image_name(&OwnerKey::new("chat-9", "box-1"), "api:1");
        let mut c = change(Verb::Up, "shop", 0);
        c.input = Input::Kube { yaml: format!("apiVersion: v1\nkind: Pod\nmetadata:\n  name: shop\nspec:\n  containers:\n    - name: api\n      image: {theirs}\n"), dir: std::env::temp_dir() };
        let err = submit(&ops, &ck, c).unwrap_err();
        assert!(err.contains(&theirs) && err.contains("not one of this chat's images"), "{err}");
        assert!(eng.s().runs.is_empty() && ops.list("chat-1").is_empty());
    }

    #[test]
    fn a_stale_grant_is_refused_without_naming_it_and_a_good_one_never_reaches_the_answer() {
        let (eng, ops, mut ck) = setup(&[]);
        let mut c = change(Verb::Pull, "cache", 0);
        c.grant = Some("g-secret-7".into());
        let err = submit(&ops, &ck, c.clone()).unwrap_err();
        assert!(!err.contains("g-secret-7") && eng.s().runs.is_empty(), "{err}");

        ck.grants.insert("g-secret-7".into());
        let text = submit(&ops, &ck, c).unwrap().to_string();
        assert!(text.contains("[grant]") && text.contains("sha256:[pinned]"), "{text}");
        assert!(!text.contains("g-secret-7") && !text.contains(&SHA[7..]), "{text}");
    }

    #[test]
    fn a_change_since_the_preview_is_refused() {
        let (eng, ops, ck) = setup(&["api"]);
        let err = submit(&ops, &ck, change(Verb::Update, "api", 0)).unwrap_err();
        assert!(err.contains("preview again"), "{err}");
        assert!(eng.s().runs.is_empty());
    }

    #[test]
    fn a_pull_asks_the_projects_rules_first() {
        use super::super::vm::run_image::{tests::{CLOSED, NO_RULES}, Rules};
        let owner = OwnerKey::new("chat-1", "shop");
        assert_eq!(may_pull(&NO_RULES, &owner, "redis:7"), Ok(()));
        let off = Rules { listed: |_, image| Err(format!("{image} is not on the list.")), ..NO_RULES };
        assert_eq!(may_pull(&off, &owner, "redis:7").unwrap_err(), "redis:7 is not on the list.");
        assert!(may_pull(&CLOSED, &owner, "redis:7").unwrap_err().contains("may not reach docker.io"));
        let source = include_str!("project_services.rs");
        let arm = &source[source.find("        \"pull\" => {").unwrap()..];
        assert!(arm.find("may_pull(").unwrap() < arm.find("podman(vec![\"pull\"").unwrap());
    }

    #[test]
    fn cancelling_a_slow_pull_stops_only_that_job() {
        let (eng, ops, _) = setup(&[]);
        eng.s().block = true;
        let pull = {
            let (ops, ck) = (ops.clone(), Ck { eng: eng.clone(), grants: HashSet::new(), cluster: Ok(()), built: Vec::new() });
            std::thread::spawn(move || submit(&ops, &ck, change(Verb::Pull, "cache", 0)))
        };
        {
            let (_s, late) = eng.cv.wait_timeout_while(eng.s(), std::time::Duration::from_secs(30), |s| s.entered < 1).unwrap();
            assert!(!late.timed_out(), "the job did not begin in 30 s");
        }
        let id = ops.list("chat-1")[0].id;
        ops.cancel(id, &me()).unwrap();
        let out = pull.join().unwrap().unwrap();
        assert_eq!(state(&out, "job"), "cancelled");
        assert_eq!(eng.gen("cache"), 0, "nothing was created");
    }

    #[test]
    fn a_refused_cluster_starts_nothing() {
        let (eng, ops, mut ck) = setup(&[]);
        ck.cluster = Err("a cluster needs 4 GB free; stop the shop stack or raise the cluster budget".into());
        let err = submit(&ops, &ck, change(Verb::ClusterStart, "kind", 0)).unwrap_err();
        assert!(err.contains("4 GB"), "{err}");
        assert!(eng.s().runs.is_empty() && ops.list("chat-1").is_empty());
    }

    #[test]
    fn a_failed_update_retries_the_last_good_image_once() {
        let (eng, ops, ck) = setup(&["api", "db"]);
        eng.s().fail.insert("update api".into());
        let mut c = change(Verb::Update, "api", 1);
        c.last_good = Some(format!("shop-api@{SHA}"));
        let out = submit(&ops, &ck, c.clone()).unwrap();
        assert_eq!((state(&out, "job"), state(&out, "fallback")), ("failed".to_string(), "succeeded".to_string()));
        assert!(!out.to_string().contains(&SHA[7..]), "pinned digest redacted");
        let again = submit(&ops, &ck, c).unwrap();
        assert_eq!(out, again);
        assert_eq!(eng.s().runs, ["update api", "up api"]);
        assert_eq!(eng.gen("db"), 1);
    }

    // --- production checks ---------------------------------------------------------------

    struct Fixed(Vec<agent_reads::Resource>);
    impl Feed for Fixed {
        fn resources(&self) -> Vec<agent_reads::Resource> {
            self.0.clone()
        }
        fn jobs(&self) -> Vec<agent_reads::Job> {
            Vec::new()
        }
        fn events(&self) -> Vec<agent_reads::Event> {
            Vec::new()
        }
    }

    fn big_pc() -> cluster::Facts {
        cluster::Facts { target: Target::current(), memory_bytes: 64 << 30, wsl_reason: None, wsl_version: Some(cluster::MIN_WSL_ROOTFUL) }
    }

    fn prod(feed: Option<Arc<dyn Feed>>, grants: Option<GrantStore>) -> ProdChecks {
        ProdChecks { feed: Box::new(move || feed.clone()), grants, facts: Box::new(big_pc) }
    }

    #[test]
    fn a_resource_missing_from_the_snapshot_has_generation_zero() {
        let row = |chat: &str, name: &str, generation: u64| agent_reads::Resource { owner_chat: chat.into(), name: name.into(), kind: "service".into(), generation, ..Default::default() };
        let ck = prod(Some(Arc::new(Fixed(vec![row("chat-1", "api", 4), row("chat-2", "web", 9)]))), None);
        let me = OwnerKey::new("chat-1", "shop");
        assert_eq!(ck.generation(&me, "api"), Ok(Generation(4)));
        assert_eq!(ck.generation(&me, "web"), Ok(Generation(0)), "another chat's web is not mine");
        assert_eq!(prod(None, None).generation(&me, "api"), Ok(Generation(0)), "no engine on this PC");
    }

    #[derive(Default)]
    struct Counting(std::sync::atomic::AtomicU32);
    impl inventory::Probe for Counting {
        fn state(&self) -> EngineState {
            EngineState::Sleeping
        }
        fn list(&self, _: &str) -> Result<Vec<inventory::Row>, String> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(Vec::new())
        }
    }

    #[test]
    fn the_checks_never_wake_a_sleeping_engine() {
        let probe = Arc::new(Counting::default());
        let inv = inventory::Inventory::new(probe.clone(), inventory::KINDS, Arc::new(|| 1_000u64));
        let ck = prod(Some(Arc::new(InventoryFeed(inv)) as Arc<dyn Feed>), None);
        let me = OwnerKey::new("chat-1", "shop");
        assert_eq!(ck.generation(&me, "web"), Ok(Generation(0)));
        let _ = ck.cluster(); // judged on local facts only
        assert!(!ck.grant(&me, "g1"));
        assert_eq!(probe.0.load(std::sync::atomic::Ordering::SeqCst), 0, "no listing, so nothing woke the engine");
    }

    #[test]
    fn a_grant_the_store_does_not_know_is_refused() {
        let me = OwnerKey::new("chat-1", "shop");
        let reg = fake_registry(Ok(()));
        reg.connect("shop", "registry.example", "shop/api", &registry::Secret::new("t-1")).unwrap();
        let ck = prod(None, Some(Box::new(move |owner, grant| reg.has_grant(owner, grant))));
        assert!(ck.grant(&me, "registry.example/shop/api"));
        assert!(!ck.grant(&me, "registry.example/shop/web"), "another repository");
        assert!(!ck.grant(&OwnerKey::new("chat-1", "other"), "registry.example/shop/api"), "another project");
        assert!(!prod(None, None).grant(&me, "registry.example/shop/api"), "no store");

        let down = fake_registry(Err("credential store locked".into()));
        let ck = prod(None, Some(Box::new(move |owner, grant| down.has_grant(owner, grant))));
        assert!(!ck.grant(&me, "registry.example/shop/api"), "a store that can't be read fails closed");
    }

    /// A vault in memory; `Err` makes every read fail like a locked credential store.
    struct MapVault(std::sync::Mutex<std::collections::HashMap<String, registry::Secret>>, Result<(), String>);
    impl registry::Vault for MapVault {
        fn put(&self, key: &str, value: &registry::Secret) -> Result<(), String> {
            self.0.lock().unwrap().insert(key.into(), value.clone());
            Ok(())
        }
        fn get(&self, key: &str) -> Result<Option<registry::Secret>, String> {
            self.1.clone()?;
            Ok(self.0.lock().unwrap().get(key).cloned())
        }
        fn remove(&self, key: &str) -> Result<(), String> {
            self.0.lock().unwrap().remove(key);
            Ok(())
        }
    }

    /// A registry that is never reached: grant checks read only the vault.
    struct NoClient;
    impl registry::Client for NoClient {
        fn manifest(&self, _: &registry::Reference, _: &str, _: Option<&registry::Secret>) -> Result<registry::Manifest, registry::PullError> {
            Err(registry::PullError::Offline)
        }
        fn pull(&self, _: &registry::Reference, _: &str, _: &str, _: Option<&registry::Secret>, _: Duration) -> Result<String, registry::PullError> {
            Err(registry::PullError::Offline)
        }
        fn cached(&self, _: &registry::Reference, _: Option<&str>) -> Option<String> {
            None
        }
    }

    fn fake_registry(reads: Result<(), String>) -> registry::Registry {
        let vault = MapVault(Default::default(), reads);
        registry::Registry::new(Box::new(NoClient), Box::new(vault), Box::new(|o: &OwnerKey| Some(o.sandbox.clone())), None)
    }

    #[test]
    fn a_small_pc_refuses_a_cluster_with_the_fix() {
        let small = ProdChecks { feed: Box::new(|| None), grants: None, facts: Box::new(|| cluster::Facts { memory_bytes: 4 << 30, ..big_pc() }) };
        assert_eq!(small.cluster(), Err(cluster::SMALL_PC.to_string()));
    }

    #[test]
    fn a_saved_clusters_budget_replaces_the_one_before() {
        set_clusters_budget(Row { memory_gb: 6.0, cores: 2 });
        assert_eq!(clusters_budget(), Row { memory_gb: 6.0, cores: 2 });
        set_clusters_budget(Row { memory_gb: 0.0, cores: 0 });
        assert_eq!(clusters_budget(), Row { memory_gb: 0.0, cores: 0 }, "a second save counts, not only the first");
    }

    // --- service jobs → podman ----------------------------------------------------------

    fn svc_job(args: &[&str], cwd: Option<&str>, env: &[(&str, &str)]) -> JobSpec {
        JobSpec {
            program: "service".into(),
            args: args.iter().map(|a| a.to_string()).collect(),
            cwd: cwd.map(str::to_string),
            env: env.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
            timeout: Duration::from_secs(60),
        }
    }

    fn shop() -> OwnerKey {
        OwnerKey::new("chat-1", "shop")
    }

    fn p() -> String {
        crate::sandbox::vm::stacks::project_name("chat-1", "shop")
    }

    /// A project folder the machine sees; nothing has to be there.
    fn folder() -> String {
        crate::sandbox::paths::root().join("chat-1").join("work").join("shop").to_string_lossy().into_owned()
    }

    /// A build step's own words, out of what `vm::build::start` put around them. Panics for a
    /// build that would start over the remote client or without its isolation.
    fn plain(args: &[String]) -> Vec<String> {
        let mut words: Vec<String> = if cfg!(windows) {
            assert_eq!(args[..2], ["machine", "ssh"], "{args:?}");
            let at = args[3].find("'podman' ").expect("podman in the machine's shell");
            args[3][at..].trim_matches('\'').split("' '").skip(1).map(String::from).collect()
        } else {
            args.to_vec()
        };
        assert_eq!(words.remove(1), "--isolation=oci", "{args:?}");
        words
    }

    #[test]
    fn every_verb_maps_to_podman_jobs() {
        let compose = |tail: &[&str]| [&["compose", "-p", p().as_str()][..], tail].concat().iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let one = |args: &[&str], cwd: Option<&str>| service_jobs(&svc_job(args, cwd, &[]), &shop()).unwrap();
        let cases: Vec<(Vec<JobSpec>, Vec<Vec<String>>)> = vec![
            (one(&["up", "db"], None), vec![compose(&["up", "-d", "--no-build", "--pull", "never", "db"])]),
            (one(&["start", "db"], None), vec![vec!["start".into(), "ducky-chat-1-db".into()]]),
            (one(&["stop", "db"], None), vec![vec!["stop".into(), "ducky-chat-1-db".into()]]),
            (one(&["restart", "ducky-chat-1-web"], None), vec![vec!["restart".into(), "ducky-chat-1-web".into()]]),
            (one(&["recover", "db"], None), vec![vec!["start".into(), "ducky-chat-1-db".into()]]),
            (one(&["update", "api"], None), vec![compose(&["up", "-d", "--no-build", "--pull", "never", "--force-recreate", "--no-deps", "api"])]),
            (one(&["down", "api"], None), vec![compose(&["rm", "--stop", "--force", "api"])]),
            (one(&["down", "shop"], None), vec![compose(&["down", "--remove-orphans"])]),
            (one(&["pull", "cache", "redis:7"], None), vec![vec!["pull".into(), "redis:7".into()]]),
        ];
        for (jobs, want) in cases {
            assert!(jobs.iter().all(|j| j.program == "podman" && j.timeout == Duration::from_secs(60)));
            assert_eq!(jobs.iter().map(|j| j.args.clone()).collect::<Vec<_>>(), want);
        }
        assert!(cases_flat_has_no_volume_flag(&one(&["down", "shop"], None)));

        let image = crate::sandbox::vm::build::image_name(&shop(), "api");
        let build = one(&["build", "api", "--no-cache"], Some(&folder()));
        assert_eq!(plain(&build[0].args), crate::sandbox::vm::build::build_args(&image, None, &in_vm(Path::new(&folder())).unwrap(), true));
        let rebuild = one(&["rebuild", "api", "--files", "Dockerfile"], Some(&folder()));
        assert_eq!(rebuild.len(), 2);
        assert_eq!(plain(&rebuild[0].args)[0], "build");
        assert_eq!(rebuild[1].args, compose(&["up", "-d", "--no-build", "--pull", "never", "--force-recreate", "--no-deps", "api"]));

        // The checked compose copy is read from stacks' store, never passed inline.
        let payload = r#"{"name":"shop","services":{"db":{"image":"postgres:17"}}}"#;
        let up = one(&["up", "db", payload], None);
        let f = up[0].args.iter().position(|a| a == "-f").expect("-f");
        assert!(up[0].args[f + 1].ends_with(".json") && !up[0].args.iter().any(|a| a.contains("postgres")));
        // ...and the store files `submit`'s payload under that same name, so compose can open it.
        let payload = json!({"name": "shop", "services": {"db": {"image": "postgres:17"}}}).to_string();
        let named = one(&["up", "db", &payload], None)[0].args[f + 1].clone();
        let dir = std::env::temp_dir().join(format!("ducky-checked-{}", std::process::id()));
        let stacks = crate::sandbox::vm::stacks::Stacks::open(&dir).unwrap();
        let stored = stacks.store_checked(&serde_json::from_str(&payload).unwrap()).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(named.ends_with(&format!("{stored}.json")), "the job opens {named}, the store wrote {stored}.json");

        // Verbs whose builder isn't podman arguments on main: refused, naming the verb.
        for args in [&["transfer", "img"][..], &["cluster-start", "kind"], &["create", "web"], &["build", "api"]] {
            let err = service_jobs(&svc_job(args, None, &[]), &shop()).unwrap_err();
            assert!(err.contains(args[0]), "{err}");
        }
    }

    fn cases_flat_has_no_volume_flag(jobs: &[JobSpec]) -> bool {
        jobs.iter().all(|j| !j.args.iter().any(|a| a == "-v" || a == "--volumes" || a == "--rmi"))
    }

    #[test]
    fn the_grant_never_reaches_the_arguments() {
        let env = [("DUCKY_REGISTRY_GRANT", "g-secret-7")];
        for args in [&["pull", "cache", "redis:7"][..], &["up", "db"], &["build", "api"]] {
            let jobs = service_jobs(&svc_job(args, Some(&folder()), &env), &shop()).unwrap();
            for j in &jobs {
                assert!(!j.args.iter().any(|a| a.contains("g-secret-7")), "{:?}", j.args);
                assert_eq!(j.env, vec![("DUCKY_REGISTRY_GRANT".to_string(), "g-secret-7".to_string())]);
            }
        }
    }

    /// `containers::service_steps` stand-in: records what it was asked, answers fixed steps.
    fn fake_steps(asked: &std::sync::Mutex<Vec<String>>) -> impl Fn(&OwnerKey, &str, &str, &str, &str) -> Result<Vec<Vec<String>>, String> + '_ {
        move |owner, project, verb, svc, image| {
            asked.lock().unwrap().push(format!("{}|{project}|{verb}|{svc}|{image}", owner.chat));
            let name = format!("ducky-c1-{svc}");
            let create = |c: &str| ["container", "create", "--name", c, "--pull=never", "sha256:abc"].map(String::from).to_vec();
            Ok(if verb == "create" {
                vec![create(&name), vec!["start".into(), name]]
            } else {
                let next = format!("{name}-next");
                vec![create(&next), vec!["stop".into(), name.clone()], vec!["rm".into(), "-f".into(), name.clone()], vec!["rename".into(), next, name.clone()], vec!["start".into(), name]]
            })
        }
    }

    #[test]
    fn a_create_from_an_image_becomes_podman_jobs() {
        let asked = std::sync::Mutex::new(Vec::new());
        let steps = fake_steps(&asked);
        let jobs = jobs_with(&svc_job(&["create", "api", "--image", "shop/api:dev"], None, &[]), &shop(), &steps).unwrap();
        assert_eq!(asked.lock().unwrap().as_slice(), ["chat-1|shop|create|api|shop/api:dev"], "scoped to the owner's project");
        assert_eq!(jobs.len(), 2);
        assert!(jobs.iter().all(|j| j.program == "podman" && j.timeout == Duration::from_secs(60)));
        assert_eq!(jobs[0].args[..2], ["container", "create"]);
        assert_eq!(jobs[1].args, ["start", "ducky-c1-api"]);

        let failing = |_: &OwnerKey, _: &str, _: &str, _: &str, _: &str| -> Result<Vec<Vec<String>>, String> { Err("shop/api:dev isn't in the cache".into()) };
        let err = jobs_with(&svc_job(&["rebuild", "api", "--image", "shop/api:dev"], None, &[]), &shop(), &failing).unwrap_err();
        assert_eq!(err, "shop/api:dev isn't in the cache", "service_steps' error passes through unchanged");
        assert!(jobs_with(&svc_job(&["create", "api", "--image"], None, &[]), &shop(), &steps).is_err(), "no image named");
    }

    /// A checked copy for `shop`: `api` builds from `work/api` (target dev, one build arg),
    /// `web` runs an image. Answers the payload and `api`'s context.
    fn built_payload(tag: &str) -> (PathBuf, String, String) {
        // In the sandboxes' folder: a build in the VM sees no other.
        let root = crate::sandbox::paths::ensure_root().unwrap().join(format!("ducky-ps-{tag}-{}", std::process::id()));
        let context = root.join("work").join("api");
        std::fs::create_dir_all(&context).unwrap();
        let context = context.to_string_lossy().into_owned();
        let model = json!({"name": "shop", "services": {
            "api": {"build": {"context": context, "dockerfile": "Dockerfile", "target": "dev", "args": {"MODE": "fast"}}},
            "web": {"image": "nginx:1.27"},
        }});
        let payload = compose_payload(&model, &root, &[], &shop(), &Value::Null, "").unwrap();
        (root, payload, context)
    }

    #[test]
    fn a_start_gets_the_files_links_to_models_and_the_chats_networks() {
        let source = json!({"services": {"web": {"models": {"llm": null}}, "gone": {"models": ["llm"]}}, "models": {"llm": {"model": "ai/smollm2"}}});
        let given = json!({"name": "shop", "services": {"web": {"image": "nginx:1.27"}}});
        let linked = with_model_links(&given, &source);
        assert_eq!((&linked["models"]["llm"]["model"], &linked["services"]["web"]["models"]), (&json!("ai/smollm2"), &json!({"llm": null})));
        assert!(linked["services"].get("gone").is_none(), "only services that run");
        assert_eq!(with_model_links(&given, &Value::Null), given);
        let root = std::env::temp_dir();
        let text = payload_with(&given, &root, &["team".to_string()], &shop(), |_, checked| Ok(checked.clone())).unwrap();
        let payload: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(payload["networks"]["ducky-net-team"]["external"], true);
        assert!(payload["services"]["web"]["networks"].get("ducky-net-team").is_some());
    }

    #[test]
    fn a_compose_change_labels_every_service_with_its_chat_and_names_a_build() {
        let (root, payload, _) = built_payload("owner");
        let model: Value = serde_json::from_str(&payload).unwrap();
        for svc in ["api", "web"] {
            assert_eq!(model["services"][svc]["labels"]["ducky.chat"], "chat-1", "{svc}: {model}");
        }
        assert_eq!(model["services"]["api"]["image"], build_image(&shop(), "api"));
        assert!(build_image(&shop(), "api").starts_with("localhost/ducky-"), "the chat's own build name");
        assert_eq!(model["services"]["api"]["pull_policy"], "never");
        assert_eq!(model["services"]["web"]["image"], "nginx:1.27", "an image service keeps its image");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_up_pulls_every_image_the_project_runs_but_never_a_built_one() {
        let (root, payload, _) = built_payload("pulls");
        assert_eq!(run_images(Some(&payload)), ["nginx:1.27"], "api is built, web pulls");
        assert!(run_images(None).is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_projects_buttons_act_through_its_compose_copy() {
        let (root, payload, _) = built_payload("buttons");
        let asked = std::sync::Mutex::new(Vec::new());
        let steps = fake_steps(&asked);
        for (verb, tail) in [("start", vec!["start", "web"]), ("stop", vec!["stop", "web"]), ("restart", vec!["restart", "web"]), ("down", vec!["rm", "--stop", "--force", "web"])] {
            let jobs = jobs_with(&svc_job(&[verb, "web", &payload], None, &[]), &shop(), &steps).unwrap();
            let args = &jobs[0].args;
            assert_eq!(args[..3], ["compose", "-p", p().as_str()], "{verb}: {args:?}");
            assert_eq!(args[3], "-f", "{verb}: the project's copy");
            assert_eq!(args[5..], tail, "{verb}");
        }
        assert_eq!(PROJECT_VERBS.len(), 8);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn work_past_its_wait_answers_what_stands_and_goes_on() {
        let quick = within(Duration::from_secs(5), || json!("done"), || json!("pending"));
        assert_eq!(quick, "done");
        let (sent, got) = std::sync::mpsc::channel();
        let slow = within(Duration::from_millis(50), move || {
            std::thread::sleep(Duration::from_millis(300));
            let _ = sent.send(());
            json!("done")
        }, || json!("pending"));
        assert_eq!(slow, "pending");
        got.recv_timeout(Duration::from_secs(5)).expect("the work went on after the answer");
    }

    #[test]
    fn a_build_service_is_built_before_its_up() {
        let (root, payload, context) = built_payload("build");
        let asked = std::sync::Mutex::new(Vec::new());
        let steps = fake_steps(&asked);
        let dockerfile = in_vm(&Path::new(&context).join("Dockerfile")).unwrap();
        let context = in_vm(Path::new(&context)).unwrap();
        let image = build_image(&shop(), "api");
        let want = ["build", "--pull=never", "-t", image.as_str(), "-f", dockerfile.as_str(), "--target=dev", "--build-arg=MODE=fast", context.as_str()];
        for verb in ["up", "update", "build"] {
            let jobs = jobs_with(&svc_job(&[verb, "api", &payload], None, &[]), &shop(), &steps).unwrap();
            assert_eq!(jobs.len(), 2, "{verb}: build, then up");
            assert_eq!(plain(&jobs[0].args), want, "{verb}");
            assert!(jobs[1].args.iter().any(|a| a == "up") && jobs[1].args.iter().any(|a| a == "--no-build"), "{verb}: {:?}", jobs[1].args);
        }
        // An image service: its `up` alone, as before.
        let jobs = jobs_with(&svc_job(&["up", "web", &payload], None, &[]), &shop(), &steps).unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].args[0], "compose");
        assert!(jobs_with(&svc_job(&["build", "web", &payload], None, &[]), &shop(), &steps).unwrap_err().contains("no build part"));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `api`'s build step in `payload` under `held`, in its own words.
    fn build_step(payload: &str, held: &Held) -> Vec<String> {
        plain(&jobs_held(&svc_job(&["up", "api", payload], None, &[]), &shop(), &no_image_steps, None, held).unwrap()[0].args)
    }

    #[test]
    fn a_compose_page_build_runs_in_the_vm() {
        use crate::sandbox::vm::{build::start, engine::Os, paths::MACHINE_ROOT};
        let (root, payload, _) = built_payload("in-vm");
        let own = folder();
        for (args, cwd) in [
            (&["up", "api", payload.as_str()][..], None),
            (&["update", "api", payload.as_str()][..], None),
            (&["build", "api", payload.as_str()][..], None),
            (&["build", "api"][..], Some(own.as_str())),
            (&["rebuild", "api", "--files", "Dockerfile"][..], Some(own.as_str())),
        ] {
            let step = jobs_recorded(&svc_job(args, cwd, &[]), &shop(), &no_image_steps, None).unwrap().remove(0);
            let words = plain(&step.args);
            assert_eq!(step.args, start(&crate::sandbox::vm::Machine::Shared, words.clone()), "{args:?}: the one way every build starts");
            if Os::current() == Os::Windows {
                assert!(words.last().unwrap().starts_with(MACHINE_ROOT), "{args:?}: a folder of the machine, not of the PC: {words:?}");
            }
            assert_ne!(words.last().unwrap(), ".", "{args:?}: the machine's shell is in no project folder");
        }
        // A folder the machine can't see builds nothing.
        if cfg!(windows) {
            assert!(jobs_recorded(&svc_job(&["build", "api"], Some(r"C:\elsewhere\shop"), &[]), &shop(), &no_image_steps, None).unwrap_err().contains("can't see"));
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `stacks::ready_model` for `owner` at `level`, as the app calls it.
    fn ready_at(owner: &OwnerKey, level: CapsLevel, given: &Value, checked: &Value) -> Result<Value, String> {
        crate::sandbox::vm::stacks::ready_model(&owner.chat, &owner.sandbox, Path::new("compose.yaml"), given, checked, level, 1024).map(|(ready, _)| ready)
    }

    #[test]
    fn the_page_and_the_tool_start_the_same_model() {
        use crate::sandbox::vm::stacks::{project_name, stack_up, Ctx, Images, Runner, Stacks};

        /// Compose that resolves to one model and keeps what `up` was handed.
        struct Compose(String, Mutex<Vec<Value>>);
        impl Runner for Compose {
            fn resolve(&self, _: &Path, _: &str) -> Result<String, String> {
                Ok(self.0.clone())
            }
            fn compose(&self, args: &[String], stdin: Option<&[u8]>, _: u64) -> Result<String, String> {
                if args.iter().any(|a| a == "up") {
                    self.1.lock().unwrap().push(serde_json::from_slice(stdin.unwrap()).unwrap());
                }
                Ok(String::new())
            }
            fn volume_create(&self, _: &str, _: &str, _: &str) -> Result<(), String> {
                Ok(())
            }
        }
        struct Here;
        impl Images for Here {
            fn missing(&self, _: &[String]) -> Result<Vec<String>, String> {
                Ok(Vec::new())
            }
            fn pull(&self, _: &[String]) -> Result<(), String> {
                Ok(())
            }
        }

        // A chat of its own: nothing is saved for it on this PC.
        let owner = OwnerKey::new(crate::api::uuid4(), "shop");
        let dir = std::env::temp_dir().join(format!("ducky-ps-same-{}", owner.chat));
        let sandbox = dir.join("sandbox");
        std::fs::create_dir_all(sandbox.join("work")).unwrap();
        std::fs::write(sandbox.join("work").join("compose.yaml"), "services: {}\n").unwrap();
        let model = json!({"name": project_name(&owner.chat, "shop"), "services": {
            "web": {"image": "nginx:1.27", "mem_limit": "512m", "ports": [{"mode": "ingress", "target": 80, "published": "8080", "protocol": "tcp"}]},
            "db": {"image": "postgres:16", "cpus": 0.5},
        }});

        for level in [CapsLevel::Each, CapsLevel::Total, CapsLevel::Watched] {
            let (me, feed, previews) = (agent_reads::Caller { chat: owner.chat.clone(), project: "p".into() }, Fixed(Vec::new()), agent_actions::Previews::default());
            let (volumes, stacks) = (crate::sandbox::volumes::Volumes::in_memory(), Stacks::open(dir.join(format!("{level:?}"))).unwrap());
            let runner = Compose(model.to_string(), Mutex::default());
            let ctx = Ctx { me: &me, sandbox: &sandbox, feed: &feed, previews: &previews, volumes: &volumes, stacks: &stacks, runner: &runner, images: &Here, caps: level, cap_mb: 1024, now_ms: 1_000_000 };
            let first = stack_up(&ctx, "work/compose.yaml", "shop", "");
            let done = stack_up(&ctx, "work/compose.yaml", "shop", first["revision"].as_str().unwrap_or_else(|| panic!("{first}")));
            assert_eq!(done["ok"], true, "{done}");
            let tool = runner.1.lock().unwrap().pop().expect("an up ran");

            let page = payload_with(&model, &sandbox.join("work"), &[], &owner, |given, checked| ready_at(&owner, level, given, checked)).unwrap();
            assert_eq!(serde_json::from_str::<Value>(&page).unwrap(), tool, "{level:?}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_rebuild_keeps_the_walls() {
        let (root, first, context) = built_payload("walls");
        let owner = OwnerKey::new(crate::api::uuid4(), "shop");
        let model = json!({"name": "shop", "services": {"api": {"build": {"context": context}}, "web": {"image": "nginx:1.27"}}});
        // What a start under a rule leaves in the ledger: caps, a device, the gate's network.
        let copy = payload_with(&model, &root, &[], &shop(), |given, checked| {
            let mut ready = ready_at(&owner, CapsLevel::Each, given, checked)?;
            ready["services"]["api"]["devices"] = json!(["/dev/fuse"]);
            ready["networks"] = json!({"ducky-out-1a2b": {"external": true, "name": "ducky-out-1a2b"}});
            Ok(ready)
        })
        .unwrap();
        let file = |verb: &str| {
            let jobs = jobs_recorded(&svc_job(&[verb, "api", &copy], None, &[]), &shop(), &no_image_steps, None).unwrap();
            let args = &jobs.last().unwrap().args;
            args[args.iter().position(|a| a == "-f").expect("the project's copy") + 1].clone()
        };
        // The very file the start ran, so all that is in it.
        assert_eq!(file("build"), file("up"));
        assert_eq!(file("update"), file("up"));
        let kept: Value = serde_json::from_str(&copy).unwrap();
        assert_eq!((&kept["services"]["api"]["cpus"], &kept["services"]["api"]["devices"]), (&json!(1.0), &json!(["/dev/fuse"])));

        // A copy from before the rule, or behind another network, starts nothing.
        let flags = |gate: &str| ["--device", "/dev/fuse", "--network", gate].map(String::from);
        assert!(behind_gate(&copy, &flags("ducky-out-1a2b")));
        assert!(!behind_gate(&copy, &flags("ducky-out-9")));
        assert!(!behind_gate(&first, &flags("ducky-out-1a2b")));
        assert!(behind_gate(&first, &[]), "no rule");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_preview_names_its_binds_as_this_pc_does() {
        let root = crate::sandbox::paths::root();
        let given = json!({"services": {"web": {"volumes": [
            {"type": "bind", "source": "/ducky/data/c/work/src", "target": "/src"},
            {"type": "bind", "source": "/ducky/database", "target": "/x"},
            {"type": "volume", "source": "/ducky/data", "target": "/y"}]}},
            "secrets": {"key": {"file": "/ducky/data/c/key.txt"}}});
        let back = on_this_pc(&given);
        if cfg!(windows) {
            let volumes = &back["services"]["web"]["volumes"];
            assert_eq!(Path::new(volumes[0]["source"].as_str().unwrap()), root.join("c").join("work").join("src"));
            assert_eq!((&volumes[1]["source"], &volumes[2]["source"]), (&json!("/ducky/database"), &json!("/ducky/data")));
            assert_eq!(Path::new(back["secrets"]["key"]["file"].as_str().unwrap()), root.join("c").join("key.txt"));
        } else {
            assert_eq!(back, given);
        }
    }

    #[test]
    fn a_compose_build_obeys_the_network_rule() {
        let (root, payload, context) = built_payload("net-rule");
        let helper = BuildNetwork::Helper("/run/user/1000/netns/gate".into());
        let closed = ["--network=none"];
        for (network, dns, want) in [
            (&helper, Some("10.213.0.2"), &["--network=ns:/run/user/1000/netns/gate", "--dns=10.213.0.2"][..]),
            (&helper, None, &closed[..]),
            (&BuildNetwork::None, None, &closed[..]),
        ] {
            let (held, _file) = held_by(network, dns, "FROM alpine\nRUN curl https://example.com\n").unwrap();
            let args = build_step(&payload, &held);
            assert_eq!(args.last(), Some(&in_vm(Path::new(&context)).unwrap()), "{args:?}");
            assert_eq!(args[args.len() - 1 - want.len()..args.len() - 1], *want, "right ahead of the folder");
            assert_eq!(args.iter().filter(|a| a.starts_with("--network")).count(), 1, "{args:?}");
            // The build of the job's own folder is no way around it.
            let own = plain(&jobs_held(&svc_job(&["build", "api"], Some(&folder()), &[]), &shop(), &no_image_steps, None, &held).unwrap()[0].args);
            assert!(want.iter().all(|flag| own.iter().any(|a| a == flag)), "{own:?}");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_compose_build_uses_the_checked_file() {
        let (root, payload, context) = built_payload("checked-file");
        let own = Path::new(&context).join("Dockerfile");
        std::fs::write(&own, "FROM alpine\n").unwrap();
        let (held, file) = held_by(&BuildNetwork::None, None, &dockerfile_text(&own).unwrap()).unwrap();
        // Another one by the time Podman reads it.
        std::fs::write(&own, "FROM alpine\nADD https://example.com/x /x\n").unwrap();
        let args = build_step(&payload, &held);
        let named: Vec<&String> = args.iter().enumerate().filter(|(at, _)| *at > 0 && args[at - 1] == "-f").map(|(_, a)| a).collect();
        assert_eq!(named, [held.dockerfile.as_ref().unwrap()], "one Dockerfile, the checked one");
        let file = file.unwrap();
        let path = file.0.clone();
        assert!(!path.starts_with(&root), "out of the sandbox's reach");
        let running = StepFiles;
        keep_for_job(file);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "FROM alpine\n", "still there once the steps are made");
        drop(running);
        assert!(!path.exists(), "gone with its job");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A checked copy whose `api` builds with `keys` beside its context, and `base` without any.
    fn keyed_payload(keys: Value) -> String {
        let mut build = json!({"context": folder()});
        build.as_object_mut().unwrap().extend(keys.as_object().unwrap().clone());
        json!({"name": "shop", "services": {"api": {"build": build}, "base": {"build": {"context": folder()}}, "web": {"image": "nginx:1.27"}}}).to_string()
    }

    #[test]
    fn every_build_key_of_a_service_reaches_its_build() {
        let payload = keyed_payload(json!({
            "dockerfile_inline": "FROM alpine\n", "no_cache": true, "pull": true, "network": "none", "shm_size": "268435456",
            "secrets": [{"source": "npm"}], "ssh": ["default"], "cache_from": ["ghcr.io/me/shop-cache"], "platforms": ["linux/arm64", "linux/amd64"],
            "labels": {"team": "web"}, "tags": ["app:dev"], "ulimits": {"nproc": 100, "nofile": {"soft": 1024, "hard": 2048}},
            "additional_contexts": {"assets": "docker-image://alpine:3"}, "extra_hosts": ["api.example=93.184.216.34"],
        }));
        let build = service_build(Some(&payload), &shop(), "api").unwrap();
        assert_eq!((build.inline.as_deref(), build.no_cache), (Some("FROM alpine\n"), true));
        let mut ulimits = build.options.ulimits.clone();
        ulimits.sort();
        assert_eq!(ulimits, ["nofile=1024:2048", "nproc=100:100"]);
        let want = Options {
            secrets: vec!["npm".into()], ssh: Some("default".into()), cache_repo: Some("ghcr.io/me/shop-cache".into()),
            platforms: vec!["linux/arm64".into(), "linux/amd64".into()], labels: BTreeMap::from([("team".into(), "web".into())]),
            contexts: BTreeMap::from([("assets".into(), "docker-image://alpine:3".into())]), tags: vec!["app:dev".into()], pull: true,
            add_host: vec!["api.example=93.184.216.34".into()], shm_size: Some("268435456".into()), ulimits: build.options.ulimits.clone(),
            network: Some("none".into()), ..Options::default()
        };
        assert_eq!(build.options, want);
        // The builder takes them in these shapes, and `none` stays closed.
        let mut options = build.options.clone();
        options.contexts.clear();
        // Where a cache repository is off it is refused, and the other keys go on.
        if let Some(later) = super::super::platform_notice::on_this_pc::sentence("build_cache") {
            assert_eq!(super::super::vm::build::option_args(&options, "chat-1", &Default::default()).unwrap_err(), later);
            options.cache_repo = None;
        }
        let flags = super::super::vm::build::option_args(&options, "chat-1", &Default::default()).unwrap();
        for flag in ["--network=none", "--shm-size=268435456", "--ulimit=nofile=1024:2048", "team=web", "--add-host=api.example:93.184.216.34"] {
            assert!(flags.iter().any(|a| a == flag), "{flag} in {flags:?}");
        }
        // Its other tags follow the build, and a build without keys has none of this.
        let jobs = jobs_with(&svc_job(&["up", "api", &payload], None, &[]), &shop(), &no_image_steps).unwrap();
        assert!(plain(&jobs[0].args).iter().any(|a| a == "--no-cache"));
        assert_eq!(jobs[1].args, ["tag".to_string(), build_image(&shop(), "api"), crate::sandbox::vm::build::image_name(&shop(), "app:dev")]);
        assert_eq!(service_build(Some(&payload), &shop(), "base").unwrap().options, Options::default());
    }

    #[test]
    fn a_service_is_built_after_the_one_it_builds_on() {
        let on = |name: &str| keyed_payload(json!({"additional_contexts": {"base": format!("service:{name}")}}));
        let payload = on("base");
        assert_eq!(build_order(Some(&payload), &shop(), "api").unwrap(), ["base", "api"]);
        assert_eq!(build_order(Some(&payload), &shop(), "base").unwrap(), ["base"], "never one nobody asked for");
        assert!(build_order(Some(&payload), &shop(), "web").unwrap().is_empty());
        assert!(build_order(Some(&on("web")), &shop(), "api").unwrap_err().contains("no service 'web' with a build"));
        let held = Held { first: vec![("base".into(), Held::default())], ..Held::default() };
        let jobs = jobs_held(&svc_job(&["up", "api", &payload], None, &[]), &shop(), &no_image_steps, None, &held).unwrap();
        let built: Vec<String> = jobs[..2].iter().map(|job| plain(&job.args)[3].clone()).collect();
        assert_eq!(built, [build_image(&shop(), "base"), build_image(&shop(), "api")]);
        assert_eq!(jobs.len(), 3);
    }

    #[test]
    fn a_service_build_carries_a_mark_a_cancel_finds() {
        let held = Held { marker: Some(next_marker(&shop())), ..Held::default() };
        let payload = keyed_payload(json!({}));
        let jobs = jobs_held(&svc_job(&["up", "api", &payload], None, &[]), &shop(), &no_image_steps, None, &held).unwrap();
        let stop = crate::sandbox::vm::build::stop_job(&crate::sandbox::vm::Machine::Shared, &jobs[0]).expect("the build has its stop");
        assert!(stop.args.last().unwrap().contains(held.marker.as_deref().unwrap()));
        assert!(crate::sandbox::vm::build::stop_job(&crate::sandbox::vm::Machine::Shared, &jobs[1]).is_none(), "compose is no build");
        assert_ne!(next_marker(&shop()), next_marker(&shop()));
    }

    #[test]
    fn a_service_is_built_for_the_one_platform_it_runs_on() {
        let both = ["linux/arm64", "linux/amd64"].map(String::from);
        assert!(one_platform(&both, "linux/amd64").is_empty(), "the VM's own needs no word");
        assert_eq!(one_platform(&both[..1], "linux/amd64"), ["linux/arm64"]);
    }

    #[test]
    fn a_project_without_a_rule_builds_as_before() {
        let (root, payload, _) = built_payload("no-rule");
        let (held, file) = held_by(&BuildNetwork::Open, None, "FROM alpine\n").unwrap();
        assert_eq!(held, Held::default());
        assert!(file.is_none(), "nothing is written");
        let args = build_step(&payload, &held);
        assert!(!args.iter().any(|a| a.starts_with("--network") || a.starts_with("--dns")), "{args:?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_compose_service_is_capped() {
        let root = std::env::temp_dir();
        let owner = OwnerKey::new(crate::api::uuid4(), "shop");
        let model = json!({"name": "shop", "services": {"web": {"image": "nginx:1.27", "mem_limit": "512m"}, "db": {"image": "postgres:16"}}});
        let services = |level: CapsLevel| -> Value {
            let text = payload_with(&model, &root, &[], &owner, |given, checked| ready_at(&owner, level, given, checked)).unwrap();
            serde_json::from_str::<Value>(&text).unwrap()["services"].take()
        };
        let each = services(CapsLevel::Each);
        for name in ["web", "db"] {
            assert_eq!(each[name]["cpus"], 1.0, "{name}");
            assert!(each[name]["pids_limit"].as_u64().is_some_and(|n| n > 0), "{name}");
            assert!(!each[name]["mem_limit"].is_null(), "{name}");
            assert_eq!(each[name]["memswap_limit"], each[name]["mem_limit"], "{name}: no swap beyond its memory");
        }
        assert_eq!(services(CapsLevel::Total)["web"]["cpus"], 1.0);
        // The engine refuses a capped container there; the watchdog holds it.
        let watched = services(CapsLevel::Watched);
        assert!(watched["web"]["mem_limit"].is_null() && watched["web"]["cpus"].is_null(), "{watched}");
    }

    #[test]
    fn what_the_project_allows_reaches_the_payload_and_a_refusal_stops_it() {
        let root = std::env::temp_dir();
        let model = json!({"name": "shop", "services": {"web": {"image": "nginx:1.27"}}});
        let text = payload_with(&model, &root, &[], &shop(), |_, checked| {
            let mut ready = checked.clone();
            ready["services"]["web"]["devices"] = json!(["/dev/fuse"]);
            Ok(ready)
        })
        .unwrap();
        assert_eq!(serde_json::from_str::<Value>(&text).unwrap()["services"]["web"]["devices"], json!(["/dev/fuse"]));
        assert_eq!(payload_with(&model, &root, &[], &shop(), |_, _| Err("The gate is not up.".into())), Err("The gate is not up.".to_string()));
    }

    #[test]
    fn a_rebuild_keeps_the_grant_out_of_the_arguments() {
        let asked = std::sync::Mutex::new(Vec::new());
        let steps = fake_steps(&asked);
        let env = [("DUCKY_REGISTRY_GRANT", "g-secret-7")];
        let jobs = jobs_with(&svc_job(&["rebuild", "api", "--image", "registry.example/shop/api:2"], Some("/sandbox/work/shop"), &env), &shop(), &steps).unwrap();
        assert_eq!(jobs.len(), 5);
        for j in &jobs {
            assert!(!j.args.iter().any(|a| a.contains("g-secret-7")), "{:?}", j.args);
            assert_eq!(j.env, vec![("DUCKY_REGISTRY_GRANT".to_string(), "g-secret-7".to_string())]);
            assert_eq!(j.cwd.as_deref(), Some("/sandbox/work/shop"));
        }
    }

    #[test]
    fn an_unknown_verb_is_refused() {
        for args in [&["exec", "db", "sh"][..], &["down -v", "db"], &["rm", "db"]] {
            let err = service_jobs(&svc_job(args, None, &[]), &shop()).unwrap_err();
            assert!(err.contains(args[0]), "{err}");
        }
        assert!(service_jobs(&svc_job(&["stop", "--all"], None, &[]), &shop()).is_err(), "a flag is not a service");
        let mut not_service = svc_job(&["stop", "db"], None, &[]);
        not_service.program = "podman".into();
        assert!(service_jobs(&not_service, &shop()).is_err());
    }

    #[test]
    fn two_projects_with_a_db_each_stop_their_own() {
        // Each stack's checked copy (what with_ledger_copy appends) and its own compose project.
        let main = r#"{"name":"fx-main","services":{"db":{"image":"python"}}}"#;
        let copy = r#"{"name":"fx-copy","services":{"db":{"image":"python"}}}"#;
        use crate::sandbox::vm::stacks::project_name;
        let stop = |owner: &OwnerKey, payload: &str| service_jobs(&svc_job(&["stop", "db", payload], None, &[]), owner).unwrap().remove(0).args;
        let (a, b) = (stop(&OwnerKey::new("chat-1", "fx-main"), main), stop(&OwnerKey::new("chat-1", "fx-copy"), copy));
        assert_eq!(a[..3], ["compose", "-p", project_name("chat-1", "fx-main").as_str()], "{a:?}");
        assert_eq!(b[..3], ["compose", "-p", project_name("chat-1", "fx-copy").as_str()], "{b:?}");
        assert_eq!((&a[3], &b[3]), (&"-f".to_string(), &"-f".to_string()));
        assert_ne!(a[4], b[4], "each project's own checked copy");
        assert_eq!((&a[5..], &b[5..]), (&["stop".to_string(), "db".into()][..], &["stop".to_string(), "db".into()][..]));
    }

    #[test]
    fn only_an_image_rebuild_has_an_undo_and_it_keeps_the_jobs_cwd_and_env() {
        let env = [("DUCKY_REGISTRY_GRANT", "g-secret-7")];
        let undo = undo_jobs(&svc_job(&["rebuild", "api", "--image", "shop/api:2"], Some("/sandbox/work/shop"), &env), &shop());
        let args: Vec<_> = undo.iter().map(|j| j.args.clone()).collect();
        assert_eq!(args, crate::sandbox::containers::rebuild_undo(&shop(), "api"));
        for j in &undo {
            assert_eq!((j.program.as_str(), j.cwd.as_deref()), ("podman", Some("/sandbox/work/shop")));
            assert_eq!(j.env, vec![("DUCKY_REGISTRY_GRANT".to_string(), "g-secret-7".to_string())]);
        }
        for args in [&["rebuild", "api", "--files", "Dockerfile"][..], &["create", "api", "--image", "shop/api:2"], &["stop", "api"], &["rebuild", "-x", "--image", "a"]] {
            assert!(undo_jobs(&svc_job(args, None, &[]), &shop()).is_empty(), "{args:?}");
        }
    }

    #[test]
    fn an_agents_stop_reaches_only_its_owners_service() {
        let a = service_jobs(&svc_job(&["stop", "db"], None, &[]), &OwnerKey::new("chat-a", "shop")).unwrap();
        let b = service_jobs(&svc_job(&["stop", "db"], None, &[]), &OwnerKey::new("chat-b", "shop")).unwrap();
        assert_eq!(a.len(), 1);
        assert_eq!(a[0].args, ["stop", "ducky-chat-a-db"]);
        assert_eq!(b[0].args, ["stop", "ducky-chat-b-db"], "same service name, other chat: its own container");
        // Another chat's full container name never reaches that container.
        let other = service_jobs(&svc_job(&["restart", "ducky-chat-b-db"], None, &[]), &OwnerKey::new("chat-a", "shop")).unwrap();
        assert_eq!(other[0].args, ["restart", "ducky-chat-a-ducky-chat-b-db"]);
        for verb in ["start", "stop", "restart"] {
            let jobs = service_jobs(&svc_job(&[verb, "web"], None, &[]), &OwnerKey::new("chat-a", "shop")).unwrap();
            assert!(!jobs.iter().any(|j| j.args.iter().any(|a| a == "compose")), "{verb}: plain podman, never compose");
        }
    }

    // --- recorded service builds -----------------------------------------------------------

    #[allow(clippy::disallowed_methods)] // a test's own temp folder
    fn recording(name: &str) -> Recording {
        let dir = std::env::temp_dir().join(format!("ducky-service-build-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Recording { index: dir.join("index.json"), engine_id: "vm-1".into() }
    }

    fn image_records(at: &Recording) -> Vec<crate::sandbox::resources::Record> {
        crate::sandbox::resources::Index::load(&at.index).unwrap().records
    }

    fn no_image_steps(_: &OwnerKey, _: &str, _: &str, _: &str, _: &str) -> Result<Vec<Vec<String>>, String> {
        Ok(Vec::new())
    }

    #[test]
    fn a_service_build_carries_the_label_and_both_tags() {
        use crate::sandbox::resources::{Kind, State};
        use crate::sandbox::vm::build::{build_args, confirm_reported, image_name};
        let at = recording("argv");
        let folder = folder();
        let seen = in_vm(Path::new(&folder)).unwrap();
        let jobs = jobs_recorded(&svc_job(&["build", "api"], Some(&folder), &[]), &shop(), &no_image_steps, Some(&at)).unwrap();
        let records = image_records(&at);
        assert_eq!(records.len(), 1);
        let record = &records[0];
        assert_eq!((record.kind, record.state, record.display.as_str()), (Kind::Image, State::Intent, "api"));
        assert_eq!((record.owner.engine.as_str(), record.owner.chat.as_str(), record.owner.project.as_str()), ("vm-1", "chat-1", "shop"));

        // The service's own tag is still the first one: `up` runs it.
        let service_tag = image_name(&shop(), "api");
        let label = format!("{}={}", crate::sandbox::storage::TOKEN_LABEL, record.token);
        assert_eq!(jobs.len(), 1);
        assert_eq!(plain(&jobs[0].args), ["build", "--pull=never", "-t", service_tag.as_str(), "--label", label.as_str(), "-t", record.name.as_str(), seen.as_str()]);
        assert_eq!(jobs[0].cwd.as_deref(), Some(folder.as_str()));

        // A failed build never produced the image: nothing reports it, the record stays an intent.
        assert_eq!(confirm_reported(&at, &[]), Ok(0));
        assert_eq!(image_records(&at)[0].state, State::Intent);
        // A successful one: the engine reports the reserved name with the token, and it turns Ready.
        assert_eq!(confirm_reported(&at, &[(record.name.clone(), record.token.clone(), "sha-1".to_string())]), Ok(1));
        let ready = &image_records(&at)[0];
        assert_eq!((ready.state, ready.id.as_deref()), (State::Ready, Some("sha-1")));

        // Unrecorded (no index passed): the argv as before.
        let unrecorded = jobs_recorded(&svc_job(&["build", "api"], Some(&folder), &[]), &shop(), &no_image_steps, None).unwrap();
        assert_eq!(plain(&unrecorded[0].args), build_args(&service_tag, None, &seen, false));
    }

    #[test]
    #[allow(clippy::disallowed_methods)] // damages the test's own index file
    fn a_rebuild_from_files_is_recorded_and_a_damaged_index_still_builds() {
        let at = recording("rebuild");
        let job = svc_job(&["rebuild", "api", "--files", "Dockerfile"], Some(&folder()), &[]);
        let jobs = jobs_recorded(&job, &shop(), &no_image_steps, Some(&at)).unwrap();
        assert_eq!(jobs.len(), 2);
        assert!(plain(&jobs[0].args).iter().any(|a| a.starts_with("ducky.token=")), "{:?}", jobs[0].args);
        assert!(!jobs[1].args.iter().any(|a| a.starts_with("ducky.token=")), "only the build carries the label");
        assert_eq!(image_records(&at).len(), 1);
        // No build, no record.
        jobs_recorded(&svc_job(&["stop", "api"], None, &[]), &shop(), &no_image_steps, Some(&at)).unwrap();
        assert!(jobs_recorded(&svc_job(&["build", "api"], None, &[]), &shop(), &no_image_steps, Some(&at)).is_err(), "no project folder");
        assert_eq!(image_records(&at).len(), 1);

        std::fs::write(&at.index, "{nope").unwrap();
        let unrecorded = jobs_recorded(&job, &shop(), &no_image_steps, Some(&at)).unwrap();
        let image = crate::sandbox::vm::build::image_name(&shop(), "api");
        assert_eq!(plain(&unrecorded[0].args), crate::sandbox::vm::build::build_args(&image, None, &in_vm(Path::new(&folder())).unwrap(), false));
    }

    // --- inspection ----------------------------------------------------------------------

    struct FakePodman {
        calls: Arc<Mutex<Vec<Vec<String>>>>,
        doc: String,
    }

    impl Podman for FakePodman {
        fn stream(&self, args: &[&str]) -> Result<Box<dyn Read>, String> {
            self.calls.lock().unwrap().push(args.iter().map(|a| a.to_string()).collect());
            let body = match args {
                ["container", "inspect", ..] => self.doc.clone().into_bytes(),
                ["top", ..] => b"PID   COMMAND\n1     nginx: master process\n7     nginx: worker\n".to_vec(),
                ["cp", src, "-"] if src.ends_with(":/gone") => return Err("Error: could not find /gone".into()),
                ["cp", src, "-"] if src.ends_with("/etc/motd") => tar(&[("motd", b'0', b"hello order 42")]),
                ["cp", ..] => tar(&[("etc/", b'5', b""), ("etc/motd", b'0', b"hello"), ("etc/ssl/", b'5', b""), ("etc/ssl/cert.pem", b'0', b"x"), ("etc/rc", b'2', b"")]),
                _ => Vec::new(),
            };
            Ok(Box::new(Cursor::new(body)))
        }
    }

    fn tar(entries: &[(&str, u8, &[u8])]) -> Vec<u8> {
        let mut t = Vec::new();
        for (name, flag, data) in entries {
            let mut h = [0u8; 512];
            h[..name.len()].copy_from_slice(name.as_bytes());
            h[124..136].copy_from_slice(format!("{:011o}\0", data.len()).as_bytes());
            h[156] = *flag;
            if *flag == b'2' {
                h[157..166].copy_from_slice(b"/etc/motd");
            }
            t.extend_from_slice(&h);
            t.extend_from_slice(data);
            t.extend(vec![0u8; (padded(data.len() as u64) as usize) - data.len()]);
        }
        t.extend(vec![0u8; 1024]);
        t
    }

    const ID: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    fn podman(ready: bool) -> (PodmanInspect, Arc<Mutex<Vec<Vec<String>>>>) {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let fake = FakePodman { calls: calls.clone(), doc: format!(r#"[{{"Id":"{ID}","State":{{"Status":"exited"}}}}]"#) };
        let state = if ready { EngineState::Ready } else { EngineState::Sleeping };
        (PodmanInspect { podman: Box::new(fake), engine_id: "podman-1".into(), state: Box::new(move || state.clone()) }, calls)
    }

    #[test]
    fn the_inspect_engine_has_no_write_call() {
        use inspect::Engine as _;
        let (eng, calls) = podman(true);
        let ticket = inspect::SELECTIONS.select("project-services-test");
        assert_eq!(eng.inspect(ID).unwrap().unwrap()["Id"], ID);
        assert_eq!(eng.processes(ID, 10).unwrap().iter().map(|p| p.pid).collect::<Vec<_>>(), [1, 7]);
        let names: Vec<String> = eng.list(ID, "/etc", 10).unwrap().into_iter().map(|n| n.name).collect();
        assert_eq!(names, ["motd", "ssl", "rc"], "direct children only");
        assert_eq!(eng.stat(ID, "/etc/motd").unwrap().unwrap().size, 14);
        assert_eq!(eng.read(ID, "/etc/motd", 5, &ticket).unwrap(), b"hello");
        assert!(eng.stat(ID, "/gone").unwrap().is_none());
        assert!(eng.inspect("aaaa").is_err(), "a prefix is not an exact id");
        for argv in calls.lock().unwrap().iter() {
            let ok = matches!(argv.iter().map(String::as_str).collect::<Vec<_>>().as_slice(), ["container", "inspect", ..] | ["top", ..])
                || (argv[0] == "cp" && argv.len() == 3 && argv[1].starts_with(ID) && argv[2] == "-");
            assert!(ok, "not a read: {argv:?}");
        }
        assert!(eng.call(&["exec", ID, "sh"]).is_err() && eng.call(&["cp", "-", &format!("{ID}:/etc")]).is_err());
    }

    /// Answers `cp <id>:<path> -` with `says(path)`: an archive, or Podman's error.
    struct Archives(Box<dyn Fn(&str) -> Result<Vec<u8>, String> + Send + Sync>);

    impl Podman for Archives {
        fn stream(&self, args: &[&str]) -> Result<Box<dyn Read>, String> {
            let ["cp", src, "-"] = args else { return Ok(Box::new(Cursor::new(Vec::new()))) };
            let path = src.split_once(':').map_or("", |(_, p)| p);
            (self.0)(path).map(|body| Box::new(Cursor::new(body)) as Box<dyn Read>)
        }
    }

    fn archives(says: impl Fn(&str) -> Result<Vec<u8>, String> + Send + Sync + 'static) -> PodmanInspect {
        PodmanInspect { podman: Box::new(Archives(Box::new(says))), engine_id: "podman-1".into(), state: Box::new(|| EngineState::Ready) }
    }

    #[test]
    fn a_running_containers_root_and_etc_list_their_folders() {
        use inspect::Engine as _;
        let names = |eng: &PodmanInspect, path: &str| eng.list(ID, path, 50).unwrap().into_iter().map(|n| n.name).collect::<Vec<_>>();
        // The root as `./…` (the `./` dropped by the reader) and with no entry for `/` itself.
        let dotted = archives(|_| Ok(tar(&[("./", b'5', b""), ("./bin/", b'5', b""), ("./bin/sh", b'0', b"#!"), ("./etc/", b'5', b""), ("./etc/nginx/", b'5', b"")])));
        assert_eq!(names(&dotted, "/"), ["bin", "etc"]);
        let bare = archives(|_| Ok(tar(&[("bin/", b'5', b""), ("bin/sh", b'0', b"#!"), ("etc/", b'5', b""), ("etc/nginx/nginx.conf", b'0', b"x")])));
        assert_eq!(names(&bare, "/"), ["bin", "etc"]);
        // nginx's folder: its own entry first, then its children, never grandchildren.
        let nginx = archives(|path| match path {
            "/etc/nginx" => Ok(tar(&[("nginx/", b'5', b""), ("nginx/nginx.conf", b'0', b"events {}"), ("nginx/conf.d/", b'5', b""), ("nginx/conf.d/default.conf", b'0', b"x")])),
            "/bin" => Ok(tar(&[("bin/", b'5', b"")])),
            "/bin/sh" => Ok(tar(&[("sh", b'0', b"#!")])),
            _ => Err(format!("Error: copying from container: \"{path}\": stat {path}: no such file or directory")),
        });
        assert_eq!(names(&nginx, "/etc/nginx"), ["nginx.conf", "conf.d"]);
        // `has_shell` walks /bin then /bin/sh through `stat`.
        assert!(nginx.stat(ID, "/bin/sh").unwrap().unwrap().kind == NodeKind::File);
        // A path that is not there is still missing.
        assert!(nginx.stat(ID, "/gone").unwrap().is_none());
        // Podman failing for another reason is that reason, never "no such file or folder".
        let unreachable = archives(|_| Err("Error: unable to connect to Podman socket: connection \"m\" not found".into()));
        let err = match unreachable.stat(ID, "/etc") {
            Err(e) => e.to_string(),
            Ok(found) => panic!("an unreachable engine answered found={}", found.is_some()),
        };
        assert!(err.contains("unable to connect"), "{err}");
        assert!(!missing("Error: no such container abc") && missing("stat /x: no such file or directory"));
    }

    #[test]
    fn a_host_side_stdout_error_is_an_engine_error_and_windows_reads_through_the_machine() {
        use inspect::Engine as _;
        let host = "Error: \"/dev/stdout\" could not be found on the host: no such file or directory";
        assert!(!missing(host));
        let eng = archives(move |_| Err(host.into()));
        let err = match eng.list(ID, "/etc/nginx", 50) {
            Err(e) => e.to_string(),
            Ok(nodes) => panic!("a host-side failure listed {} entries", nodes.len()),
        };
        assert!(err.contains("/dev/stdout"), "{err}");
        // Windows: the machine's own Podman streams the archive; other OSes call the client.
        let src = format!("{ID}:/etc/my nginx");
        assert_eq!(
            route(engine::Os::Windows, "uefn-ducky-1a2b", &["cp", &src, "-"]),
            ["machine", "ssh", "uefn-ducky-1a2b", &format!("'podman' 'cp' '{ID}:/etc/my nginx' '-'")]
        );
        assert_eq!(route(engine::Os::Linux, "m", &["cp", &src, "-"]), ["cp", src.as_str(), "-"]);
        assert_eq!(route(engine::Os::Windows, "m", &["top", ID, "pid", "args"]), ["top", ID, "pid", "args"]);
        assert_eq!(route(engine::Os::Windows, "m", &["export", ID]), ["machine", "ssh", "m", &format!("'podman' 'export' '{ID}'")]);
        assert_eq!(route(engine::Os::Linux, "m", &["export", ID]), ["export", ID]);
    }

    /// Keeps what a copy in sent: its arguments and its stdin.
    #[derive(Default)]
    struct Taker(Arc<Mutex<Vec<(Vec<String>, Vec<u8>)>>>);

    impl Podman for Taker {
        fn stream(&self, args: &[&str]) -> Result<Box<dyn Read>, String> {
            panic!("a copy in reads nothing: {args:?}")
        }
        fn feed(&self, args: &[&str], input: &mut dyn Read) -> Result<(), String> {
            let mut body = Vec::new();
            input.read_to_end(&mut body).map_err(|e| e.to_string())?;
            self.0.lock().unwrap().push((args.iter().map(|a| a.to_string()).collect(), body));
            Ok(())
        }
    }

    #[test]
    fn copy_in_streams_a_tar_to_one_container() {
        let engine = |state: EngineState| {
            let taker = Taker::default();
            let sent = taker.0.clone();
            (PodmanInspect { podman: Box::new(taker), engine_id: "podman-1".into(), state: Box::new(move || state.clone()) }, sent)
        };
        let (eng, sent) = engine(EngineState::Ready);
        let body = tar(&[("app.conf", b'0', b"port = 1")]);
        eng.copy_in(ID, "/etc", &mut Cursor::new(body.clone())).unwrap();
        assert_eq!(*sent.lock().unwrap(), [(vec!["cp".to_string(), "-".into(), format!("{ID}:/etc")], body)]);
        // An id prefix, a relative folder and a sleeping engine send nothing.
        assert!(eng.copy_in("aaaa", "/etc", &mut io::empty()).is_err());
        assert!(eng.copy_in(ID, "etc", &mut io::empty()).is_err());
        assert_eq!(sent.lock().unwrap().len(), 1);
        let (asleep, sent) = engine(EngineState::Sleeping);
        assert!(asleep.copy_in(ID, "/etc", &mut io::empty()).is_err());
        assert!(sent.lock().unwrap().is_empty());
        // Windows: the machine's own Podman reads the archive, id and folder as one quoted word.
        assert_eq!(route(engine::Os::Windows, "vm", &["cp", "-", &format!("{ID}:/etc")]), ["machine", "ssh", "vm", &format!("'podman' 'cp' '-' '{ID}:/etc'")]);
        assert_eq!(route(engine::Os::Windows, "vm", &["cp", "-", &format!("{ID}:/it's")])[3], format!(r"'podman' 'cp' '-' '{ID}:/it'\''s'"));
        assert_eq!(route(engine::Os::Linux, "vm", &["cp", "-", "x:/etc"]), ["cp", "-", "x:/etc"]);
    }

    #[test]
    fn the_read_gate_still_refuses_a_write() {
        let (eng, calls) = podman(true);
        for argv in [vec!["cp", "-", "x:/etc"], vec!["cp", "/tmp/a", "x:/etc"], vec!["exec", ID, "sh"], vec!["start", ID]] {
            assert!(eng.call(&argv).is_err(), "{argv:?}");
        }
        assert!(calls.lock().unwrap().is_empty());
    }

    #[test]
    fn a_source_that_fails_stops_the_copy_and_a_podman_that_stops_reading_does_not() {
        struct Broken;
        impl Read for Broken {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                Err(io::Error::other("the file got shorter"))
            }
        }
        struct Closed;
        impl Write for Closed {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                Err(io::ErrorKind::BrokenPipe.into())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        assert!(pump(&mut Broken, &mut Vec::new()).unwrap_err().contains("got shorter"));
        assert!(pump(&mut Cursor::new(b"x"), &mut Closed).is_ok(), "podman's exit says why");
    }

    #[test]
    fn a_sleeping_engine_is_never_called() {
        use inspect::Engine as _;
        let (eng, calls) = podman(false);
        assert!(eng.inspect(ID).is_err() && eng.list(ID, "/", 5).is_err());
        assert!(calls.lock().unwrap().is_empty());
    }
}
