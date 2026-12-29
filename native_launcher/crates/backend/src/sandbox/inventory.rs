//! One shared reader of the sandbox's resources (S6.19): the menu, the tab and the agent
//! tools all read the same cache, so a row, a view or a closed-menu poll never starts a
//! process of its own.
//!
//! - [`Inventory::snapshot`] only reads the cache. It never probes.
//! - [`Inventory::refresh`] lists one kind of resource. A second caller arriving while that
//!   kind is being listed waits for that answer instead of asking again. An engine that is
//!   not awake (sleeping, stopped, absent) is never probed: its saved rows stay, marked stale.
//! - Every answer carries the engine epoch ([`Inventory::restart`] bumps it) and a revision:
//!   a late answer from before a restart, or one older than what is shown, is dropped.
//! - A failed probe keeps the last rows and sets `error`; it is never read as "zero".
//! - What a finished delete removed leaves the rows at once ([`Inventory::gone`]), also while
//!   the engine's next list is late; a list asked before that never brings it back.
//! - [`Inventory::tick`] is the timer. With nobody watching ([`Inventory::watch`]) or the
//!   engine asleep it does nothing. While engine events arrive it only refreshes what an
//!   event (or a gap in them) marked dirty; otherwise one interval, [`INTERVAL_MS`].
//!
//! - The tab reads by asking again, so its reads [`Inventory::touch`]: a read counts as a
//!   viewer for [`VIEW_MS`], and while watched one plain thread (holding a `Weak`) calls
//!   `tick` about every [`LOOP_PACE_MS`]. It ends when nobody watched for that long.
//!
//! The memory/CPU watchdog (S8.31) does not read through here: safety stays on its own clock.

#![allow(clippy::disallowed_methods)] // sync code only (no async fn here): the sleep is on the inventory's own thread

use std::collections::BTreeMap;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};

use super::vm::{self, EngineState, Machine};

/// The timer's one refresh interval while someone watches and no events arrive.
pub const INTERVAL_MS: u64 = 5_000;
/// Rows older than this read as stale.
pub const STALE_MS: u64 = 60_000;
/// Reconnect backoff for the engine's event stream: first and longest wait.
pub const BACKOFF_FIRST_MS: u64 = 1_000;
pub const BACKOFF_MAX_MS: u64 = 30_000;

/// A tab read counts as someone watching for this long.
pub const VIEW_MS: u64 = 15_000;
/// Timer ticks that asked the engine (`ducky_health`'s `sampler_ticks`) and the engine
/// listings themselves (`engine_calls`): counters only, for the idle check.
pub static SAMPLER_TICKS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static ENGINE_CALLS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The timer loop ticks about this often while watched.
pub const LOOP_PACE_MS: u64 = 1_000;

/// How often the timer measures volume sizes: `system df -v` walks every volume's files.
pub const VOLUME_SIZES_EVERY_MS: u64 = 10 * 60_000;

/// What the timer runs to measure volume sizes ([`Inventory::set_sizer`]).
pub type Sizer = Arc<dyn Fn() + Send + Sync>;

/// The resource kinds the dashboard lists, one batch each.
pub const KINDS: &[&str] = &["service", "stack", "volume", "image", "network", "cluster"];

/// Milliseconds now; tests pass a fake.
pub type Clock = Arc<dyn Fn() -> u64 + Send + Sync>;

pub fn system_clock() -> Clock {
    Arc::new(|| std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0))
}

/// One resource as the engine lists it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Row {
    pub id: String,
    pub kind: String,
    pub name: String,
    pub owner_chat: String,
    /// The engine's own word ("running", "exited", ...).
    pub state: String,
    pub detail: String,
}

/// What a row shows the person: its id, name and state (never the detail's changing text).
fn visible(rows: &[Row]) -> Vec<(&str, &str, &str)> {
    rows.iter().map(|r| (r.id.as_str(), r.name.as_str(), r.state.as_str())).collect()
}

/// What the inventory asks the engine. `state` is a health read and never wakes it;
/// `list` is the one real probe, one call per kind however many rows come back.
pub trait Probe: Send + Sync {
    fn state(&self) -> EngineState;
    fn list(&self, kind: &str) -> Result<Vec<Row>, String>;
}

/// Ducky's VM engine as a [`Probe`].
pub struct VmProbe(pub Arc<dyn vm::Engine>);

impl Probe for VmProbe {
    fn state(&self) -> EngineState {
        self.0.state()
    }
    fn list(&self, kind: &str) -> Result<Vec<Row>, String> {
        // ponytail: the engine's inventory has no kinds yet, so it all reads as services and the
        // other kinds stay empty without a call; split here once `ResourceRef` carries a kind.
        if kind != "service" {
            return Ok(Vec::new());
        }
        let snap = self.0.inventory().map_err(|e| format!("{e:?}"))?;
        Ok(snap
            .resources
            .into_iter()
            .map(|r| Row {
                id: format!("{}/{}", r.owner.sandbox, r.name),
                kind: kind.into(),
                name: r.name,
                owner_chat: r.owner.chat,
                state: "present".into(),
                detail: String::new(),
            })
            .collect())
    }
}

/// The cluster owner's registry read: each cluster this install made, its owner and whether
/// it runs now. It must start nothing (no machine, no cluster, no command).
pub type ClusterList = fn() -> Vec<(String, vm::OwnerKey, bool)>;

/// Containers in Ducky's VM: `service` is one `podman ps -a --format json` (S8.7), `image`
/// one `podman image ls`, `cluster` the cluster owner's registry ([`ClusterList`], no podman
/// call); the other kinds stay empty without a call until their listings land.
pub struct PodmanProbe {
    pub engine: Arc<dyn vm::Engine>,
    pub owner: vm::OwnerKey,
    clusters: Option<ClusterList>,
}

impl PodmanProbe {
    pub fn new(engine: Arc<dyn vm::Engine>, owner: vm::OwnerKey) -> Self {
        Self { engine, owner, clusters: None }
    }

    /// List `cluster` rows from the cluster owner's registry.
    pub fn with_clusters(mut self, list: ClusterList) -> Self {
        self.clusters = Some(list);
        self
    }
}

/// The registry's clusters as rows. A name that is not `cluster_name(owner)` was not made by
/// this install for that owner, so it is never listed.
fn cluster_rows(list: ClusterList) -> Vec<Row> {
    list()
        .into_iter()
        .filter(|(name, owner, _)| !owner.chat.is_empty() && *name == vm::cluster::cluster_name(owner))
        .map(|(name, owner, running)| Row {
            id: name.clone(),
            kind: "cluster".into(),
            detail: serde_json::json!({"project": owner.sandbox, "cluster": name}).to_string(),
            name,
            owner_chat: owner.chat,
            state: if running { "running" } else { "stopped" }.into(),
        })
        .collect()
}

impl Probe for PodmanProbe {
    fn state(&self) -> EngineState {
        self.engine.state()
    }
    fn list(&self, kind: &str) -> Result<Vec<Row>, String> {
        let args: &[&str] = match kind {
            "service" => &super::rows::PS_ALL,
            "image" => &["image", "ls", "--format", "json"],
            "cluster" => return Ok(self.clusters.map(cluster_rows).unwrap_or_default()),
            _ => return Ok(Vec::new()),
        };
        // One count for all: a machine answers a key it had before with the old listing.
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let job = vm::JobSpec {
            program: "podman".into(),
            args: args.iter().map(|a| a.to_string()).collect(),
            cwd: None,
            env: Vec::new(),
            timeout: std::time::Duration::from_secs(10),
        };
        let done = self.engine.run_awake(&vm::OperationKey(format!("inventory-ps-{n}")), &self.owner, &job).map_err(|e| format!("{e:?}"))?;
        if done.exit_code != 0 {
            return Err(String::from_utf8_lossy(&done.stderr).trim().to_string());
        }
        let text = String::from_utf8_lossy(&done.stdout);
        if kind == "image" {
            let ran = RAN_BY.lock().map(|r| r.clone()).unwrap_or_default();
            super::overview::parse_images(&text).map(|rows| with_runners(rows, &ran))
        } else {
            super::rows::parse_ps(&text).map(|mut rows| {
                // A stopped run's container that showed up after every `rm` its run sent goes
                // now, and out of the listing with it (`run_image::reap_stopped`).
                let reaped = vm::run_image::reap_stopped(self.engine.as_ref(), &self.owner, rows.iter().map(|r| r.name.as_str()));
                rows.retain(|r| !reaped.contains(&r.name));
                let rows = super::rows::with_stack_owners(rows, &vm::stacks::project_owners());
                let rows = super::rows::with_pod_owners(rows, &vm::kube_play::pod_owners(&vm::kube_play::runtime_dir()));
                // A unit test never reads this install's records.
                if cfg!(test) { rows } else { super::rows::with_records(rows, &super::containers::plain_name, &super::containers::volumes_of, &super::watchdog::container_reason) }
            })
        }
    }
}

// ---------------------------------------------------------------- several machines

/// Between an image's id and the chat whose own machine has it: two machines can have the same
/// image, and a row's id names one row.
const IN: char = '@';

/// An image row's id as the engine knows it, and the machine that has it.
pub fn image_place(id: &str) -> (&str, Machine) {
    match id.rsplit_once(IN).and_then(|(id, chat)| Some((id, Machine::own(chat)?))) {
        Some(place) => place,
        // `name@sha256:…` too: a digest is no chat.
        None => (id, Machine::Shared),
    }
}

/// The other way round: the row id of the image `id` in `machine`.
pub fn image_id(id: &str, machine: &Machine) -> String {
    machine.chat().map_or_else(|| id.to_string(), |chat| format!("{id}{IN}{chat}"))
}

/// What a call means by `image`, a row's id or a name: the engine's word for it and the machine it
/// is in. A chat that asks (`chat`) means its own machine, whatever id it gives. For the person's
/// tab ("") a name is looked for in the last listing, the shared machine first.
pub fn find_image(image: &str, chat: &str) -> (String, Machine) {
    let (id, machine) = image_place(image);
    if machine != Machine::Shared && (chat.is_empty() || machine.chat() == Some(chat)) {
        return (id.to_string(), machine);
    }
    if !chat.is_empty() {
        return (image.to_string(), vm::machine_of(chat));
    }
    let rows = SHARED.get().and_then(|inv| inv.snapshot("image")).map(|snap| snap.rows).unwrap_or_default();
    (image.to_string(), machine_named(&rows, image))
}

fn machine_named(rows: &[Row], image: &str) -> Machine {
    let mut found: Vec<Machine> = rows.iter().filter(|row| image_names(row).iter().any(|name| name == image)).map(machine_of).collect();
    if found.is_empty() || found.contains(&Machine::Shared) { Machine::Shared } else { found.swap_remove(0) }
}

/// The machine a row's container, image or cluster is in.
pub fn machine_of(row: &Row) -> Machine {
    match row.kind.as_str() {
        "image" => image_place(&row.id).1,
        // The one cluster engine is in the shared machine.
        "cluster" => Machine::Shared,
        _ => vm::machine_of(&row.owner_chat),
    }
}

/// The machines to list, the shared one first when it is there.
type EveryProbe = Box<dyn Fn() -> Vec<(Machine, Arc<dyn Probe>)> + Send + Sync>;

/// Every machine as one [`Probe`], so all readers have one list. A machine that is off keeps the
/// rows it had, as stopped; one is never asked for another's sake.
struct Machines {
    every: EveryProbe,
    /// What each machine listed last, by kind.
    kept: Mutex<BTreeMap<(Machine, String), Vec<Row>>>,
}

impl Machines {
    fn new(every: EveryProbe) -> Self {
        Self { every, kept: Mutex::default() }
    }
}

/// The rows of `machine` as the one list shows them.
fn placed(mut rows: Vec<Row>, machine: &Machine) -> Vec<Row> {
    let Some(chat) = machine.chat() else { return rows };
    for row in rows.iter_mut().filter(|row| row.kind == "image") {
        row.id = image_id(&row.id, machine);
        // Whatever is in a chat's own machine is that chat's.
        if row.owner_chat.is_empty() {
            row.owner_chat = chat.to_string();
            let mut detail: serde_json::Value = serde_json::from_str(&row.detail).unwrap_or_default();
            detail["conv_id"] = serde_json::json!(chat);
            row.detail = detail.to_string();
        }
    }
    rows
}

impl Probe for Machines {
    /// Awake when any is: one machine that sleeps hides nothing of another.
    fn state(&self) -> EngineState {
        let states: Vec<EngineState> = (self.every)().iter().map(|(_, probe)| probe.state()).collect();
        let is = |wanted: EngineState| states.iter().find(|state| **state == wanted).cloned();
        is(EngineState::Ready).or_else(|| is(EngineState::Starting)).or_else(|| states.first().cloned()).unwrap_or(EngineState::Absent)
    }

    fn list(&self, kind: &str) -> Result<Vec<Row>, String> {
        let every = (self.every)();
        let kept = |machine: &Machine| {
            let kept = self.kept.lock().unwrap_or_else(|p| p.into_inner());
            kept.get(&(machine.clone(), kind.to_string())).cloned().unwrap_or_default()
        };
        let mut out = Vec::new();
        for (machine, probe) in &every {
            let listed = awake(&probe.state()).then(|| probe.list(kind));
            match listed {
                Some(Ok(rows)) => {
                    let rows = placed(rows, machine);
                    self.kept.lock().unwrap_or_else(|p| p.into_inner()).insert((machine.clone(), kind.to_string()), rows.clone());
                    out.extend(rows);
                }
                // The shared machine's trouble is the list's, as with one machine.
                Some(Err(why)) if *machine == Machine::Shared && awake(&probe.state()) => return Err(why),
                // Not everybody's: the others are listed all the same.
                Some(Err(why)) if awake(&probe.state()) => {
                    tracing::warn!(target: "sandbox_vm", ?machine, %why, "a sandbox's own machine was not listed");
                    out.extend(kept(machine));
                }
                // It is off, so nothing in it runs.
                _ => out.extend(kept(machine).into_iter().map(|mut row| {
                    if matches!(row.state.as_str(), "running" | "paused" | "restarting") {
                        row.state = "exited".into();
                    }
                    row
                })),
            }
        }
        // A machine that was removed is forgotten with its rows.
        self.kept.lock().unwrap_or_else(|p| p.into_inner()).retain(|(machine, _), _| every.iter().any(|(there, _)| there == machine));
        Ok(out)
    }
}

/// This Ducky's machines, each with its own Podman; the clusters are the shared one's.
fn every_probe() -> Vec<(Machine, Arc<dyn Probe>)> {
    vm::every_vm()
        .into_iter()
        // One its chat no longer uses is on its way out and holds nothing of anybody.
        .filter(|(machine, _)| machine.chat().is_none_or(|chat| vm::machine_of(chat) == *machine))
        .map(|(machine, vm)| {
            // The install-wide owner `vm::guest` uses for its own podman calls.
            let probe = PodmanProbe::new(Arc::new(vm), vm::OwnerKey::new("ducky", "box"));
            let probe = if machine == Machine::Shared { probe.with_clusters(vm::cluster::list) } else { probe };
            (machine, Arc::new(probe) as Arc<dyn Probe>)
        })
        .collect()
}

/// The chat whose container is `name` (its name or id), as last listed. Asks no engine.
pub fn owner_of(name: &str) -> Option<String> {
    let rows = SHARED.get()?.snapshot("service")?.rows;
    rows.into_iter().find(|row| !name.is_empty() && (row.name == name || row.id == name)).map(|row| row.owner_chat).filter(|chat| !chat.is_empty())
}

/// Images a chat built, ran or pulled, by the name it gave, newest last. Podman knows of no chat
/// (a build puts no `ducky.chat` label on its image), so this is kept in a file too: a restart
/// left every chat without its images.
static RAN_BY: std::sync::LazyLock<std::sync::Mutex<Vec<(String, String)>>> = std::sync::LazyLock::new(|| {
    // A unit test never reads this install's list.
    std::sync::Mutex::new(if cfg!(test) { Vec::new() } else { read_ran(&ran_file()).unwrap_or_else(built_before) })
});

fn ran_file() -> std::path::PathBuf {
    crate::app_data_dir().join("sandbox-image-chats.json")
}

/// None: no list yet, or one that can't be read.
#[allow(clippy::disallowed_methods)] // one small file, read once in a run
fn read_ran(file: &std::path::Path) -> Option<Vec<(String, String)>> {
    serde_json::from_slice(&std::fs::read(file).ok()?).ok()
}

/// A temp file beside it, then a rename.
#[allow(clippy::disallowed_methods)] // one small file; callers are on blocking threads
fn write_ran(file: &std::path::Path, ran: &[(String, String)]) -> std::io::Result<()> {
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let part = file.with_extension("json.tmp");
    std::fs::write(&part, serde_json::to_vec(ran)?)?;
    std::fs::rename(&part, file)
}

/// What the chats' build histories say, for a Ducky that kept no list yet.
fn built_before() -> Vec<(String, String)> {
    use super::builds;
    builds::chats().into_iter().flat_map(|chat| builds::history(&chat).records.into_iter().filter(|r| r.result == "succeeded").map(move |r| (r.target, chat.clone()))).collect()
}

/// `conv` used `image` last. Whether that is news: only then is the list written.
fn note_ran(ran: &mut Vec<(String, String)>, image: &str, conv: &str) -> bool {
    let news = !ran.iter().any(|(name, chat)| name == image && chat == conv);
    ran.retain(|(name, _)| name != image);
    ran.push((image.to_string(), conv.to_string()));
    let over = ran.len().saturating_sub(500);
    ran.drain(..over);
    news
}

/// `conv` ran `image`: its row names that chat, and the cached listings look again.
pub fn image_ran_by(image: &str, conv: &str) {
    if image.trim().is_empty() || conv.is_empty() {
        return;
    }
    if let Ok(mut ran) = RAN_BY.lock() {
        if note_ran(&mut ran, image, conv) && !cfg!(test) {
            if let Err(why) = write_ran(&ran_file(), &ran) {
                tracing::warn!("which chat uses {image} was not saved: {why}");
            }
        }
    }
    if let Some(inv) = SHARED.get() {
        inv.invalidate(Some("image"));
        inv.invalidate(Some("service"));
    }
}

/// An agent call changed the engine's containers outside the tab's own actions (a Kubernetes
/// file played or taken down): list them again now, else on the next tick. Without it the
/// rows kept a deleted pod as running until the timer came round.
pub fn services_changed() {
    if let Some(inv) = SHARED.get() {
        relist_services(inv);
    }
}

/// A cluster came up, was adopted or was deleted: its rows are listed again now (the cluster
/// rows are the registry's, so nothing in the engine is asked), else on the next tick.
pub fn clusters_changed() {
    if let Some(inv) = SHARED.get() {
        if inv.refresh("cluster").is_none() {
            inv.invalidate(Some("cluster"));
        }
    }
}

/// Marked first: a refresh that shares a listing begun before the change leaves the mark, so the
/// next read lists again. Without it that older answer passed for the new one.
fn relist_services(inv: &Inventory) {
    inv.invalidate(Some("service"));
    inv.refresh("service");
}

/// Every name of an image row (`detail.names` from `parse_images`), else its one `name`.
pub fn image_names(row: &Row) -> Vec<String> {
    let detail: serde_json::Value = serde_json::from_str(&row.detail).unwrap_or_default();
    let names: Vec<String> = detail["names"].as_array().into_iter().flatten().filter_map(|n| n.as_str().map(String::from)).collect();
    if names.is_empty() { vec![row.name.clone()] } else { names }
}

/// Whether the image a chat asked for (`alpine`, `alpine:latest`, a digest, an id) is `row`,
/// by any of its names; a name with no tag means `:latest`, as the engine reads it.
fn ran_is(used: &str, row: &Row) -> bool {
    let last = used.rsplit('/').next().unwrap_or(used);
    let tagged = if last.contains(':') || last.contains('@') { used.to_string() } else { format!("{used}:latest") };
    image_names(row).iter().any(|name| vm::control::image_matches(used, name, &row.id) || vm::control::image_matches(&tagged, name, &row.id))
}

/// Image rows without a `ducky.chat` label get the chat that last ran them (`ran`).
fn with_runners(rows: Vec<Row>, ran: &[(String, String)]) -> Vec<Row> {
    rows.into_iter()
        .map(|mut row| {
            if row.owner_chat.is_empty() {
                if let Some((_, conv)) = ran.iter().rev().find(|(used, _)| ran_is(used, &row)) {
                    row.owner_chat = conv.clone();
                    let mut detail: serde_json::Value = serde_json::from_str(&row.detail).unwrap_or_default();
                    detail["conv_id"] = serde_json::json!(conv);
                    row.detail = detail.to_string();
                }
            }
            row
        })
        .collect()
}

static SHARED: std::sync::OnceLock<Arc<Inventory>> = std::sync::OnceLock::new();

/// The one inventory production reads (logs, rows, overview, the container shell), over every
/// machine. Built on the first call with an engine. No engine on this PC: None, and a later call
/// tries again. Building starts nothing: no engine call, no thread, no timer.
pub fn shared() -> Option<Arc<Inventory>> {
    shared_in(&SHARED, || (!vm::every_vm().is_empty()).then(|| Arc::new(Machines::new(Box::new(every_probe))) as Arc<dyn Probe>))
}

fn shared_in(slot: &std::sync::OnceLock<Arc<Inventory>>, probe: impl FnOnce() -> Option<Arc<dyn Probe>>) -> Option<Arc<Inventory>> {
    if let Some(inv) = slot.get() {
        return Some(inv.clone());
    }
    let probe = probe()?;
    Some(
        slot.get_or_init(|| {
            let inv = Inventory::new(probe, KINDS, system_clock());
            inv.set_sizer(Arc::new(super::storage::measure_volume_sizes));
            inv
        })
        .clone(),
    )
}

/// Every owned service as the shared inventory last listed it, for the baseline monitor
/// (`resource_control::Sources.services`). Reads the cache only: no engine call, nothing
/// woken. No engine, or nothing listed yet: an empty list.
pub fn services() -> Vec<super::resource_control::Service> {
    shared().map(|inv| services_of(&inv)).unwrap_or_default()
}

fn services_of(inv: &Inventory) -> Vec<super::resource_control::Service> {
    let Some(snap) = inv.snapshot("service") else { return Vec::new() };
    let now_s = (inv.clock)() / 1000;
    snap.rows
        .iter()
        .filter_map(|r| {
            let d: serde_json::Value = serde_json::from_str(&r.detail).ok()?;
            if r.owner_chat.is_empty() || d["box"] == true || d["infra"] == true {
                return None;
            }
            let s = |k: &str| d[k].as_str().unwrap_or_default().to_string();
            let project = [s("project"), s("pod"), s("cluster")].into_iter().find(|p| !p.is_empty()).unwrap_or_default();
            let service = if s("service").is_empty() { r.name.clone() } else { s("service") };
            let started = d["started"].as_u64().unwrap_or(0);
            // Only a current listing says it runs; a saved row is never reported running. A paused
            // one holds its memory as a running one does, so the budget counts it too.
            let running = snap.live && matches!(r.state.as_str(), "running" | "paused");
            Some(super::resource_control::Service {
                owner: r.owner_chat.clone(),
                project,
                service,
                row: r.name.clone(),
                running,
                restarting: snap.live && r.state == "restarting",
                // `rows::parse_ps` says "healthy", "unhealthy", "starting" or null.
                healthy: match d["health"].as_str() {
                    Some("healthy") => Some(true),
                    Some("unhealthy") => Some(false),
                    _ => None,
                },
                up_secs: if running && started > 0 { now_s.saturating_sub(started) } else { 0 },
                // A `ducky.revision` label when the owner set one, else the container id: a
                // recreated container is a new revision.
                revision: if s("revision").is_empty() { r.id.clone() } else { s("revision") },
                image: s("image"),
                // ponytail: `podman ps` holds no caps; resource_control's own cgroup read has them.
                memory_mb: 0,
                cpus: 0.0,
                config: d["config"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|p| Some((p[0].as_str()?.to_string(), p[1].as_str()?.to_string())))
                    .collect(),
                ports: d["ports"].as_array().into_iter().flatten().filter_map(|p| p.as_u64().map(|n| n as u16)).collect(),
                seq: snap.revision,
            })
        })
        .collect()
}

/// One owned group in the cache: (chat, name, kind word from `chat_rows`, its containers as
/// `(service, container)`). A cluster known only from the registry measures its node container.
fn groups(inv: &Inventory) -> Vec<(String, String, String, Vec<(String, String)>)> {
    let mut out: Vec<(String, String, String, Vec<(String, String)>)> = super::rows::chat_rows(inv)
        .iter()
        .map(|r| {
            let s = |v: &serde_json::Value| v.as_str().unwrap_or_default().to_string();
            let parts = if r["kind"] == "container" {
                vec![(String::new(), s(&r["container"]))]
            } else {
                r["services"].as_array().into_iter().flatten().map(|svc| (s(&svc["name"]), s(&svc["container"]))).collect()
            };
            (s(&r["conv_id"]), s(&r["name"]), s(&r["kind"]), parts)
        })
        .collect();
    for c in inv.snapshot("cluster").map(|s| s.rows).unwrap_or_default() {
        if !out.iter().any(|(_, name, kind, _)| kind == "cluster" && *name == c.name) {
            let node = format!("{}-control-plane", c.name);
            out.push((c.owner_chat, c.name, "cluster".into(), vec![(String::new(), node)]));
        }
    }
    out
}

/// Every owned container, stack (or pod) and cluster in the cache, for the watchdog
/// (`resource_control::Sources.watched`). Cache only: no engine call, no timer, nothing woken.
pub fn watched() -> Vec<super::watchdog::Watched> {
    shared().map(|inv| watched_of(&inv)).unwrap_or_default()
}

fn watched_of(inv: &Inventory) -> Vec<super::watchdog::Watched> {
    use super::stats::{Measure, Target};
    use super::watchdog::{Kind, Watched};
    groups(inv)
        .into_iter()
        .map(|(chat, name, kind, parts)| {
            let (word, kind) = match kind.as_str() {
                "container" => ("container", Kind::Container),
                "cluster" => ("cluster", Kind::Cluster),
                _ => ("stack", Kind::Container), // a compose stack or a kube pod: all its containers
            };
            Watched {
                target: Target {
                    name,
                    kind: word.into(),
                    sandbox: chat,
                    measure: Measure::Containers(parts.into_iter().map(|(_, c)| c).collect()),
                    // ponytail: caps live in the limits store, not the cache; resource_control merges them.
                    limit_mb: None,
                },
                kind,
                cpus: None,
                held_by_os: false,
            }
        })
        .collect()
}

/// One chat's containers, stack services (`stack/service`) and clusters in the cache, for
/// `sandbox_limits` (`resource_control::Sources.limit_rows`). Cache only.
pub fn limit_rows(chat: &str) -> Vec<super::vm::limits::Row> {
    shared().map(|inv| limit_rows_of(&inv, chat)).unwrap_or_default()
}

fn limit_rows_of(inv: &Inventory, chat: &str) -> Vec<super::vm::limits::Row> {
    use super::vm::limits::{HeldBy, Row as LimitRow, RowKind};
    let row = |name: String, kind: RowKind, container: String| LimitRow {
        name,
        kind,
        memory_mb: 0,
        cpus: 0.0,
        used_mb: 0,
        held_by: HeldBy::Ducky,
        container: Some(container),
    };
    groups(inv)
        .into_iter()
        .filter(|(owner, ..)| !chat.is_empty() && owner == chat)
        .flat_map(|(_, name, kind, parts)| -> Vec<LimitRow> {
            match kind.as_str() {
                "container" => parts.into_iter().map(|(_, c)| row(c.clone(), RowKind::Container, c)).collect(),
                "cluster" => parts.into_iter().take(1).map(|(_, c)| row(name.clone(), RowKind::Cluster, c)).collect(),
                _ => parts.into_iter().map(|(svc, c)| row(format!("{name}/{svc}"), RowKind::Service, c)).collect(),
            }
        })
        .collect()
}

/// True when the engine answers without being started.
pub fn awake(state: &EngineState) -> bool {
    matches!(state, EngineState::Ready | EngineState::Starting)
}

/// The engine state as one word for the dashboard.
pub fn engine_word(state: &EngineState) -> &'static str {
    match state {
        EngineState::Absent => "absent",
        EngineState::Starting => "starting",
        EngineState::Ready => "ready",
        EngineState::Sleeping => "sleeping",
        EngineState::Stale => "stale",
        EngineState::Refused { .. } => "refused",
        _ => "stopped",
    }
}

/// One kind's cached answer as readers see it.
#[derive(Clone, Debug)]
pub struct Snapshot {
    pub kind: String,
    pub rows: Vec<Row>,
    pub engine: EngineState,
    /// Never listed successfully: counts are unknown, not zero.
    pub known: bool,
    pub stale: bool,
    pub last_seen_ms: Option<u64>,
    pub error: Option<String>,
    /// Start/stop buttons may act: the rows came from this engine epoch's successful refresh.
    pub live: bool,
    pub epoch: u64,
    pub revision: u64,
    /// The revision whose listing last changed what the rows show (ids, names, states); a
    /// listing that finds the same rows keeps it. `rows::generation` reads this.
    pub changed: u64,
}

/// Which rows a finished delete removed.
type Deleted = Box<dyn Fn(&Row) -> bool + Send>;

#[derive(Default)]
struct Shelf {
    rows: Vec<Row>,
    last_ok_ms: Option<u64>,
    last_try_ms: Option<u64>,
    error: Option<String>,
    applied_rev: u64,
    /// The revision that last changed the visible rows ([`Snapshot::changed`]).
    changed_rev: u64,
    applied_epoch: u64,
    /// The issued revision when it was invalidated; a refresh started after it clears it.
    dirty_since: Option<u64>,
    /// What was deleted ([`Inventory::gone`]), each with the revision it ended at: a listing
    /// asked before that may still name it.
    gone: Vec<(u64, Deleted)>,
    busy: bool,
}

struct State {
    epoch: u64,
    issued: u64,
    engine: EngineState,
    shelves: BTreeMap<String, Shelf>,
    viewers: usize,
    /// Events arrive and the stream is connected: the timer stops polling.
    events_live: bool,
    last_seq: Option<u64>,
    reconnects: u32,
    /// When the tab last read (`touch`); a read counts as a viewer for [`VIEW_MS`].
    last_touch_ms: Option<u64>,
    /// The timer loop's thread is running.
    looping: bool,
    loops_started: usize,
    /// Time between the loop's ticks; None runs no loop (tests drive `tick` themselves).
    pace_ms: Option<u64>,
    /// Measures volume sizes; None measures nothing.
    sizer: Option<Sizer>,
    /// A measurement is running on its own thread.
    sizing: bool,
    /// When the last measurement started.
    sized_ms: Option<u64>,
}

impl State {
    fn watched(&self, now: u64) -> bool {
        self.viewers > 0 || self.last_touch_ms.is_some_and(|t| now.saturating_sub(t) < VIEW_MS)
    }
}

pub struct Inventory {
    probe: Arc<dyn Probe>,
    clock: Clock,
    state: Mutex<State>,
    done: Condvar,
    /// Itself, for the timer loop: the loop holds a Weak, never an Arc.
    me: std::sync::Weak<Inventory>,
}

/// Someone is looking (the open menu or tab). Dropping the last one stops the timer.
pub struct Viewer(Arc<Inventory>);

impl Drop for Viewer {
    fn drop(&mut self) {
        let mut s = self.0.lock();
        s.viewers = s.viewers.saturating_sub(1);
        if s.viewers == 0 {
            // Hidden: unsubscribe; the next viewer reconnects and refreshes once.
            s.events_live = false;
        }
    }
}

impl Inventory {
    pub fn new(probe: Arc<dyn Probe>, kinds: &[&str], clock: Clock) -> Arc<Self> {
        let shelves = kinds.iter().map(|k| (k.to_string(), Shelf::default())).collect();
        Arc::new_cyclic(|me| Self {
            me: me.clone(),
            probe,
            clock,
            state: Mutex::new(State {
                epoch: 1,
                issued: 0,
                engine: EngineState::Sleeping,
                shelves,
                viewers: 0,
                events_live: false,
                last_seq: None,
                reconnects: 0,
                last_touch_ms: None,
                looping: false,
                loops_started: 0,
                pace_ms: Some(LOOP_PACE_MS),
                sizer: None,
                sizing: false,
                sized_ms: None,
            }),
            done: Condvar::new(),
        })
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn kinds(&self) -> Vec<String> {
        self.lock().shelves.keys().cloned().collect()
    }

    pub fn engine(&self) -> EngineState {
        self.lock().engine.clone()
    }

    /// The cached answer for `kind`. Never probes.
    pub fn snapshot(&self, kind: &str) -> Option<Snapshot> {
        let now = (self.clock)();
        let s = self.lock();
        let shelf = s.shelves.get(kind)?;
        let up = awake(&s.engine);
        let fresh = shelf.last_ok_ms.is_some_and(|t| now.saturating_sub(t) <= STALE_MS);
        let current = shelf.applied_epoch == s.epoch;
        Some(Snapshot {
            kind: kind.into(),
            rows: shelf.rows.clone(),
            engine: s.engine.clone(),
            known: shelf.last_ok_ms.is_some(),
            stale: !up || !fresh || !current || shelf.error.is_some() || shelf.dirty_since.is_some(),
            last_seen_ms: shelf.last_ok_ms,
            error: shelf.error.clone(),
            live: up && current && shelf.last_ok_ms.is_some() && shelf.error.is_none(),
            epoch: s.epoch,
            revision: shelf.applied_rev,
            changed: shelf.changed_rev,
        })
    }

    /// Every kind's cached answer, in kind order. Never probes.
    pub fn snapshots(&self) -> Vec<Snapshot> {
        self.kinds().iter().filter_map(|k| self.snapshot(k)).collect()
    }

    /// List `kind` now, or share the listing already under way. An engine that is not
    /// awake is not probed.
    pub fn refresh(&self, kind: &str) -> Option<Snapshot> {
        let engine = self.probe.state();
        let mut s = self.lock();
        s.engine = engine.clone();
        if !s.shelves.contains_key(kind) {
            return None;
        }
        if s.shelves[kind].busy {
            while s.shelves[kind].busy {
                s = self.done.wait(s).unwrap_or_else(|p| p.into_inner());
            }
            drop(s);
            return self.snapshot(kind);
        }
        if !awake(&engine) {
            drop(s);
            return self.snapshot(kind);
        }
        s.issued += 1;
        let (rev, epoch) = (s.issued, s.epoch);
        s.shelves.get_mut(kind)?.busy = true;
        drop(s);

        ENGINE_CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let answer = self.probe.list(kind);
        // An engine that went to sleep under the listing: as one that slept before it, no error.
        let asleep = answer.is_err().then(|| self.probe.state()).filter(|state| !awake(state));
        let now = (self.clock)();

        let mut s = self.lock();
        if let Some(state) = &asleep {
            s.engine = state.clone();
        }
        let current_epoch = s.epoch;
        if let Some(shelf) = s.shelves.get_mut(kind) {
            shelf.busy = false;
            // Late or out-of-order: a restart happened, or a newer answer is already shown.
            if epoch == current_epoch && rev > shelf.applied_rev {
                shelf.last_try_ms = Some(now);
                match answer {
                    Ok(mut rows) => {
                        rows.retain(|row| !shelf.gone.iter().any(|(ended, deleted)| rev < *ended && deleted(row)));
                        shelf.gone.retain(|(ended, _)| rev < *ended);
                        // Every refresh (a read's, the timer's) is a new revision; what the rows
                        // show only moves on a real change (S9.23 rerun 4: 73 → 82 while idle).
                        if shelf.last_ok_ms.is_none() || visible(&rows) != visible(&shelf.rows) {
                            // Never back: a delete may have moved it past this listing.
                            shelf.changed_rev = rev.max(shelf.changed_rev + 1);
                        }
                        shelf.rows = rows;
                        shelf.last_ok_ms = Some(now);
                        shelf.error = None;
                        shelf.applied_rev = rev;
                        shelf.applied_epoch = epoch;
                        if shelf.dirty_since.is_some_and(|d| rev > d) {
                            shelf.dirty_since = None;
                        }
                    }
                    // Keep the rows: a failed probe is never an empty list.
                    Err(why) => shelf.error = asleep.is_none().then_some(why),
                }
            }
        }
        drop(s);
        self.done.notify_all();
        self.snapshot(kind)
    }

    /// A change was made to `kind` (or every kind for `None`): the next tick lists it again. Also
    /// when it was marked before: a listing already under way must not clear this change's mark.
    pub fn invalidate(&self, kind: Option<&str>) {
        let mut s = self.lock();
        let issued = s.issued;
        for (k, shelf) in s.shelves.iter_mut() {
            if kind.is_none_or(|want| want == k) {
                shelf.dirty_since = Some(issued);
            }
        }
    }

    /// A delete ended well: the rows of `kind` it removed (`deleted`) leave now, and a listing
    /// asked before this never brings them back. The next tick lists the kind again; that answer
    /// is believed as it is. Asks the engine nothing.
    pub fn gone(&self, kind: &str, deleted: impl Fn(&Row) -> bool + Send + 'static) {
        let mut s = self.lock();
        s.issued += 1;
        let ended = s.issued;
        let Some(shelf) = s.shelves.get_mut(kind) else { return };
        let before = shelf.rows.len();
        shelf.rows.retain(|row| !deleted(row));
        if shelf.rows.len() != before {
            shelf.changed_rev = ended;
        }
        // Also when it was dirty before: a listing already under way must not clear it.
        shelf.dirty_since = Some(ended);
        shelf.gone.push((ended, Box::new(deleted)));
    }

    /// The engine (or the backend talking to it) restarted: answers already under way are
    /// dropped and live controls wait for a fresh listing.
    pub fn restart(&self) {
        let mut s = self.lock();
        s.epoch += 1;
        s.last_seq = None;
        drop(s);
        self.invalidate(None);
    }

    /// The engine changed state (from the VM's own lifecycle, not a probe).
    pub fn set_engine(&self, engine: EngineState) {
        self.lock().engine = engine;
    }

    /// An engine event for `kind` with sequence `seq`. A gap means events were missed:
    /// every kind is listed once.
    pub fn event(&self, seq: u64, kind: &str) {
        let now = (self.clock)();
        let gap = {
            let mut s = self.lock();
            let gap = s.last_seq.is_some_and(|last| seq != last + 1);
            if s.last_seq.is_some_and(|last| seq <= last) {
                return; // a repeat or out-of-order event
            }
            s.last_seq = Some(seq);
            s.events_live = s.watched(now);
            s.reconnects = 0;
            gap
        };
        self.invalidate(if gap { None } else { Some(kind) });
    }

    /// The event stream dropped: poll on the interval and wait this long before reconnecting.
    /// Everything is listed once on the way back, since events may have been missed.
    pub fn events_lost(&self) -> u64 {
        let wait = {
            let mut s = self.lock();
            s.events_live = false;
            s.last_seq = None;
            let wait = BACKOFF_FIRST_MS.saturating_mul(1u64 << s.reconnects.min(16)).min(BACKOFF_MAX_MS);
            s.reconnects += 1;
            wait
        };
        self.invalidate(None);
        wait
    }

    /// The menu or tab is open. Keep the guard while it is.
    pub fn watch(self: &Arc<Self>) -> Viewer {
        self.lock().viewers += 1;
        self.ensure_loop();
        Viewer(self.clone())
    }

    /// The tab read me now. For [`VIEW_MS`] that counts as a viewer, and the timer loop runs.
    /// The closed menu's small `overview` never touches: it reads the cache only.
    pub fn touch(&self) {
        let now = (self.clock)();
        self.lock().last_touch_ms = Some(now);
        self.ensure_loop();
    }

    /// A `watch()` guard lives, or the tab read within [`VIEW_MS`].
    pub fn watched(&self) -> bool {
        let now = (self.clock)();
        self.lock().watched(now)
    }

    /// The timer loop's thread is running.
    pub fn looping(&self) -> bool {
        self.lock().looping
    }

    /// How many loop threads this inventory started, over its life.
    pub fn loops_started(&self) -> usize {
        self.lock().loops_started
    }

    /// Time between the loop's ticks; None runs no loop at all.
    pub fn set_pace(&self, pace: Option<std::time::Duration>) {
        self.lock().pace_ms = pace.map(|d| d.as_millis() as u64);
    }

    /// What the timer runs every [`VOLUME_SIZES_EVERY_MS`] while watched and the engine is
    /// awake, so the Volumes page and a backup's space check read a measured size.
    pub fn set_sizer(&self, sizer: Sizer) {
        self.lock().sizer = Some(sizer);
    }

    /// Starts a measurement on its own thread: `system df -v` can take long on big volumes,
    /// and the timer (and every read waiting on a listing) must not wait for it.
    fn size_volumes(&self, now: u64) {
        let sizer = {
            let mut s = self.lock();
            let Some(sizer) = s.sizer.clone().filter(|_| !s.sizing) else { return };
            s.sizing = true;
            s.sized_ms = Some(now);
            sizer
        };
        let weak = self.me.clone();
        std::thread::spawn(move || {
            // A panic in the measurement must not leave `sizing` set for good.
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(&*sizer));
            if let Some(inv) = weak.upgrade() {
                inv.lock().sizing = false;
            }
        });
    }

    /// One plain thread calling `tick` about every `pace_ms` while watched; it ends when
    /// nobody watches (checked and cleared under one lock, so a touch never finds a dying loop).
    fn ensure_loop(&self) {
        let pace = {
            let mut s = self.lock();
            let Some(pace) = s.pace_ms.filter(|_| !s.looping) else { return };
            s.looping = true;
            s.loops_started += 1;
            pace
        };
        let weak = self.me.clone();
        std::thread::spawn(move || loop {
            let Some(inv) = weak.upgrade() else { return };
            let now = (inv.clock)();
            {
                let mut s = inv.lock();
                if !s.watched(now) {
                    s.looping = false;
                    return;
                }
            }
            inv.tick();
            drop(inv);
            std::thread::sleep(std::time::Duration::from_millis(pace));
        });
    }

    /// Events are flowing and someone watches: the event stream should be subscribed.
    pub fn subscribed(&self) -> bool {
        let s = self.lock();
        s.viewers > 0 && s.events_live
    }

    /// The timer. Lists the kinds that need it and returns how many it listed.
    pub fn tick(&self) -> usize {
        let now = (self.clock)();
        let (due, size_due): (Vec<String>, bool) = {
            let s = self.lock();
            if !s.watched(now) {
                return 0; // closed menu and tab: the cache answers
            }
            let polling = !s.events_live;
            let due = s
                .shelves
                .iter()
                .filter(|(_, sh)| {
                    !sh.busy
                        && (sh.dirty_since.is_some()
                            || sh.applied_epoch != s.epoch
                            || (polling && sh.last_try_ms.is_none_or(|t| now.saturating_sub(t) >= INTERVAL_MS)))
                })
                .map(|(k, _)| k.clone())
                .collect();
            let size_due = s.sizer.is_some() && !s.sizing && s.sized_ms.is_none_or(|t| now.saturating_sub(t) >= VOLUME_SIZES_EVERY_MS);
            (due, size_due)
        };
        if due.is_empty() && !size_due {
            return 0;
        }
        if !due.is_empty() {
            SAMPLER_TICKS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        let engine = self.probe.state();
        self.set_engine(engine.clone());
        if !awake(&engine) {
            return 0; // never wake a sleeping engine on a timer
        }
        if size_due {
            self.size_volumes(now);
        }
        due.iter().filter(|k| self.refresh(k).is_some()).count()
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use std::sync::Weak;
    use std::time::Duration;

    /// Test engine: counts `list` calls, can fail, sleep, or restart the inventory mid-call.
    pub(crate) struct FakeProbe {
        pub engine: Mutex<EngineState>,
        pub rows: Mutex<Vec<Row>>,
        pub fail: Mutex<Option<String>>,
        pub calls: AtomicUsize,
        pub delay_ms: AtomicU64,
        pub restart_during: Mutex<Option<Weak<Inventory>>>,
    }

    impl FakeProbe {
        pub(crate) fn new(engine: EngineState, rows: usize) -> Arc<Self> {
            let rows = (0..rows)
                .map(|i| Row {
                    id: format!("svc-{i:03}"),
                    kind: "service".into(),
                    name: format!("web{i}"),
                    owner_chat: "chat-a".into(),
                    state: "running".into(),
                    detail: String::new(),
                })
                .collect();
            Arc::new(Self {
                engine: Mutex::new(engine),
                rows: Mutex::new(rows),
                fail: Mutex::new(None),
                calls: AtomicUsize::new(0),
                delay_ms: AtomicU64::new(0),
                restart_during: Mutex::new(None),
            })
        }
        /// A running engine that lists `rows`.
        pub(crate) fn listing(rows: Vec<Row>) -> Arc<Self> {
            let probe = Self::new(EngineState::Ready, 0);
            *probe.rows.lock().unwrap() = rows;
            probe
        }
        pub(crate) fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    impl Probe for FakeProbe {
        fn state(&self) -> EngineState {
            self.engine.lock().unwrap().clone()
        }
        fn list(&self, kind: &str) -> Result<Vec<Row>, String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let delay = self.delay_ms.load(Ordering::SeqCst);
            if delay > 0 {
                std::thread::sleep(Duration::from_millis(delay));
            }
            if let Some(inv) = self.restart_during.lock().unwrap().take().and_then(|w| w.upgrade()) {
                inv.restart();
            }
            if let Some(why) = self.fail.lock().unwrap().clone() {
                return Err(why);
            }
            Ok(self.rows.lock().unwrap().iter().filter(|r| r.kind == kind).cloned().collect())
        }
    }

    pub(crate) fn fake_clock() -> (Clock, Arc<AtomicU64>) {
        let t = Arc::new(AtomicU64::new(1_000_000));
        let read = t.clone();
        (Arc::new(move || read.load(Ordering::SeqCst)), t)
    }

    pub(crate) fn setup(engine: EngineState, rows: usize) -> (Arc<Inventory>, Arc<FakeProbe>, Arc<AtomicU64>) {
        let probe = FakeProbe::new(engine, rows);
        let (clock, t) = fake_clock();
        let inv = Inventory::new(probe.clone(), KINDS, clock);
        inv.set_pace(None); // these tests drive `tick` themselves
        (inv, probe, t)
    }

    #[test]
    fn a_pod_taken_down_leaves_the_rows_at_once() {
        let (inv, probe, _) = setup(EngineState::Ready, 2);
        assert_eq!(inv.refresh("service").unwrap().rows.len(), 2);
        probe.rows.lock().unwrap().pop();
        relist_services(&inv);
        assert_eq!(inv.snapshot("service").unwrap().rows.len(), 1, "no wait for the next tick");
    }

    #[test]
    fn a_listing_begun_before_a_change_never_passes_for_the_one_after_it() {
        let (inv, probe, _) = setup(EngineState::Ready, 1);
        inv.refresh("service");
        // Marked by something earlier, and a listing under way for it, when a stack's start ends.
        inv.invalidate(Some("service"));
        probe.delay_ms.store(300, Ordering::SeqCst);
        let asked = probe.calls();
        let early = { let inv = inv.clone(); std::thread::spawn(move || inv.refresh("service")) };
        assert!(wait_until(|| probe.calls() > asked));
        relist_services(&inv);
        early.join().unwrap();
        assert_eq!(probe.calls(), asked + 1, "the listing under way is shared");
        assert!(inv.snapshot("service").unwrap().stale, "but its answer is older than the change");
        // So the next read lists again, and that answer counts.
        probe.delay_ms.store(0, Ordering::SeqCst);
        crate::sandbox::tools::services_fresh(&inv);
        assert_eq!(probe.calls(), asked + 2);
        assert!(!inv.snapshot("service").unwrap().stale);
    }

    #[test]
    fn engine_calls_do_not_grow_with_rows() {
        for n in [1, 100] {
            let (inv, probe, _) = setup(EngineState::Ready, n);
            let _v = inv.watch();
            assert_eq!(inv.tick(), KINDS.len());
            for _ in 0..50 {
                assert_eq!(inv.snapshot("service").unwrap().rows.len(), n);
            }
            assert_eq!(probe.calls(), KINDS.len(), "one call per kind for {n} rows");
            assert!(inv.snapshot("service").unwrap().live);
        }
    }

    #[test]
    fn a_pulled_image_names_the_chat_that_ran_it() {
        let rows = crate::sandbox::overview::parse_images(
            r#"[{"Id":"a7","Names":["docker.io/library/alpine:latest"],"Size":8000000,"Labels":{}},
                {"Id":"b2","Names":["localhost/api:1"],"Size":1,"Labels":{"ducky.chat":"chat-built"}}]"#,
        )
        .unwrap();
        let ran = vec![("alpine:latest".to_string(), "chat-old".to_string()), ("alpine:latest".to_string(), "chat-a".to_string()), ("api:1".to_string(), "chat-z".to_string())];
        let rows = with_runners(rows, &ran);
        assert_eq!(rows[0].owner_chat, "chat-a", "the last chat that ran it");
        let detail: serde_json::Value = serde_json::from_str(&rows[0].detail).unwrap();
        assert_eq!((&detail["conv_id"], detail["size_mb"].as_f64().unwrap() > 0.0), (&serde_json::json!("chat-a"), true));
        assert_eq!(rows[1].owner_chat, "chat-built", "a label wins");
        // A pinned pull: the digest name comes first, the chat asked for the bare name.
        let rows = crate::sandbox::overview::parse_images(
            r#"[{"Id":"c3","Names":["docker.io/library/alpine@sha256:1f2e","docker.io/library/alpine:latest"],"Size":1,"Labels":{}},
                {"Id":"d4","Names":["docker.io/library/busybox:1"],"Size":1,"Labels":{}}]"#,
        )
        .unwrap();
        let rows = with_runners(rows, &[("alpine".to_string(), "chat-p".to_string())]);
        let detail: serde_json::Value = serde_json::from_str(&rows[0].detail).unwrap();
        assert_eq!((rows[0].owner_chat.as_str(), &detail["conv_id"]), ("chat-p", &serde_json::json!("chat-p")), "the tab reads owner_chat and conv_id");
        assert_eq!(image_names(&rows[0]).len(), 2);
        assert_eq!(rows[1].owner_chat, "", "busybox:1 is not alpine");
        image_ran_by("", "chat-a");
        image_ran_by("alpine:latest", "");
        assert!(RAN_BY.lock().unwrap().iter().all(|(i, c)| !i.is_empty() && !c.is_empty()), "blank runs are not kept");
    }

    #[test]
    fn a_built_image_is_still_its_chats_after_a_restart() {
        let file = std::env::temp_dir().join(format!("ducky-ran-{}", crate::api::uuid4())).join("chats.json");
        assert_eq!(read_ran(&file), None, "no list yet");
        let mut ran = Vec::new();
        assert!(note_ran(&mut ran, "ducky-c1/plain:1", "c1") && note_ran(&mut ran, "alpine", "c1"));
        assert!(!note_ran(&mut ran, "ducky-c1/plain:1", "c1"), "known: nothing to write");
        assert!(note_ran(&mut ran, "alpine", "c2"), "another chat ran it since");
        write_ran(&file, &ran).unwrap();
        // As Podman lists a build's image: no label names a chat.
        let listed = r#"[{"Id":"a1","Names":["localhost/ducky-c1/plain:1"],"Size":1,"Labels":{"ducky.token":"t"}},{"Id":"b2","Names":["docker.io/library/alpine:latest"],"Size":1,"Labels":{}}]"#;
        let rows = with_runners(crate::sandbox::overview::parse_images(listed).unwrap(), &read_ran(&file).unwrap());
        assert_eq!(rows.iter().map(|r| r.owner_chat.as_str()).collect::<Vec<_>>(), ["c1", "c2"]);
        let _ = std::fs::remove_dir_all(file.parent().unwrap());
    }

    #[test]
    fn a_tick_moves_the_health_counters() {
        let (inv, _probe, _) = setup(EngineState::Ready, 3);
        let read = || (SAMPLER_TICKS.load(Ordering::SeqCst), ENGINE_CALLS.load(Ordering::SeqCst));
        let (ticks, calls) = read();
        assert_eq!(inv.tick(), 0, "nobody watches: no engine call");
        let _v = inv.watch();
        assert_eq!(inv.tick(), KINDS.len());
        // Other tests tick too (the counters are the process's): at least ours moved.
        let (ticks_after, calls_after) = read();
        assert!(ticks_after > ticks, "sampler_ticks");
        assert!(calls_after >= calls + KINDS.len() as u64, "engine_calls");
    }

    #[test]
    fn the_timer_measures_volume_sizes_only_while_watched_and_awake_and_not_again_too_soon() {
        let (inv, probe, t) = setup(EngineState::Ready, 1);
        let runs = Arc::new(AtomicUsize::new(0));
        let counted = runs.clone();
        inv.set_sizer(Arc::new(move || {
            counted.fetch_add(1, Ordering::SeqCst);
        }));
        inv.tick();
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(runs.load(Ordering::SeqCst), 0, "nobody watches: nothing measured");
        let _v = inv.watch();
        *probe.engine.lock().unwrap() = EngineState::Sleeping;
        inv.tick();
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(runs.load(Ordering::SeqCst), 0, "a sleeping engine is never woken to measure");
        *probe.engine.lock().unwrap() = EngineState::Ready;
        assert_eq!(inv.tick(), KINDS.len(), "the listing is not held up by the measurement");
        assert!(wait_until(|| runs.load(Ordering::SeqCst) == 1), "measured once the engine is awake");
        assert!(wait_until(|| !inv.lock().sizing), "the measurement's thread finished");
        t.fetch_add(INTERVAL_MS, Ordering::SeqCst);
        inv.tick();
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(runs.load(Ordering::SeqCst), 1, "not again inside its own interval");
        t.fetch_add(VOLUME_SIZES_EVERY_MS, Ordering::SeqCst);
        inv.tick();
        assert!(wait_until(|| runs.load(Ordering::SeqCst) == 2), "measured again after it");
    }

    /// A test inventory whose loop ticks every 5 ms of real time (the fake clock stays put).
    fn looping(engine: EngineState) -> (Arc<Inventory>, Arc<FakeProbe>, Arc<AtomicU64>) {
        let (inv, probe, t) = setup(engine, 3);
        inv.set_pace(Some(Duration::from_millis(5)));
        (inv, probe, t)
    }

    fn wait_until(what: impl Fn() -> bool) -> bool {
        for _ in 0..400 {
            if what() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        false
    }

    #[test]
    fn a_tab_read_starts_one_loop_and_two_reads_start_one() {
        let (inv, probe, _) = looping(EngineState::Ready);
        crate::sandbox::rows::rows(&inv, "", 0, "");
        crate::sandbox::rows::rows(&inv, "", 0, "");
        assert_eq!(inv.loops_started(), 1);
        assert!(wait_until(|| probe.calls() == KINDS.len()), "the loop listed every kind");
        assert!(wait_until(|| inv.snapshots().iter().all(|s| s.live)), "the rows turned live");
        std::thread::sleep(Duration::from_millis(30));
        assert_eq!(probe.calls(), KINDS.len(), "each kind listed once inside the interval");
        let sizes = crate::sandbox::overview::Sizes::new(Arc::new(|_| 0), fake_clock().0);
        let figures = |_: i64| -> (Option<f64>, Option<f64>) { (None, None) };
        let title = |_: &str| String::new();
        let input = crate::sandbox::overview::Inputs { sandboxes: Vec::new(), apps: Vec::new(), figures: &figures, title: &title, vm: Default::default() };
        crate::sandbox::overview::sandbox_overview(&inv, &sizes, input);
        assert_eq!(inv.loops_started(), 1, "the overview read joins the running loop");
    }

    #[test]
    fn the_loop_ends_fifteen_seconds_after_the_last_read() {
        let (inv, probe, t) = looping(EngineState::Ready);
        inv.touch();
        assert!(wait_until(|| probe.calls() == KINDS.len()));
        t.fetch_add(VIEW_MS - 1, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(30));
        assert!(inv.looping(), "still inside fifteen seconds");
        t.fetch_add(1, Ordering::SeqCst);
        assert!(wait_until(|| !inv.looping()), "the loop ended");
        let calls = probe.calls();
        t.fetch_add(INTERVAL_MS * 10, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(30));
        assert_eq!(probe.calls(), calls, "no Podman call once the tab is closed");
        inv.touch();
        assert_eq!(inv.loops_started(), 2, "a later read starts a new loop");
        assert!(wait_until(|| probe.calls() > calls));
    }

    #[test]
    fn the_closed_menu_overview_starts_no_loop() {
        let (inv, probe, _) = looping(EngineState::Ready);
        for _ in 0..20 {
            crate::sandbox::overview::overview(&inv);
        }
        std::thread::sleep(Duration::from_millis(30));
        assert_eq!(inv.loops_started(), 0);
        assert!(!inv.watched());
        assert_eq!(probe.calls(), 0);
    }

    #[test]
    fn a_sleeping_engine_is_not_probed_by_the_loop() {
        let (inv, probe, t) = looping(EngineState::Sleeping);
        crate::sandbox::rows::rows(&inv, "", 0, "");
        std::thread::sleep(Duration::from_millis(100));
        assert!(inv.looping());
        assert_eq!(probe.calls(), 0, "the loop never wakes a sleeping engine");
        assert!(!inv.snapshot("service").unwrap().live);
        t.fetch_add(VIEW_MS, Ordering::SeqCst);
        assert!(wait_until(|| !inv.looping()));
    }

    #[test]
    fn the_loop_holds_no_strong_reference() {
        let (inv, _, _) = looping(EngineState::Sleeping);
        inv.touch();
        let weak = Arc::downgrade(&inv);
        drop(inv);
        assert!(wait_until(|| weak.upgrade().is_none()), "dropping the last Arc frees the inventory");
    }

    const SERVICES_PS: &str = r#"[
      {"Id":"c-web","Names":["shop-web-1"],"Image":"localhost/shop:latest","State":"running","Status":"Up 10 minutes (healthy)",
       "StartedAt":400,"Restarts":0,"Created":300,
       "Labels":{"ducky.chat":"chat-1","com.docker.compose.project":"shop","com.docker.compose.service":"web",
                 "com.docker.compose.config-hash":"abc123","DB_PASSWORD":"hunter2"},
       "Ports":[{"host_port":8080,"range":1}]},
      {"Id":"c-api","Names":["api"],"Image":"python:3.12","State":"exited","Status":"Exited (0)","Labels":{"ducky.chat":"chat-2","ducky.revision":"7"}},
      {"Id":"c-box","Names":["ducky-box-chat-1"],"Image":"ducky-box","State":"running","Labels":{"ducky.chat":"chat-1","ducky.box":"1"}}
    ]"#;

    fn with_services(engine: EngineState) -> (Arc<Inventory>, Arc<FakeProbe>) {
        let (inv, probe, _) = setup(engine, 0);
        *probe.rows.lock().unwrap() = crate::sandbox::rows::parse_ps(SERVICES_PS).unwrap();
        inv.refresh("service");
        (inv, probe)
    }

    #[test]
    fn a_cached_service_row_becomes_a_service() {
        let (inv, probe) = with_services(EngineState::Ready);
        let calls = probe.calls();
        let all = services_of(&inv);
        assert_eq!(probe.calls(), calls, "reads the cache only");
        assert_eq!(all.len(), 2, "the VM box is not a service");
        let web = all.iter().find(|s| s.service == "web").unwrap();
        assert_eq!((web.owner.as_str(), web.project.as_str(), web.row.as_str()), ("chat-1", "shop", "shop-web-1"));
        assert!(web.running && !web.restarting);
        assert_eq!(web.healthy, Some(true));
        assert_eq!(web.up_secs, 600);
        assert_eq!(web.image, "localhost/shop:latest");
        assert_eq!(web.revision, "c-web");
        assert_eq!(web.ports, vec![8080]);
        assert_eq!(web.config, vec![("com.docker.compose.config-hash".to_string(), "abc123".to_string())]);
        assert!(!format!("{all:?}").contains("hunter2"), "other labels never leave");
        assert_eq!(web.seq, inv.snapshot("service").unwrap().revision);
    }

    #[test]
    fn a_cold_cache_gives_no_services_and_probes_nothing() {
        let (inv, probe, _) = setup(EngineState::Ready, 0);
        *probe.rows.lock().unwrap() = crate::sandbox::rows::parse_ps(SERVICES_PS).unwrap();
        assert!(services_of(&inv).is_empty());
        assert_eq!(probe.calls(), 0);
        let (asleep, probe) = with_services(EngineState::Sleeping);
        assert!(services_of(&asleep).is_empty(), "a sleeping engine was never listed");
        assert_eq!(probe.calls(), 0);
    }

    #[test]
    fn another_chats_service_keeps_its_own_owner() {
        let (inv, _) = with_services(EngineState::Ready);
        let api = services_of(&inv).into_iter().find(|s| s.row == "api").unwrap();
        assert_eq!(api.owner, "chat-2");
        assert_eq!((api.project.as_str(), api.service.as_str()), ("", "api"));
        assert!(!api.running);
        assert_eq!(api.revision, "7");
        assert_eq!(api.healthy, None);
        inv.set_engine(EngineState::Sleeping);
        assert!(services_of(&inv).iter().all(|s| !s.running), "a saved row is never reported running");
    }

    fn owner1() -> vm::OwnerKey {
        vm::OwnerKey::new("chat-1", "box-1")
    }

    fn one_running_cluster() -> Vec<(String, vm::OwnerKey, bool)> {
        vec![(vm::cluster::cluster_name(&owner1()), owner1(), true)]
    }

    static ASKED: AtomicUsize = AtomicUsize::new(0);
    fn counted_clusters() -> Vec<(String, vm::OwnerKey, bool)> {
        ASKED.fetch_add(1, Ordering::SeqCst);
        one_running_cluster()
    }

    fn foreign_clusters() -> Vec<(String, vm::OwnerKey, bool)> {
        vec![
            ("kind".into(), owner1(), true),                                            // someone's own kind cluster
            (vm::cluster::cluster_name(&vm::OwnerKey::new("chat-2", "box")), owner1(), true), // a name that isn't chat-1's
            ("ducky-x-00000000".into(), vm::OwnerKey::new("", "box"), true),             // no owner chat
            (vm::cluster::cluster_name(&owner1()), owner1(), false),
        ]
    }

    fn cluster_inventory(engine: vm::FakeEngine, list: ClusterList) -> (Arc<Inventory>, Arc<vm::FakeEngine>) {
        let engine = Arc::new(engine);
        let probe = Arc::new(PodmanProbe::new(engine.clone(), vm::OwnerKey::new("ducky", "box")).with_clusters(list));
        let inv = Inventory::new(probe, KINDS, fake_clock().0);
        inv.set_pace(None);
        (inv, engine)
    }

    #[test]
    fn a_running_cluster_is_a_row_with_its_owner() {
        let (inv, engine) = cluster_inventory(vm::FakeEngine::ready(), one_running_cluster);
        let snap = inv.refresh("cluster").unwrap();
        assert_eq!(snap.rows.len(), 1);
        let row = &snap.rows[0];
        assert_eq!((row.kind.as_str(), row.owner_chat.as_str(), row.state.as_str()), ("cluster", "chat-1", "running"));
        assert_eq!(row.name, vm::cluster::cluster_name(&owner1()));
        let d: serde_json::Value = serde_json::from_str(&row.detail).unwrap();
        assert_eq!(d["project"], "box-1");
        assert_eq!(engine.executions(), 0, "a registry read, no podman call");
        assert_eq!(engine.starts(), 0);
    }

    #[test]
    fn a_sleeping_engine_lists_no_clusters_and_stays_asleep() {
        let (inv, engine) = cluster_inventory(vm::FakeEngine::sleeping(), counted_clusters);
        let _v = inv.watch();
        inv.tick();
        let snap = inv.refresh("cluster").unwrap();
        assert!(snap.rows.is_empty() && !snap.known);
        assert_eq!(ASKED.load(Ordering::SeqCst), 0, "the registry is not even read");
        assert_eq!((engine.starts(), engine.executions()), (0, 0));
        assert_eq!(vm::Health::state(&*engine), EngineState::Sleeping);
    }

    #[test]
    fn a_foreign_cluster_is_never_listed() {
        let (inv, _) = cluster_inventory(vm::FakeEngine::ready(), foreign_clusters);
        let rows = inv.refresh("cluster").unwrap().rows;
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!((rows[0].owner_chat.as_str(), rows[0].state.as_str()), ("chat-1", "stopped"));
    }

    const WATCH_PS: &str = r#"[
      {"Id":"w1","Names":["ducky-c1-web"],"Image":"nginx","State":"running","Labels":{"ducky.chat":"c1"}},
      {"Id":"w2","Names":["shop-web-1"],"Image":"node","State":"running",
       "Labels":{"ducky.chat":"c2","com.docker.compose.project":"shop","com.docker.compose.service":"web"}},
      {"Id":"w3","Names":["shop-db-1"],"Image":"postgres","State":"running",
       "Labels":{"ducky.chat":"c2","com.docker.compose.project":"shop","com.docker.compose.service":"db"}},
      {"Id":"w4","Names":["ducky-box-c1"],"Image":"ducky-box","State":"running","Labels":{"ducky.chat":"c1","ducky.box":"1"}}
    ]"#;

    fn c1_cluster() -> String {
        vm::cluster::cluster_name(&vm::OwnerKey::new("c1", "c1"))
    }

    /// A ready inventory with WATCH_PS listed and one registry cluster for c1; `listed=false` leaves it cold.
    fn watch_inventory(listed: bool) -> (Arc<Inventory>, Arc<FakeProbe>) {
        let (inv, probe, _) = setup(EngineState::Ready, 0);
        let mut rows = crate::sandbox::rows::parse_ps(WATCH_PS).unwrap();
        rows.push(Row { id: c1_cluster(), kind: "cluster".into(), name: c1_cluster(), owner_chat: "c1".into(), state: "running".into(), detail: "{}".into() });
        *probe.rows.lock().unwrap() = rows;
        if listed {
            inv.refresh("service");
            inv.refresh("cluster");
        }
        (inv, probe)
    }

    #[test]
    fn the_cache_gives_the_watchdog_its_rows() {
        use crate::sandbox::stats::Measure;
        use crate::sandbox::watchdog::Kind;
        let (cold, probe) = watch_inventory(false);
        assert!(watched_of(&cold).is_empty());
        assert_eq!(probe.calls(), 0, "a cold cache probes nothing");

        let (inv, probe) = watch_inventory(true);
        let calls = probe.calls();
        let all = watched_of(&inv);
        assert_eq!(probe.calls(), calls, "cache only");
        assert_eq!(all.len(), 3, "{all:?}");
        let web = all.iter().find(|w| w.target.name == "ducky-c1-web").unwrap();
        assert_eq!((web.kind, web.target.kind.as_str(), web.target.sandbox.as_str()), (Kind::Container, "container", "c1"));
        assert_eq!(web.target.measure, Measure::Containers(vec!["ducky-c1-web".into()]));
        let shop = all.iter().find(|w| w.target.name == "shop").unwrap();
        assert_eq!(shop.target.kind, "stack");
        assert_eq!(shop.target.measure, Measure::Containers(vec!["shop-web-1".into(), "shop-db-1".into()]));
        let cluster = all.iter().find(|w| w.kind == Kind::Cluster).unwrap();
        assert_eq!(cluster.target.name, c1_cluster());
        assert_eq!(cluster.target.measure, Measure::Containers(vec![format!("{}-control-plane", c1_cluster())]));
        assert!(!all.iter().any(|w| w.target.name.contains("ducky-box")), "a VM box is not watched as a row");
    }

    #[test]
    fn limit_rows_are_one_chats_only() {
        use crate::sandbox::vm::limits::RowKind;
        let (inv, _) = watch_inventory(true);
        let c1 = limit_rows_of(&inv, "c1");
        let names: Vec<&str> = c1.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, ["ducky-c1-web".to_string(), c1_cluster()].iter().map(String::as_str).collect::<Vec<_>>());
        assert_eq!((c1[0].kind, c1[0].container.as_deref()), (RowKind::Container, Some("ducky-c1-web")));
        assert_eq!(c1[1].kind, RowKind::Cluster);
        let c2 = limit_rows_of(&inv, "c2");
        assert_eq!(c2.iter().map(|r| (r.name.as_str(), r.kind)).collect::<Vec<_>>(), vec![("shop/web", RowKind::Service), ("shop/db", RowKind::Service)]);
        assert!(limit_rows_of(&inv, "c3").is_empty());
        assert!(limit_rows_of(&inv, "").is_empty());
    }

    #[test]
    fn shared_gives_the_same_instance_twice() {
        let slot = std::sync::OnceLock::new();
        let built = AtomicUsize::new(0);
        let make = || {
            built.fetch_add(1, Ordering::SeqCst);
            Some(FakeProbe::new(EngineState::Ready, 0) as Arc<dyn Probe>)
        };
        let a = shared_in(&slot, make).unwrap();
        let b = shared_in(&slot, make).unwrap();
        assert!(Arc::ptr_eq(&a, &b));
        assert_eq!(built.load(Ordering::SeqCst), 1, "the engine is fetched once");
    }

    #[test]
    fn shared_is_none_without_an_engine_and_starts_nothing() {
        let slot = std::sync::OnceLock::new();
        let asked = AtomicUsize::new(0);
        let none = || {
            asked.fetch_add(1, Ordering::SeqCst);
            None
        };
        assert!(shared_in(&slot, none).is_none());
        assert!(shared_in(&slot, none).is_none());
        assert_eq!(asked.load(Ordering::SeqCst), 2, "a later call tries again");
        assert!(slot.get().is_none(), "nothing built");
        // Built with an engine: nothing was asked of it (no listing, no state read yet).
        let inv = shared_in(&slot, || Some(FakeProbe::new(EngineState::Sleeping, 0) as Arc<dyn Probe>)).unwrap();
        let snap = inv.snapshot("service").unwrap();
        assert!(!snap.known && snap.revision == 0 && snap.last_seen_ms.is_none());
        assert!(inv.lock().sizer.is_some(), "the shared inventory measures volume sizes on its timer");
    }

    /// The shared machine and chat-a's own, as one list.
    fn two_machines() -> (Machines, Arc<FakeProbe>, Arc<FakeProbe>) {
        let row = |id: &str, kind: &str, name: &str, chat: &str, state: &str| Row { id: id.into(), kind: kind.into(), name: name.into(), owner_chat: chat.into(), state: state.into(), detail: "{}".into() };
        let shared = FakeProbe::listing(vec![row("s1", "service", "api", "chat-b", "running"), row("abc", "image", "alpine", "", "")]);
        let own = FakeProbe::listing(vec![row("o1", "service", "web", "chat-a", "running"), row("abc", "image", "alpine", "", "")]);
        let every: Vec<(Machine, Arc<dyn Probe>)> = vec![(Machine::Shared, shared.clone()), (Machine::own("chat-a").unwrap(), own.clone())];
        (Machines::new(Box::new(move || every.clone())), shared, own)
    }

    #[test]
    fn all_machines_are_one_list_and_a_row_says_which_has_it() {
        let (all, _, _) = two_machines();
        let names = |kind: &str| all.list(kind).unwrap().into_iter().map(|r| (r.id, r.owner_chat)).collect::<Vec<_>>();
        let pairs = |list: &[(&str, &str)]| list.iter().map(|(id, chat)| (id.to_string(), chat.to_string())).collect::<Vec<_>>();
        assert_eq!(names("service"), pairs(&[("s1", "chat-b"), ("o1", "chat-a")]));
        // The same image in both: two rows with two ids, and the own machine's is its chat's.
        assert_eq!(names("image"), pairs(&[("abc", ""), ("abc@chat-a", "chat-a")]));
        let own = Machine::own("chat-a").unwrap();
        assert_eq!(image_place("abc@chat-a"), ("abc", own.clone()));
        assert_eq!(all.list("image").unwrap().iter().map(machine_of).collect::<Vec<_>>(), [Machine::Shared, own]);
        for plain in ["abc", "sha256:abc", "docker.io/library/alpine@sha256:77"] {
            assert_eq!(image_place(plain), (plain, Machine::Shared));
        }
    }

    #[test]
    fn a_machine_that_sleeps_hides_nothing_of_the_other() {
        let (all, shared, own) = two_machines();
        all.list("service").unwrap();
        *shared.engine.lock().unwrap() = EngineState::Sleeping;
        assert_eq!(all.state(), EngineState::Ready, "one is awake");
        let asked = shared.calls();
        let rows = all.list("service").unwrap();
        assert_eq!(rows.iter().map(|r| (r.name.as_str(), r.state.as_str())).collect::<Vec<_>>(), [("api", "exited"), ("web", "running")]);
        assert_eq!(shared.calls(), asked, "never asked while it sleeps");
        *own.engine.lock().unwrap() = EngineState::Sleeping;
        assert_eq!(all.state(), EngineState::Sleeping);
    }

    #[test]
    fn an_own_machine_in_trouble_keeps_its_rows_and_only_the_shared_ones_is_an_error() {
        let (all, shared, own) = two_machines();
        all.list("service").unwrap();
        *own.fail.lock().unwrap() = Some("timed out".into());
        let rows = all.list("service").unwrap();
        assert_eq!(rows.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(), ["api", "web"]);
        *shared.fail.lock().unwrap() = Some("timed out".into());
        assert_eq!(all.list("service"), Err("timed out".to_string()));
    }

    #[test]
    fn podman_is_never_run_while_the_vm_sleeps() {
        let engine = Arc::new(vm::FakeEngine::sleeping());
        let probe = Arc::new(PodmanProbe::new(engine.clone(), vm::OwnerKey::new("chat-a", "box")));
        let inv = Inventory::new(probe, KINDS, fake_clock().0);
        let _v = inv.watch();
        inv.tick();
        inv.refresh("service");
        assert_eq!((engine.executions(), engine.starts()), (0, 0));
        assert!(!inv.snapshot("service").unwrap().known);
    }

    #[test]
    fn two_readers_share_one_refresh() {
        let (inv, probe, _) = setup(EngineState::Ready, 100);
        probe.delay_ms.store(200, Ordering::SeqCst);
        let readers: Vec<_> = (0..2)
            .map(|_| {
                let inv = inv.clone();
                std::thread::spawn(move || inv.refresh("service").unwrap().rows.len())
            })
            .collect();
        let got: Vec<usize> = readers.into_iter().map(|h| h.join().unwrap()).collect();
        assert_eq!(got, vec![100, 100]);
        assert_eq!(probe.calls(), 1);
    }

    #[test]
    fn a_sleeping_engine_keeps_saved_rows_and_is_never_probed() {
        let (inv, probe, t) = setup(EngineState::Ready, 3);
        let _v = inv.watch();
        inv.tick();
        let seen = inv.snapshot("service").unwrap().last_seen_ms;
        let before = probe.calls();
        *probe.engine.lock().unwrap() = EngineState::Sleeping;
        t.fetch_add(120_000, Ordering::SeqCst);
        assert_eq!(inv.tick(), 0);
        let snap = inv.refresh("service").unwrap();
        assert_eq!(probe.calls(), before, "no probe while asleep");
        assert_eq!(snap.rows.len(), 3);
        assert!(snap.stale && !snap.live);
        assert_eq!(snap.last_seen_ms, seen);
        assert_eq!(engine_word(&snap.engine), "sleeping");
    }

    /// The idle stop began between the look at the engine and the listing.
    #[test]
    fn an_engine_that_falls_asleep_under_the_listing_keeps_its_rows_without_an_error() {
        struct FallsAsleep(AtomicUsize);
        impl Probe for FallsAsleep {
            fn state(&self) -> EngineState {
                if self.0.load(Ordering::SeqCst) < 2 { EngineState::Ready } else { EngineState::Sleeping }
            }
            fn list(&self, kind: &str) -> Result<Vec<Row>, String> {
                match self.0.fetch_add(1, Ordering::SeqCst) {
                    0 => FakeProbe::new(EngineState::Ready, 3).list(kind),
                    _ => Err("the sandbox VM is asleep".into()),
                }
            }
        }
        let inv = Inventory::new(Arc::new(FallsAsleep(AtomicUsize::new(0))), KINDS, fake_clock().0);
        inv.set_pace(None);
        assert!(inv.refresh("service").unwrap().live);
        let snap = inv.refresh("service").unwrap();
        assert_eq!((snap.rows.len(), snap.error.as_deref(), engine_word(&snap.engine)), (3, None, "sleeping"));
        assert!(snap.stale && !snap.live);
    }

    #[test]
    fn a_failed_probe_is_not_zero() {
        let (inv, probe, _) = setup(EngineState::Ready, 4);
        inv.refresh("service");
        *probe.fail.lock().unwrap() = Some("engine timed out".into());
        let snap = inv.refresh("service").unwrap();
        assert_eq!(snap.rows.len(), 4);
        assert_eq!(snap.error.as_deref(), Some("engine timed out"));
        assert!(snap.stale && !snap.live && snap.known);
        let (never, probe2, _) = setup(EngineState::Ready, 0);
        *probe2.fail.lock().unwrap() = Some("no".into());
        assert!(!never.refresh("service").unwrap().known);
    }

    #[test]
    fn a_deleted_row_leaves_at_once_and_an_older_list_never_brings_it_back() {
        let (inv, probe, _) = setup(EngineState::Ready, 2);
        let ids = |snap: Option<Snapshot>| snap.unwrap().rows.into_iter().map(|r| r.id).collect::<Vec<_>>();
        assert_eq!(ids(inv.refresh("service")), ["svc-000", "svc-001"]);
        let picked = inv.snapshot("service").unwrap().changed;
        // A list asked before the delete ended, answered after it: it still names the row.
        probe.delay_ms.store(400, Ordering::SeqCst);
        let asked = probe.calls();
        let late = { let inv = inv.clone(); std::thread::spawn(move || inv.refresh("service")) };
        assert!(wait_until(|| probe.calls() > asked));
        inv.gone("service", |row| row.id == "svc-000");
        assert_eq!(ids(inv.snapshot("service")), ["svc-001"], "gone while the engine still lists");
        let changed = inv.snapshot("service").unwrap().changed;
        assert!(changed > picked, "a click picked before the delete is an older one");
        assert_eq!(ids(late.join().unwrap()), ["svc-001"], "the older list does not bring it back");
        let snap = inv.snapshot("service").unwrap();
        assert!(snap.stale && snap.changed == changed, "still to be listed again, and nothing else changed");
        // The engine is late: its list fails, the rows stay without the deleted one.
        probe.delay_ms.store(0, Ordering::SeqCst);
        *probe.fail.lock().unwrap() = Some("timed out".into());
        assert_eq!(ids(inv.refresh("service")), ["svc-001"]);
        // A new container with the old one's name is another id: it shows.
        *probe.fail.lock().unwrap() = None;
        probe.rows.lock().unwrap()[0].id = "svc-new".into();
        let snap = inv.refresh("service").unwrap();
        assert!(!snap.stale && snap.changed > changed);
        assert_eq!((snap.rows[0].id.as_str(), snap.rows[0].name.as_str(), snap.rows.len()), ("svc-new", "web0", 2));
        // A list asked after the delete is believed as it is.
        probe.rows.lock().unwrap()[0].id = "svc-000".into();
        assert_eq!(ids(inv.refresh("service")), ["svc-000", "svc-001"]);
    }

    #[test]
    fn invalidate_lists_once_and_the_timer_waits_its_interval() {
        let (inv, probe, t) = setup(EngineState::Ready, 2);
        let _v = inv.watch();
        inv.tick();
        let base = probe.calls();
        assert_eq!(inv.tick(), 0, "nothing due inside the interval");
        inv.invalidate(Some("service"));
        assert!(inv.snapshot("service").unwrap().stale);
        assert_eq!(inv.tick(), 1);
        assert_eq!(probe.calls(), base + 1);
        t.fetch_add(INTERVAL_MS, Ordering::SeqCst);
        assert_eq!(inv.tick(), KINDS.len());
    }

    #[test]
    fn events_replace_polling_and_a_gap_lists_everything_once() {
        let (inv, probe, t) = setup(EngineState::Ready, 2);
        let _v = inv.watch();
        inv.tick();
        inv.event(1, "service");
        assert!(inv.subscribed());
        assert_eq!(inv.tick(), 1);
        t.fetch_add(INTERVAL_MS * 10, Ordering::SeqCst);
        assert_eq!(inv.tick(), 0, "events flowing: no timer polling");
        inv.event(2, "volume");
        inv.event(2, "volume"); // repeat ignored
        assert_eq!(inv.tick(), 1);
        let base = probe.calls();
        inv.event(5, "service"); // missed 3 and 4
        assert_eq!(inv.tick(), KINDS.len());
        assert_eq!(probe.calls(), base + KINDS.len());
        assert_eq!(inv.tick(), 0);
    }

    #[test]
    fn a_lost_stream_backs_off_and_refreshes_once() {
        let (inv, _probe, _) = setup(EngineState::Ready, 1);
        let _v = inv.watch();
        inv.event(1, "service");
        let waits: Vec<u64> = (0..7).map(|_| inv.events_lost()).collect();
        assert_eq!(waits, vec![1_000, 2_000, 4_000, 8_000, 16_000, 30_000, 30_000]);
        assert!(!inv.subscribed());
        assert_eq!(inv.tick(), KINDS.len());
    }

    #[test]
    fn a_restart_drops_late_answers_and_holds_live_controls() {
        let (inv, probe, _) = setup(EngineState::Ready, 2);
        inv.refresh("service");
        assert!(inv.snapshot("service").unwrap().live);
        probe.rows.lock().unwrap().clear();
        *probe.restart_during.lock().unwrap() = Some(Arc::downgrade(&inv));
        let snap = inv.refresh("service").unwrap();
        assert_eq!(snap.rows.len(), 2, "the pre-restart answer was dropped");
        assert!(!snap.live && snap.stale);
        let snap = inv.refresh("service").unwrap();
        assert!(snap.live && snap.rows.is_empty());
        assert_eq!(snap.epoch, 2);
    }

    #[test]
    fn the_last_viewer_leaving_stops_the_timer() {
        let (inv, probe, t) = setup(EngineState::Ready, 2);
        let a = inv.watch();
        let b = inv.watch();
        inv.event(1, "service");
        inv.tick();
        drop(a);
        assert!(inv.subscribed());
        drop(b);
        assert!(!inv.subscribed());
        let base = probe.calls();
        inv.invalidate(None);
        t.fetch_add(INTERVAL_MS * 100, Ordering::SeqCst);
        for _ in 0..10 {
            assert_eq!(inv.tick(), 0);
        }
        assert_eq!(probe.calls(), base);
        assert_eq!(inv.snapshot("service").unwrap().rows.len(), 2, "closed menu reads the cache");
    }
}
