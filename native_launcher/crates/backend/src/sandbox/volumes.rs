//! Persistent named volumes (S7.15). A stack's `volumes:` entries (and supported Kubernetes
//! claims) get a stable engine name owned by one chat and project, recorded with the S6.17
//! inventory's generation/revision idea. Stop, down, rebuild and an explicit sandbox clear keep
//! the data: clear and a deleted chat move it to the owner's retained list, and the index lives
//! in its own file so it outlives the chat. Only a local person deletes a volume, through a
//! short-lived confirmation bound to the owner, generation and revision, rechecked under lock.
//!
//! A restored copy ([`Volumes::register_restored`]) is retained data in the same index. A
//! cutover ([`Volumes::cut_over`]) makes the declared volume resolve to the copy's engine
//! volume and keeps the old engine volume as a retained rollback entry; nothing is deleted.
//!
//! An attach ([`Volumes::attach`]) records that another stack's service or a lone container
//! of the SAME chat mounts the volume too, read-only or read-write; [`attach`] re-applies the
//! record on every recreate. One writer at a time; detach never deletes data, and a volume
//! attached elsewhere is not deleted until it is detached.

#![allow(clippy::disallowed_methods)] // sync code: async callers wrap it in spawn_blocking, as [`tab`] does

// ponytail: hung off this file so `sandbox/mod.rs` stays untouched; move to mod.rs when it next changes.
#[path = "volume_attach.rs"]
pub mod attach;

use std::collections::{BTreeMap, BTreeSet};
use std::hash::{BuildHasher, Hasher};
use std::path::PathBuf;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};
use std::ops::{Deref, DerefMut};

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use super::panel::{refusal, unsupported};
use crate::api::Api;

/// How long a delete confirmation stays good, in seconds.
pub const CONFIRM_SECS: u64 = 120;

/// A project or volume name: no paths, no registry/other-project references.
static PART: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[a-z0-9][a-z0-9_-]{0,62}$").expect("part"));

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct VolumeKey {
    pub chat: String,
    pub project: String,
    pub name: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Volume,
    Claim,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Attached,
    /// Detached by a clear or a deleted chat; kept for the owner until a person deletes it.
    Retained,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Volume {
    pub key: VolumeKey,
    pub kind: Kind,
    pub engine: String,
    /// Bumps when the volume is re-attached after being retained.
    pub generation: u64,
    /// Bumps on every change a delete confirmation must not miss.
    pub revision: u64,
    /// Live containers mounting it.
    pub mounts: BTreeSet<String>,
    /// Running stacks/services that use it.
    pub dependents: BTreeSet<String>,
    pub last_used: u64,
    pub size: Option<u64>,
    pub state: State,
    /// Other targets of the owner's chat that mount it too: target id (`<stack>/<service>` or
    /// `container:<name>`) -> how. Indexes written before attaches existed read empty.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub attached_to: BTreeMap<String, Attach>,
    /// Found in the engine with no record of its own ([`Volumes::adopt`]): its owner is read
    /// from the volume's label or name, not from a stack that declared it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub found: bool,
}

/// How an attached target mounts a volume.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    Ro,
    Rw,
}

impl Mode {
    /// `ro` / `read-only` or `rw` / `read-write`; nothing given is read-only.
    pub fn parse(text: &str) -> Result<Mode, String> {
        match text.trim().to_ascii_lowercase().as_str() {
            "" | "ro" | "read-only" | "readonly" => Ok(Mode::Ro),
            "rw" | "read-write" | "readwrite" => Ok(Mode::Rw),
            other => Err(format!("mode is 'ro' (read-only) or 'rw' (read-write), not {other:?}")),
        }
    }

    pub fn word(self) -> &'static str {
        match self {
            Mode::Ro => "ro",
            Mode::Rw => "rw",
        }
    }
}

/// One attach: the mode and where in the target's containers the volume appears.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attach {
    pub mode: Mode,
    pub path: String,
}

/// An absolute path inside a container: not `/`, no `..`, no `:`.
pub fn container_path_ok(path: &str) -> bool {
    path.starts_with('/') && path != "/" && !path.contains(':') && !path.split('/').any(|part| part == "..")
}

/// A bind mount: plain sandbox files, gone when the sandbox folder is cleared.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Bind {
    pub chat: String,
    pub project: String,
    pub path: String,
}

/// Who asks for a delete. Only a local person may delete a named volume.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Actor {
    LocalPerson,
    Agent,
    Prune,
    Uninstall,
    Bulk,
}

/// The engine side of a delete; the container owner plugs its Podman call in here.
pub trait VolumeEngine {
    fn available(&self) -> bool;
    fn remove(&self, engine_name: &str) -> Result<(), String>;
}

#[derive(Clone, Debug, Serialize)]
pub struct Confirmation {
    pub token: String,
    pub engine: String,
    /// Exactly what goes: shown to the person before they confirm.
    pub scope: Value,
    pub expires: u64,
}

/// Why a retained entry that no stack declares is in the index.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    /// A verified restored copy, not used by any service yet.
    Restored,
    /// The engine volume a declared volume used before a cutover, kept for rollback.
    Rollback,
}

/// The record of a restored copy or a rollback volume. Such an entry's `key.name` is its own
/// engine name (never a declarable name), so no stack mounts it by accident.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Link {
    pub role: Role,
    /// The declared volume name its data belongs to.
    pub of: String,
    /// Restored: the engine volume it was restored from. Rollback: the one that replaced it.
    pub from: String,
    /// The declared volume's generation when this was recorded.
    pub generation: u64,
}

struct Pending {
    chat: String,
    engine: String,
    generation: u64,
    revision: u64,
    expires: u64,
}

#[derive(Default, Serialize, Deserialize)]
struct Index {
    volumes: BTreeMap<String, Volume>,
    binds: BTreeSet<Bind>,
    /// Engine name -> why that retained entry exists (restored copies, rollback volumes).
    #[serde(default)]
    links: BTreeMap<String, Link>,
    /// Canonical engine name of a declared volume -> the engine volume it uses since a cutover.
    #[serde(default)]
    resolved: BTreeMap<String, String>,
    #[serde(skip)]
    pending: BTreeMap<String, Pending>,
}

pub struct Volumes {
    path: Option<PathBuf>,
    index: Mutex<Index>,
    /// The file's modified time and length as this instance last read or wrote it: another
    /// process's write (the VM removal forgetting its volumes) is read again on the next use.
    seen: Mutex<(Option<std::time::SystemTime>, Option<u64>)>,
}

/// The index with every other process kept out of its file while it lives (`Volumes::lock`).
struct Held<'a> {
    ix: MutexGuard<'a, Index>,
    _file: Option<std::fs::File>,
}

impl Deref for Held<'_> {
    type Target = Index;
    fn deref(&self) -> &Index {
        &self.ix
    }
}

impl DerefMut for Held<'_> {
    fn deref_mut(&mut self) -> &mut Index {
        &mut self.ix
    }
}

/// `<index>.lock`, held exclusively. None when it can't be opened: the index still works for
/// this process, as it did before there was a lock.
#[allow(clippy::disallowed_methods)] // a small lock file; callers already do file IO here
fn hold_index_lock(path: &std::path::Path) -> Option<std::fs::File> {
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let file = std::fs::OpenOptions::new().create(true).append(true).read(true).open(path.with_extension("lock")).ok()?;
    file.lock().ok()?;
    Some(file)
}

fn modified(path: &std::path::Path) -> Option<std::time::SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

/// The engine name for a key: `ducky-vol-<chat>.<project>.<name>`. Parts never contain `.`,
/// so the name is unambiguous; a chat id that sanitizes onto another one is a collision
/// [`Volumes::declare`] refuses.
pub fn engine_name(key: &VolumeKey) -> String {
    let chat: String = key.chat.to_lowercase().chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '-' }).collect();
    format!("ducky-vol-{chat}.{}.{}", key.project, key.name)
}

/// One `ducky-vol-*` volume in the engine: its name, and the chat its `ducky.chat` label names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EngineVolume {
    pub name: String,
    pub chat: Option<String>,
}

/// Ducky's saved-data volumes in a `podman volume ls --format json` answer: the VM removal
/// counts exactly these, and the Volumes page lists every one of them ([`Volumes::adopt`]).
pub fn engine_volumes(json: &str) -> Result<Vec<EngineVolume>, String> {
    let list: Vec<Value> = serde_json::from_str(json.trim()).map_err(|e| format!("podman volume ls: {e}"))?;
    Ok(list
        .iter()
        .filter_map(|v| {
            let name = v["Name"].as_str().filter(|n| n.starts_with("ducky-vol-"))?;
            let chat = v["Labels"]["ducky.chat"].as_str().filter(|c| !c.trim().is_empty()).map(String::from);
            Some(EngineVolume { name: name.into(), chat })
        })
        .collect())
}

/// One container that holds a volume.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct User {
    /// Empty for a lone container.
    pub stack: String,
    /// The service, or the lone container's plain name.
    pub service: String,
    /// The engine's container name.
    pub container: String,
    pub writes: bool,
    pub running: bool,
}

/// Who uses this engine volume, attached ones included, writers first. A container outside
/// Ducky's record is a refusal.
pub fn users(volume: &str) -> Result<Vec<User>, String> {
    let v = super::containers::live_volumes()?.by_engine(volume).ok_or_else(|| format!("{volume} is not a volume Ducky knows"))?;
    let filter = format!("volume={volume}");
    let machine = super::vm::machine_of(&v.key.chat);
    let names = podman_text(&machine, &["ps", "--all", "--filter", &filter, "--format", "{{.Names}}"], 30)?;
    let names: Vec<&str> = names.lines().map(str::trim).filter(|n| !n.is_empty()).collect();
    if names.is_empty() {
        return Ok(Vec::new());
    }
    let inspect: Vec<&str> = ["container", "inspect"].into_iter().chain(names).collect();
    users_of(&v, &podman_text(&machine, &inspect, 30)?)
}

/// [`users`] from a `podman container inspect` answer. A container is known when it carries the
/// owner's chat and is of the volume's own stack or project, or is attached ([`attach`]).
fn users_of(v: &Volume, inspected: &str) -> Result<Vec<User>, String> {
    let list: Vec<Value> = serde_json::from_str(inspected.trim()).map_err(|e| format!("podman container inspect: {e}"))?;
    let mut out = Vec::new();
    for c in &list {
        let mounts: Vec<&Value> = c["Mounts"].as_array().into_iter().flatten().filter(|m| m["Name"] == v.engine.as_str()).collect();
        if mounts.is_empty() {
            continue;
        }
        let container = c["Name"].as_str().unwrap_or_default().trim_start_matches('/').to_string();
        let label = |key: &str| c["Config"]["Labels"][key].as_str().unwrap_or_default();
        let known = (label("ducky.chat") == v.key.chat).then(|| {
            let project = label("com.docker.compose.project");
            if project.is_empty() {
                let name = Some(label("ducky.container")).filter(|n| !n.is_empty()).unwrap_or(&container).to_string();
                let ours = v.mounts.contains(&container) || label("ducky.project") == v.key.project || v.attached_to.contains_key(&format!("container:{name}"));
                return ours.then(|| (String::new(), name));
            }
            let service = label("com.docker.compose.service").to_string();
            let is = |stack: &str| super::vm::stacks::project_name(&v.key.chat, stack) == project;
            if is(&v.key.project) {
                return Some((v.key.project.clone(), service));
            }
            v.attached_to.keys().filter_map(|t| t.split_once('/')).find(|(stack, s)| *s == service && is(stack)).map(|(stack, _)| (stack.to_string(), service.clone()))
        });
        let Some((stack, service)) = known.flatten() else {
            return Err(format!("{container} uses {}/{} and is not in Ducky's record; remove that container first", v.key.project, v.key.name));
        };
        // A paused or restarting container still holds the volume.
        let running = c["State"]["Running"] == true || matches!(c["State"]["Status"].as_str(), Some("running" | "paused" | "restarting" | "stopping"));
        out.push(User { stack, service, container, writes: mounts.iter().any(|m| m["RW"] != false), running });
    }
    out.sort_by(|a, b| (!a.writes, &a.stack, &a.service, &a.container).cmp(&(!b.writes, &b.stack, &b.service, &b.container)));
    Ok(out)
}

/// Podman's answer in `machine`, only while its engine runs (nothing is woken).
pub(crate) fn podman_text(machine: &super::vm::Machine, args: &[&str], seconds: u64) -> Result<String, String> {
    use super::vm::engine::{self, Paths};
    let e = engine::started_of(machine).ok_or("the container engine is not running")?;
    let cmd = engine::podman(e.os(), &Paths::of(machine), e.machine()).command(args);
    let ran = engine::run_limited(cmd, std::time::Duration::from_secs(seconds)).map_err(|error| error.to_string())?;
    if ran.ok { Ok(ran.stdout) } else { Err(format!("podman {} failed: {}", args.first().unwrap_or(&""), ran.stderr.trim())) }
}

/// The tab's calls; `name` is the panel method.
pub async fn tab(_api: Arc<Api>, name: &'static str, args: Map<String, Value>) -> Value {
    if name != "sandbox_volume_create" {
        return unsupported(name);
    }
    tokio::task::spawn_blocking(move || {
        let store = match super::containers::live_volumes() {
            Ok(store) => store,
            Err(error) => return refusal("unknown", error, None),
        };
        if super::vm::engine::every_started().is_empty() {
            return refusal("disconnected", "The container engine is not running; nothing was made.".into(), Some("Start it in the Sandbox tab, then try again."));
        }
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
        // The new volume's name comes last, and says whose it is.
        create_answer(store, &args, &|podman| podman_text(&super::vm::machine_with(podman.last().unwrap_or(&"")), podman, 60).map(|_| ()), now)
    })
    .await
    .unwrap_or_else(|error| refusal("unknown", error.to_string(), None))
}

/// The most characters a hand-made volume's note keeps.
const NOTE_MAX: usize = 200;

/// `sandbox_volume_create(name, project, chat_id, note)`: an empty volume with the record a
/// stack's own volume gets. With no chat named, the one chat that has volumes in that project
/// owns it. Every other field (`driver`, …) is refused as in a stack file.
fn create_answer(store: &Volumes, args: &Map<String, Value>, podman: &dyn Fn(&[&str]) -> Result<(), String>, now: u64) -> Value {
    let text = |key: &str| args.get(key).and_then(Value::as_str).unwrap_or_default().trim().to_string();
    let (name, project, note) = (text("name"), text("project"), text("note"));
    let mut chat = text("chat_id");
    if chat.is_empty() {
        let mut owners: Vec<String> = store.chats().into_iter().filter(|c| store.list(c).iter().any(|v| v.key.project == project)).collect();
        if owners.len() != 1 {
            return refusal("invalid", "A volume belongs to a chat; nothing was made.".into(), Some("Open the Sandbox tab from the chat that will use it."));
        }
        chat = owners.remove(0);
    }
    if note.chars().count() > NOTE_MAX || note.chars().any(char::is_control) {
        return refusal("invalid", format!("A note is one line of at most {NOTE_MAX} characters; nothing was made."), None);
    }
    let spec: Map<String, Value> = args.iter().filter(|(k, v)| !v.is_null() && !["name", "project", "note", "chat_id"].contains(&k.as_str())).map(|(k, v)| (k.clone(), v.clone())).collect();
    let v = match store.create(&chat, &project, &name, spec, now) {
        Ok(v) => v,
        Err(error) => return refusal("invalid", error, None),
    };
    let labels = [format!("ducky.chat={chat}"), format!("ducky.stack={project}"), format!("ducky.note={note}")];
    let mut make = vec!["volume", "create"];
    for label in labels.iter().take(if note.is_empty() { 2 } else { 3 }) {
        make.extend(["--label", label.as_str()]);
    }
    // No `--ignore`: an engine volume of that name with no record holds data, so it is no empty one.
    make.push(&v.engine);
    if let Err(error) = podman(&make) {
        let _ = store.forget(std::slice::from_ref(&v.engine));
        return refusal("conflict", format!("{project}/{name} was not made: {error}"), None);
    }
    json!({"ok": true, "volume": format!("{project}/{name}"), "id": v.engine})
}

/// The owner of an engine volume with no record: its `ducky.chat` label when the label names
/// it, else the chat part of its name. None for a name Ducky never makes ([`engine_name`]).
fn found_key(v: &EngineVolume) -> Option<VolumeKey> {
    let mut parts = v.name.strip_prefix("ducky-vol-")?.split('.');
    let (chat, project, name) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some() || chat.is_empty() || !PART.is_match(project) || !PART.is_match(name) {
        return None;
    }
    let key = |chat: &str| VolumeKey { chat: chat.into(), project: project.into(), name: name.into() };
    v.chat.as_deref().map(key).filter(|k| engine_name(k) == v.name).or_else(|| Some(key(chat)))
}

fn owner_ok(chat: &str, project: &str) -> Result<(), String> {
    if chat.trim().is_empty() {
        return Err("volume owner is unclear (no chat); access is blocked".into());
    }
    if !PART.is_match(project) {
        return Err(format!("project name {project:?} must be lowercase letters, digits, - or _"));
    }
    Ok(())
}

fn token(now: u64, salt: usize) -> String {
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u64(now);
    h.write_usize(salt);
    format!("{:016x}", h.finish())
}

fn scope(v: &Volume) -> Value {
    json!({"engine": v.engine, "chat": v.key.chat, "project": v.key.project, "name": v.key.name,
           "kind": v.kind, "state": v.state, "mounts": v.mounts, "dependents": v.dependents,
           "size": v.size, "last_used": v.last_used, "generation": v.generation, "revision": v.revision})
}

impl Volumes {
    pub fn in_memory() -> Self {
        Self { path: None, index: Mutex::new(Index::default()), seen: Mutex::new((None, None)) }
    }

    /// The index at `path` (its own file, outside any chat's sandbox). An unreadable index is
    /// an error, never an empty start: starting empty would forget retained data.
    pub fn open(path: impl Into<PathBuf>) -> Result<Self, String> {
        let path = path.into();
        let index = match std::fs::read_to_string(&path) {
            Ok(text) => serde_json::from_str(&text).map_err(|e| format!("volume index {} is unreadable ({e}); nothing was changed", path.display()))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Index::default(),
            Err(e) => return Err(format!("volume index {}: {e}", path.display())),
        };
        let seen = Mutex::new((modified(&path), std::fs::metadata(&path).map(|m| m.len()).ok()));
        Ok(Self { path: Some(path), index: Mutex::new(index), seen })
    }

    /// The index, held across processes until the guard drops, and read again first when
    /// the file isn't the one this instance last read or wrote. Several Ducky processes can
    /// share one index (one data root): without the lock each wrote back its own older copy
    /// over the others' changes, so a cleared stack's mounts came back and a remove was
    /// refused as in use. An unreadable file keeps what is in memory: a bad read never
    /// forgets retained data.
    fn lock(&self) -> Held<'_> {
        let mut ix = self.index.lock().unwrap_or_else(|e| e.into_inner());
        let Some(path) = &self.path else { return Held { ix, _file: None } };
        let file = hold_index_lock(path);
        let now = modified(path);
        let mut seen = self.seen.lock().unwrap_or_else(|e| e.into_inner());
        // Under the lock no write is in flight, so the same time twice is the same file only
        // when this instance wrote or read it; another process's write in the same tick is
        // caught by the length.
        let len = std::fs::metadata(path).map(|m| m.len()).ok();
        if now.is_some() && (now != seen.0 || len != seen.1) {
            if let Some(fresh) = std::fs::read_to_string(path).ok().and_then(|text| serde_json::from_str::<Index>(&text).ok()) {
                let pending = std::mem::take(&mut ix.pending);
                *ix = fresh;
                ix.pending = pending;
            }
            *seen = (now, len);
        }
        Held { ix, _file: file }
    }

    fn save(&self, ix: &Index) -> Result<(), String> {
        let Some(path) = &self.path else { return Ok(()) };
        let text = serde_json::to_string_pretty(ix).map_err(|e| e.to_string())?;
        let tmp = path.with_extension("tmp");
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
        std::fs::write(&tmp, text).and_then(|_| std::fs::rename(&tmp, path)).map_err(|e| format!("volume index {}: {e}", path.display()))?;
        *self.seen.lock().unwrap_or_else(|e| e.into_inner()) = (modified(path), std::fs::metadata(path).map(|m| m.len()).ok());
        Ok(())
    }

    /// Forget the records of `engines`: volumes that lived in a machine the VM removal really
    /// removed (`cli::forget_removed_volumes`). Their links and cutover entries go with them;
    /// every other record stays. Answers the engine names forgotten.
    pub fn forget(&self, engines: &[String]) -> Result<Vec<String>, String> {
        let mut ix = self.lock();
        let gone: Vec<String> = ix.volumes.iter().filter(|(_, v)| engines.contains(&v.engine)).map(|(k, _)| k.clone()).collect();
        let mut forgotten = Vec::new();
        for key in &gone {
            if let Some(v) = ix.volumes.remove(key) {
                forgotten.push(v.engine);
            }
        }
        let links = ix.links.len();
        ix.links.retain(|engine, _| !engines.contains(engine));
        let resolved = ix.resolved.len();
        ix.resolved.retain(|from, to| !engines.contains(from) && !engines.contains(to));
        if !forgotten.is_empty() || ix.links.len() != links || ix.resolved.len() != resolved {
            self.save(&ix)?;
        }
        Ok(forgotten)
    }

    /// Records the engine volumes ([`engine_volumes`]) this index has no entry for as retained
    /// data `found` in the engine, so the Volumes page lists every volume the VM removal counts
    /// and a person exports or deletes it through the same confirmation. Answers the names added.
    // ponytail: a name Ducky never makes (not `ducky-vol-<chat>.<project>.<name>`) is skipped; give it its own row if one turns up.
    pub fn adopt(&self, found: &[EngineVolume], now: u64) -> Result<Vec<String>, String> {
        self.adopt_listed(|| Ok(found.to_vec()), now)
    }

    /// [`Self::adopt`] with the engine read (`listing`) under the index lock. A delete holds
    /// that lock through its engine call, so a listing read here never predates one: read
    /// before the lock, another Ducky process's listing still named a volume a delete had
    /// just removed, and its row came back for a volume the engine no longer had (the next
    /// delete then failed "no such volume").
    pub fn adopt_listed(&self, listing: impl FnOnce() -> Result<Vec<EngineVolume>, String>, now: u64) -> Result<Vec<String>, String> {
        let mut ix = self.lock();
        let found = listing()?;
        let mut added = Vec::new();
        for v in &found {
            let known = ix.volumes.contains_key(&v.name) || ix.links.contains_key(&v.name) || ix.resolved.values().any(|e| *e == v.name);
            // Its key must name it: a cutover may resolve that key to another engine volume.
            let Some(key) = found_key(v).filter(|key| !known && Self::current(&ix, key) == v.name) else { continue };
            ix.volumes.insert(v.name.clone(), Volume {
                key, kind: Kind::Volume, engine: v.name.clone(), generation: 1, revision: 1,
                mounts: BTreeSet::new(), dependents: BTreeSet::new(), last_used: now, size: None, state: State::Retained,
                attached_to: BTreeMap::new(), found: true,
            });
            added.push(v.name.clone());
        }
        if !added.is_empty() {
            self.save(&ix)?;
        }
        Ok(added)
    }

    /// Declare a stack's top-level `volumes:` map (or a set of claims). Each value may be empty
    /// or carry `labels` only: `external`, `name`, `driver`, `driver_opts` and anything else are
    /// refused, Ducky names and places project volumes itself. All or none. Returns
    /// declared name -> engine name: the checked native mapping the stack runs with.
    pub fn declare(&self, chat: &str, project: &str, kind: Kind, decls: &Value, now: u64) -> Result<BTreeMap<String, String>, String> {
        self.declare_as(chat, project, kind, decls, now, false)
    }

    /// One new volume made by hand, recorded as [`Self::declare`] records a stack's. A name
    /// that is taken, kept data included, is refused.
    pub fn create(&self, chat: &str, project: &str, name: &str, spec: Map<String, Value>, now: u64) -> Result<Volume, String> {
        let made = self.declare_as(chat, project, Kind::Volume, &json!({ name: spec }), now, true)?;
        made.get(name).and_then(|engine| self.by_engine(engine)).ok_or_else(|| format!("{project}/{name} was not recorded"))
    }

    /// The volume with this engine name.
    pub fn by_engine(&self, engine: &str) -> Option<Volume> {
        self.lock().volumes.get(engine).cloned()
    }

    /// The data of `engine` was replaced: a page or a delete confirmation from before is stale.
    pub fn data_replaced(&self, engine: &str, now: u64) -> Result<(), String> {
        let mut ix = self.lock();
        let Some(v) = ix.volumes.get_mut(engine) else { return Ok(()) };
        v.revision += 1;
        v.last_used = now;
        self.save(&ix)
    }

    /// [`Self::declare`]; with `new_only` a name that has a volume is refused.
    fn declare_as(&self, chat: &str, project: &str, kind: Kind, decls: &Value, now: u64, new_only: bool) -> Result<BTreeMap<String, String>, String> {
        owner_ok(chat, project)?;
        let empty = serde_json::Map::new();
        let map = match decls {
            Value::Null => &empty,
            Value::Object(map) => map,
            _ => return Err("`volumes` must be a map of names".into()),
        };
        let mut keys = Vec::new();
        for (name, spec) in map {
            if !PART.is_match(name) {
                return Err(format!("volume name {name:?} must be lowercase letters, digits, - or _ (no paths or other projects)"));
            }
            match spec {
                Value::Null => {}
                Value::Object(fields) => {
                    if let Some(field) = fields.keys().find(|f| f.as_str() != "labels") {
                        return Err(format!("volume {name}: `{field}` is not allowed; Ducky names and places project volumes itself"));
                    }
                }
                _ => return Err(format!("volume {name}: expected a map or nothing")),
            }
            keys.push(VolumeKey { chat: chat.into(), project: project.into(), name: name.clone() });
        }
        let mut ix = self.lock();
        for key in &keys {
            if let Some(v) = ix.volumes.get(&Self::current(&ix, key)) {
                if new_only {
                    return Err(format!("{}/{} is taken; pick another name", key.project, key.name));
                }
                if v.key != *key || v.kind != kind {
                    if ix.links.contains_key(&v.engine) && v.key.chat == key.chat && v.key.project == key.project {
                        return Err(format!("volume {}: {} holds kept data under that name; switch to it or delete it first", key.name, v.engine));
                    }
                    return Err(format!("volume {} collides with another owner's volume; rename it", key.name));
                }
            }
        }
        let mut out = BTreeMap::new();
        for key in keys {
            let engine = Self::current(&ix, &key);
            let v = ix.volumes.entry(engine.clone()).or_insert_with(|| Volume {
                key: key.clone(), kind, engine: engine.clone(), generation: 1, revision: 1,
                mounts: BTreeSet::new(), dependents: BTreeSet::new(), last_used: now, size: None, state: State::Attached,
                attached_to: BTreeMap::new(), found: false,
            });
            if v.state == State::Retained {
                v.state = State::Attached;
                v.generation += 1;
                v.revision += 1;
            }
            v.last_used = now;
            out.insert(key.name, engine);
        }
        self.save(&ix)?;
        Ok(out)
    }

    /// The caller's own volume. Another owner's, or one whose owner is unclear, is refused.
    pub fn access(&self, chat: &str, project: &str, name: &str) -> Result<Volume, String> {
        Self::find(&self.lock(), chat, project, name).cloned()
    }

    fn find<'a>(ix: &'a Index, chat: &str, project: &str, name: &str) -> Result<&'a Volume, String> {
        owner_ok(chat, project)?;
        let key = VolumeKey { chat: chat.into(), project: project.into(), name: name.into() };
        match ix.volumes.get(&Self::current(ix, &key)) {
            None => Err(format!("{project}/{name} is not a declared volume of this chat")),
            Some(v) if v.key != key => Err(format!("{project}/{name}: ownership is unclear; access is blocked")),
            Some(v) => Ok(v),
        }
    }

    /// The engine volume a declared key uses now: its canonical name, or a cutover's copy.
    fn current(ix: &Index, key: &VolumeKey) -> String {
        let canonical = engine_name(key);
        ix.resolved.get(&canonical).cloned().unwrap_or(canonical)
    }

    /// [`Self::find`], or the owner's restored copy / rollback volume named by its engine name.
    fn find_any<'a>(ix: &'a Index, chat: &str, project: &str, name: &str) -> Result<&'a Volume, String> {
        match ix.volumes.get(name).filter(|_| ix.links.contains_key(name)) {
            None => Self::find(ix, chat, project, name),
            Some(v) => {
                owner_ok(chat, project)?;
                if v.key.chat == chat && v.key.project == project {
                    Ok(v)
                } else {
                    Err(format!("{project}/{name}: ownership is unclear; access is blocked"))
                }
            }
        }
    }

    /// The asking chat's own volume by its id (engine name) or `<project>/<name>`. Another
    /// chat's volume, a restored copy or a rollback volume answers exactly as an unknown one:
    /// the answer never says whose it is.
    fn resolve<'a>(ix: &'a Index, chat: &str, volume: &str) -> Result<&'a Volume, String> {
        let volume = volume.trim();
        // An id is echoed never: an engine name carries its owner's chat.
        let unknown = || if volume.contains('/') { format!("No volume '{volume}' in this chat.") } else { "No volume with that id in this chat.".to_string() };
        if chat.trim().is_empty() {
            return Err("volume owner is unclear (no chat); access is blocked".into());
        }
        let by_id = ix.volumes.get(volume).filter(|v| v.key.chat == chat && !ix.links.contains_key(volume));
        if let Some(v) = by_id {
            return Ok(v);
        }
        let (project, name) = volume.split_once('/').ok_or_else(unknown)?;
        if !PART.is_match(project) || !PART.is_match(name) {
            return Err(unknown());
        }
        Self::find(ix, chat, project, name).map_err(|_| unknown())
    }

    /// The asking chat's own volume (see [`Self::resolve`]).
    pub fn own(&self, chat: &str, volume: &str) -> Result<Volume, String> {
        Self::resolve(&self.lock(), chat, volume).cloned()
    }

    /// Record that `target` (a target id of the same chat) mounts the chat's `volume`.
    /// `writers` are the running containers that mount it now, readers and the target itself
    /// already left out by the caller ([`attach::attach`]). A read-write attach is refused
    /// while another target is attached read-write or anything else writes; a read-only one
    /// is always allowed. The same attach again changes nothing. Answers the volume as saved.
    pub fn attach(&self, chat: &str, volume: &str, target: &str, how: Attach, writers: &[String], now: u64) -> Result<Volume, String> {
        if target.trim().is_empty() {
            return Err("attach needs a target: <stack>/<service> or a container of this chat".into());
        }
        if !container_path_ok(&how.path) {
            return Err(format!("path must be an absolute path in the container (not /, no .. or :): {}", how.path));
        }
        let mut ix = self.lock();
        let v = Self::resolve(&ix, chat, volume)?;
        if v.attached_to.get(target) == Some(&how) {
            return Ok(v.clone());
        }
        if how.mode == Mode::Rw {
            let mut others: Vec<String> = v.attached_to.iter().filter(|(t, a)| t.as_str() != target && a.mode == Mode::Rw).map(|(t, _)| t.clone()).collect();
            others.extend(writers.iter().cloned());
            if !others.is_empty() {
                return Err(format!(
                    "{}/{} already has a writer ({}); stop the writers first, or attach it read-only (mode='ro')",
                    v.key.project, v.key.name, others.join(", ")
                ));
            }
        }
        let engine = v.engine.clone();
        let v = ix.volumes.get_mut(&engine).expect("resolved");
        v.attached_to.insert(target.to_string(), how);
        v.revision += 1;
        v.last_used = now;
        let out = v.clone();
        self.save(&ix)?;
        Ok(out)
    }

    /// `target` no longer mounts the chat's `volume`: only the record goes, never data.
    /// Answers the volume and the attach it had (`None`: it was not attached there).
    pub fn detach(&self, chat: &str, volume: &str, target: &str, now: u64) -> Result<(Volume, Option<Attach>), String> {
        let mut ix = self.lock();
        let engine = Self::resolve(&ix, chat, volume)?.engine.clone();
        let v = ix.volumes.get_mut(&engine).expect("resolved");
        let had = v.attached_to.remove(target.trim());
        if had.is_none() {
            return Ok((v.clone(), None));
        }
        v.revision += 1;
        v.last_used = now;
        let out = v.clone();
        self.save(&ix)?;
        Ok((out, had))
    }

    /// Put an attach record back exactly (`None` removes it), with no checks: undoes an
    /// [`Self::attach`] or [`Self::detach`] whose engine step failed.
    pub fn restore_attach(&self, engine: &str, target: &str, how: Option<Attach>) -> Result<(), String> {
        let mut ix = self.lock();
        let Some(v) = ix.volumes.get_mut(engine) else { return Ok(()) };
        match how {
            Some(how) => v.attached_to.insert(target.to_string(), how),
            None => v.attached_to.remove(target),
        };
        v.revision += 1;
        self.save(&ix)
    }

    /// Every attach of `chat`'s volumes: (target id, engine volume, attach).
    pub fn attachments(&self, chat: &str) -> Vec<(String, String, Attach)> {
        let ix = self.lock();
        let mut out = Vec::new();
        for v in ix.volumes.values().filter(|v| v.key.chat == chat) {
            for (target, how) in &v.attached_to {
                out.push((target.clone(), v.engine.clone(), how.clone()));
            }
        }
        out
    }

    /// Why `engine` is kept, when it is a restored copy or a rollback volume.
    pub fn link(&self, engine: &str) -> Option<Link> {
        self.lock().links.get(engine).cloned()
    }

    /// Record a verified restored copy as retained data: `copy_engine` is the new engine
    /// volume, `from_engine` the indexed volume its backup came from, `chat`/`project` who it
    /// was restored for, `generation` the source volume's [`Volume::generation`] then.
    /// Registering the same copy again is a no-op; any other clash is refused.
    pub fn register_restored(&self, copy_engine: &str, from_engine: &str, chat: &str, project: &str, generation: u64, now: u64) -> Result<(), String> {
        owner_ok(chat, project)?;
        if copy_engine.trim().is_empty() {
            return Err("a restored copy needs its engine volume name".into());
        }
        let mut guard = self.lock();
        let ix = &mut *guard;
        let src = ix.volumes.get(from_engine).ok_or_else(|| format!("{from_engine} is not a volume in the index"))?;
        if src.key.chat != chat {
            return Err(format!("{from_engine} belongs to another owner; access is blocked"));
        }
        let of = ix.links.get(from_engine).map_or_else(|| src.key.name.clone(), |l| l.of.clone());
        let link = Link { role: Role::Restored, of, from: from_engine.into(), generation };
        let key = VolumeKey { chat: chat.into(), project: project.into(), name: copy_engine.into() };
        if let Some(have) = ix.volumes.get(copy_engine) {
            return if have.key == key && ix.links.get(copy_engine) == Some(&link) { Ok(()) } else { Err(format!("{copy_engine} is already a volume in the index")) };
        }
        let copy = Volume {
            key, kind: src.kind, engine: copy_engine.into(), generation: 1, revision: 1,
            mounts: BTreeSet::new(), dependents: BTreeSet::new(), last_used: now, size: None, state: State::Retained,
            attached_to: BTreeMap::new(), found: false,
        };
        ix.volumes.insert(copy_engine.into(), copy);
        ix.links.insert(copy_engine.into(), link);
        if let Err(e) = self.save(ix) {
            ix.volumes.remove(copy_engine);
            ix.links.remove(copy_engine);
            return Err(e);
        }
        Ok(())
    }

    /// Point a STOPPED declared volume at a restored copy. `volume_id` is the engine name the
    /// declared volume uses now (`Volume::engine`), `copy_id` a copy from
    /// [`Self::register_restored`] (or the rollback volume, to switch back), `generation` the
    /// declared volume's own [`Volume::generation`] as the caller last saw it. Afterwards the
    /// declared name mounts the copy's engine volume, and the old engine volume stays in the
    /// index as a retained [`Role::Rollback`] entry. No engine call, nothing deleted. Any
    /// refusal (unknown id, stale generation, live mount or dependent, a copy of another
    /// owner, project or volume) changes nothing.
    pub fn cut_over(&self, volume_id: &str, copy_id: &str, generation: u64) -> Result<(), String> {
        let mut guard = self.lock();
        let ix = &mut *guard;
        let view: &Index = ix;
        let cur = view.volumes.get(volume_id).filter(|v| !view.links.contains_key(volume_id) && Self::current(view, &v.key) == volume_id).ok_or_else(|| format!("{volume_id} is not a declared volume"))?;
        if cur.generation != generation {
            return Err(format!("{} changed since you looked; nothing was switched", cur.key.name));
        }
        if !cur.mounts.is_empty() || !cur.dependents.is_empty() {
            return Err(format!("{} is in use by {:?}; stop it first", cur.key.name, cur.mounts.union(&cur.dependents).collect::<Vec<_>>()));
        }
        if !cur.attached_to.is_empty() {
            return Err(format!("{} is attached to {}; detach it first", cur.key.name, cur.attached_to.keys().cloned().collect::<Vec<_>>().join(", ")));
        }
        let (Some(copy), Some(link)) = (view.volumes.get(copy_id), view.links.get(copy_id)) else {
            return Err(format!("{copy_id} is not a registered restored copy"));
        };
        if copy.key.chat != cur.key.chat || copy.key.project != cur.key.project || link.of != cur.key.name || copy.kind != cur.kind {
            return Err(format!("{copy_id} is not a restored copy of {}/{} for this owner", cur.key.project, cur.key.name));
        }
        if !copy.mounts.is_empty() || !copy.dependents.is_empty() {
            return Err(format!("{copy_id} is in use; stop it first"));
        }
        let key = cur.key.clone();
        let before = (ix.volumes.clone(), ix.links.clone(), ix.resolved.clone());
        let mut old = ix.volumes.remove(volume_id).expect("checked");
        let mut new = ix.volumes.remove(copy_id).expect("checked");
        ix.links.remove(copy_id);
        new.key = key.clone();
        new.generation = old.generation + 1;
        new.revision = old.revision + 1;
        new.state = old.state;
        new.last_used = old.last_used;
        ix.links.insert(volume_id.into(), Link { role: Role::Rollback, of: key.name.clone(), from: copy_id.into(), generation: old.generation });
        old.key.name = volume_id.into();
        old.state = State::Retained;
        old.revision += 1;
        ix.volumes.insert(volume_id.into(), old);
        ix.volumes.insert(copy_id.into(), new);
        let canonical = engine_name(&key);
        if canonical == copy_id {
            ix.resolved.remove(&canonical);
        } else {
            ix.resolved.insert(canonical, copy_id.into());
        }
        if let Err(e) = self.save(ix) {
            (ix.volumes, ix.links, ix.resolved) = before;
            return Err(e);
        }
        Ok(())
    }

    fn find_mut<'a>(ix: &'a mut Index, chat: &str, project: &str, name: &str) -> Result<&'a mut Volume, String> {
        let engine = Self::find(ix, chat, project, name)?.engine.clone();
        Ok(ix.volumes.get_mut(&engine).expect("found"))
    }

    /// A container of `stack` mounts the volume (re-attaching it if it was retained).
    pub fn mount(&self, chat: &str, project: &str, name: &str, container: &str, stack: &str, now: u64) -> Result<String, String> {
        let mut ix = self.lock();
        let v = Self::find_mut(&mut ix, chat, project, name)?;
        if v.state == State::Retained {
            v.state = State::Attached;
            v.generation += 1;
        }
        v.mounts.insert(container.into());
        v.dependents.insert(stack.into());
        v.revision += 1;
        v.last_used = now;
        let engine = v.engine.clone();
        self.save(&ix)?;
        Ok(engine)
    }

    /// A container stopped or was removed. The data stays. A lone container is its own
    /// dependent ([`Volumes::mount`]'s `stack`), so that goes with it; a stack's stays.
    pub fn unmount(&self, engine: &str, container: &str) -> Result<(), String> {
        let mut ix = self.lock();
        if let Some(v) = ix.volumes.get_mut(engine) {
            let (mounted, leaned) = (v.mounts.remove(container), v.dependents.remove(container));
            if mounted || leaned {
                v.revision += 1;
            }
        }
        self.save(&ix)
    }

    /// `chat`'s container was deleted: every volume it held is free to be removed.
    pub fn container_gone(&self, chat: &str, container: &str) -> Result<(), String> {
        for v in self.list(chat).iter().filter(|v| v.mounts.contains(container) || v.dependents.contains(container)) {
            self.unmount(&v.engine, container)?;
        }
        Ok(())
    }

    /// `down` / stop / before a rebuild: the project's containers and stacks are gone, the
    /// volumes and their data stay attached to the project.
    pub fn down(&self, chat: &str, project: &str, now: u64) -> Result<(), String> {
        let mut ix = self.lock();
        for v in ix.volumes.values_mut().filter(|v| v.key.chat == chat && v.key.project == project) {
            v.mounts.clear();
            v.dependents.clear();
            v.revision += 1;
            v.last_used = now;
        }
        self.save(&ix)
    }

    /// Sizes the engine measured, by engine volume name (`storage::volume_sizes`). A volume
    /// the measurement left out keeps its last size, or none: unknown is never 0, so a
    /// backup's space check can tell "empty" from "not measured". Answers how many changed.
    pub fn record_sizes(&self, measured: &BTreeMap<String, u64>) -> Result<usize, String> {
        let mut ix = self.lock();
        let mut changed = 0;
        for (engine, bytes) in measured {
            if let Some(v) = ix.volumes.get_mut(engine).filter(|v| v.size != Some(*bytes)) {
                v.size = Some(*bytes);
                changed += 1;
            }
        }
        if changed > 0 {
            self.save(&ix)?;
        }
        Ok(changed)
    }

    /// A bind mount from the sandbox folder: listed separately because clearing the folder
    /// deletes it.
    pub fn record_bind(&self, chat: &str, project: &str, path: &str) -> Result<(), String> {
        let mut ix = self.lock();
        ix.binds.insert(Bind { chat: chat.into(), project: project.into(), path: path.into() });
        self.save(&ix)
    }

    /// What an explicit clear of `chat`'s sandbox does: bind-mounted files that go, named
    /// volumes that are kept in the owner's retained list.
    pub fn clear_preview(&self, chat: &str) -> Value {
        let ix = self.lock();
        let binds: Vec<&Bind> = ix.binds.iter().filter(|b| b.chat == chat).collect();
        let kept: Vec<&str> = ix.volumes.values().filter(|v| v.key.chat == chat).map(|v| v.engine.as_str()).collect();
        json!({"deleted_bind_mounts": binds, "retained_volumes": kept})
    }

    /// Explicit sandbox clear, or the chat was deleted: detach every named volume into the
    /// owner's retained list (index kept), forget the bind mounts. Returns what it did.
    pub fn clear(&self, chat: &str, now: u64) -> Result<Value, String> {
        let done = self.clear_preview(chat);
        let mut ix = self.lock();
        ix.binds.retain(|b| b.chat != chat);
        for v in ix.volumes.values_mut().filter(|v| v.key.chat == chat) {
            v.mounts.clear();
            v.dependents.clear();
            // The chat's stacks and containers are gone: so are their attaches (the data stays).
            v.attached_to.clear();
            if v.state != State::Retained {
                v.state = State::Retained;
                v.revision += 1;
            }
            v.last_used = now;
        }
        self.save(&ix)?;
        Ok(done)
    }

    /// Every volume `chat` owns, attached or retained.
    pub fn list(&self, chat: &str) -> Vec<Volume> {
        self.lock().volumes.values().filter(|v| v.key.chat == chat).cloned().collect()
    }

    /// Every chat that owns a volume, attached or retained (a cleared chat's kept data too).
    pub fn chats(&self) -> Vec<String> {
        let mut chats: Vec<String> = self.lock().volumes.values().map(|v| v.key.chat.clone()).collect();
        chats.sort();
        chats.dedup();
        chats
    }

    /// Whether automatic pruning may touch `project`: never while it holds named data or a
    /// live mount. Pruning never deletes volumes either way.
    pub fn prunable(&self, chat: &str, project: &str) -> bool {
        !self.lock().volumes.values().any(|v| v.key.chat == chat && v.key.project == project)
    }

    /// Step one of a delete: the exact scope and a short-lived token for it.
    pub fn request_delete(&self, actor: Actor, chat: &str, project: &str, name: &str, now: u64) -> Result<Confirmation, String> {
        if actor != Actor::LocalPerson {
            return Err("only a person at this PC can delete a named volume".into());
        }
        let mut ix = self.lock();
        ix.pending.retain(|_, p| p.expires >= now);
        let v = Self::find_any(&ix, chat, project, name)?;
        if !v.mounts.is_empty() || !v.dependents.is_empty() {
            return Err(format!("{project}/{name} is in use by {:?}; stop it first", v.mounts.union(&v.dependents).collect::<Vec<_>>()));
        }
        if !v.attached_to.is_empty() {
            return Err(format!("{project}/{name} is attached to {}; detach it first", v.attached_to.keys().cloned().collect::<Vec<_>>().join(", ")));
        }
        let pending = Pending { chat: chat.into(), engine: v.engine.clone(), generation: v.generation, revision: v.revision, expires: now + CONFIRM_SECS };
        let confirmation = Confirmation { token: String::new(), engine: v.engine.clone(), scope: scope(v), expires: pending.expires };
        let mut tok = token(now, ix.pending.len());
        while ix.pending.contains_key(&tok) {
            tok = token(now, ix.pending.len() + tok.len());
        }
        ix.pending.insert(tok.clone(), pending);
        Ok(Confirmation { token: tok, ..confirmation })
    }

    /// Step two: delete if the token is unused, unexpired, the caller's, and the volume is
    /// still exactly what the person saw, unmounted, and the engine is there. The index lock
    /// is held through the engine call, so nothing can re-attach it mid-delete.
    pub fn confirm_delete(&self, actor: Actor, chat: &str, tok: &str, engine: &dyn VolumeEngine, now: u64) -> Result<(), String> {
        if actor != Actor::LocalPerson {
            return Err("only a person at this PC can delete a named volume".into());
        }
        // ponytail: one lock for the whole index, held over the engine call; per-volume locks if deletes ever queue up.
        let mut ix = self.lock();
        let p = ix.pending.remove(tok).ok_or("this confirmation is unknown or already used")?;
        if p.chat != chat {
            return Err("this confirmation belongs to another owner".into());
        }
        if now > p.expires {
            return Err("this confirmation expired; ask again".into());
        }
        let v = ix.volumes.get(&p.engine).ok_or("the volume is already gone")?;
        if v.key.chat != chat {
            return Err("volume ownership is unclear; access is blocked".into());
        }
        if v.generation != p.generation || v.revision != p.revision {
            return Err("the volume changed since you confirmed; ask again".into());
        }
        if !v.mounts.is_empty() || !v.dependents.is_empty() {
            return Err("the volume is in use; stop it first".into());
        }
        if !v.attached_to.is_empty() {
            return Err("the volume is attached elsewhere; detach it first".into());
        }
        if !engine.available() {
            return Err("the container engine is not running; nothing was deleted".into());
        }
        engine.remove(&p.engine)?;
        ix.volumes.remove(&p.engine);
        ix.links.remove(&p.engine);
        ix.resolved.retain(|_, engine| *engine != p.engine);
        self.save(&ix)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fake engine whose volumes hold a string of "rows".
    struct Fake {
        up: bool,
        data: Mutex<BTreeMap<String, String>>,
    }

    impl Fake {
        fn new() -> Self {
            Self { up: true, data: Mutex::new(BTreeMap::new()) }
        }
        fn put(&self, engine: &str, rows: &str) {
            self.data.lock().unwrap().insert(engine.into(), rows.into());
        }
        fn get(&self, engine: &str) -> Option<String> {
            self.data.lock().unwrap().get(engine).cloned()
        }
    }

    impl VolumeEngine for Fake {
        fn available(&self) -> bool {
            self.up
        }
        fn remove(&self, engine: &str) -> Result<(), String> {
            self.data.lock().unwrap().remove(engine);
            Ok(())
        }
    }

    const CHAT: &str = "Chat-1";

    fn db() -> Value {
        json!({"db": null})
    }

    fn shop(vols: &Volumes, fake: &Fake) -> String {
        let engine = vols.declare(CHAT, "shop", Kind::Volume, &db(), 1).unwrap()["db"].clone();
        fake.put(&engine, "orders:1,2,3");
        engine
    }

    /// One container of `podman container inspect`, mounting `engine`.
    fn seen(name: &str, engine: &str, rw: bool, status: &str, labels: Value) -> Value {
        json!({"Name": name, "State": {"Status": status, "Running": status == "running"}, "Config": {"Labels": labels},
               "Mounts": [{"Type": "volume", "Name": engine, "RW": rw}]})
    }

    fn of_stack(stack: &str, service: &str) -> Value {
        json!({"ducky.chat": CHAT, "com.docker.compose.project": crate::sandbox::vm::stacks::project_name(CHAT, stack), "com.docker.compose.service": service})
    }

    #[test]
    fn an_attached_reader_is_a_user() {
        let (vols, fake) = (Volumes::in_memory(), Fake::new());
        let engine = shop(&vols, &fake);
        vols.attach(CHAT, "shop/db", "blog/report", how(Mode::Ro), &[], 2).unwrap();
        vols.attach(CHAT, "shop/db", "container:tool", how(Mode::Ro), &[], 3).unwrap();
        let v = vols.by_engine(&engine).unwrap();
        let list = json!([
            seen("blog-report-1", &engine, false, "exited", of_stack("blog", "report")),
            seen("ducky-chat-1-tool-1", &engine, false, "paused", json!({"ducky.chat": CHAT, "ducky.container": "tool"})),
            seen("shop-db-1", &engine, true, "running", of_stack("shop", "db")),
            // The engine's filter may answer more than was asked: another volume's container is no user.
            seen("other", "some-other-volume", true, "running", json!(null)),
        ]);
        let got = users_of(&v, &list.to_string()).unwrap();
        let short: Vec<(&str, &str, bool, bool)> = got.iter().map(|u| (u.stack.as_str(), u.service.as_str(), u.writes, u.running)).collect();
        assert_eq!(short, [("shop", "db", true, true), ("", "tool", false, true), ("blog", "report", false, false)], "writers first");
        assert_eq!(got[0].container, "shop-db-1");
    }

    #[test]
    fn a_stranger_refuses() {
        let (vols, fake) = (Volumes::in_memory(), Fake::new());
        let engine = shop(&vols, &fake);
        let v = vols.by_engine(&engine).unwrap();
        let mut other_chat = of_stack("shop", "db");
        other_chat["ducky.chat"] = json!("chat-2");
        for labels in [json!(null), other_chat, of_stack("blog", "report"), json!({"ducky.chat": CHAT, "ducky.container": "tool"})] {
            let list = json!([seen("shop-db-1", &engine, true, "running", of_stack("shop", "db")), seen("stray", &engine, false, "exited", labels.clone())]);
            let error = users_of(&v, &list.to_string()).unwrap_err();
            assert!(error.contains("stray") && error.contains("shop/db"), "{labels}: {error}");
        }
        assert!(users_of(&v, "not json").is_err());
    }

    fn by_hand(vols: &Volumes, args: Value, ran: &Mutex<Vec<String>>, answer: Result<(), String>) -> Value {
        create_answer(vols, args.as_object().unwrap(), &|a| { ran.lock().unwrap().push(a.join(" ")); answer.clone() }, 5)
    }

    #[test]
    fn a_hand_made_volume_has_an_owner() {
        let (vols, ran) = (Volumes::in_memory(), Mutex::new(Vec::new()));
        let out = by_hand(&vols, json!({"name": "uploads", "project": "shop", "chat_id": CHAT, "note": "product photos"}), &ran, Ok(()));
        assert_eq!((out["ok"].as_bool(), out["id"].as_str()), (Some(true), Some("ducky-vol-chat-1.shop.uploads")), "{out}");
        let v = vols.own(CHAT, "shop/uploads").unwrap();
        assert_eq!((v.state, v.generation, v.found), (State::Attached, 1, false));
        let said = ran.lock().unwrap()[0].clone();
        assert_eq!(said, format!("volume create --label ducky.chat={CHAT} --label ducky.stack=shop --label ducky.note=product photos {}", v.engine));
        // A stack that declares it gets this very volume.
        assert_eq!(vols.declare(CHAT, "shop", Kind::Volume, &json!({"uploads": null}), 6).unwrap()["uploads"], v.engine);
        // No chat named: the project's one owner; with none, nothing is made.
        assert_eq!(by_hand(&vols, json!({"name": "cache", "project": "shop"}), &ran, Ok(()))["ok"], true);
        assert_eq!(vols.list(CHAT).len(), 2);
        assert_eq!(by_hand(&vols, json!({"name": "cache", "project": "nobodys"}), &ran, Ok(()))["code"], "invalid");
        // The engine refused: no record stays.
        let failed = by_hand(&vols, json!({"name": "logs", "project": "shop", "chat_id": CHAT}), &ran, Err("volume already exists".into()));
        assert!(failed["error"].as_str().unwrap().contains("already exists"), "{failed}");
        assert!(vols.own(CHAT, "shop/logs").is_err());
    }

    #[test]
    fn a_taken_name_is_refused() {
        let (vols, fake, ran) = (Volumes::in_memory(), Fake::new(), Mutex::new(Vec::new()));
        shop(&vols, &fake);
        let ask = json!({"name": "db", "project": "shop", "chat_id": CHAT});
        assert!(by_hand(&vols, ask.clone(), &ran, Ok(()))["error"].as_str().unwrap().contains("taken"));
        vols.clear(CHAT, 3).unwrap(); // kept data still has its name
        assert!(by_hand(&vols, ask, &ran, Ok(()))["error"].as_str().unwrap().contains("taken"));
        assert!(ran.lock().unwrap().is_empty(), "the engine was never asked");
        assert_eq!(vols.list(CHAT)[0].state, State::Retained, "a refusal changes nothing");
    }

    #[test]
    fn a_driver_is_refused() {
        let (vols, ran) = (Volumes::in_memory(), Mutex::new(Vec::new()));
        for (field, value) in [("driver", json!("local")), ("driver_opts", json!({"type": "nfs"})), ("external", json!(true))] {
            let mut ask = json!({"name": "share", "project": "shop", "chat_id": CHAT});
            ask[field] = value;
            let out = by_hand(&vols, ask, &ran, Ok(()));
            assert!(out["error"].as_str().unwrap().contains(field), "{out}");
        }
        for name in ["", "../db", "Shop DB"] {
            assert_eq!(by_hand(&vols, json!({"name": name, "project": "shop", "chat_id": CHAT}), &ran, Ok(()))["ok"], false, "{name}");
        }
        assert!(vols.list(CHAT).is_empty() && ran.lock().unwrap().is_empty());
    }

    #[test]
    fn replaced_data_makes_an_older_confirmation_stale() {
        let (vols, fake) = (Volumes::in_memory(), Fake::new());
        let engine = shop(&vols, &fake);
        let c = vols.request_delete(Actor::LocalPerson, CHAT, "shop", "db", 10).unwrap();
        vols.data_replaced(&engine, 11).unwrap();
        assert!(vols.confirm_delete(Actor::LocalPerson, CHAT, &c.token, &fake, 12).unwrap_err().contains("changed"));
    }

    #[test]
    fn stop_start_and_down_up_keep_name_and_data() {
        let (vols, fake) = (Volumes::in_memory(), Fake::new());
        let engine = shop(&vols, &fake);
        assert_eq!(engine, "ducky-vol-chat-1.shop.db");
        vols.mount(CHAT, "shop", "db", "c1", "shop", 2).unwrap();
        vols.unmount(&engine, "c1").unwrap(); // stop
        vols.mount(CHAT, "shop", "db", "c2", "shop", 3).unwrap(); // start
        vols.down(CHAT, "shop", 4).unwrap(); // down / rebuild
        let again = vols.declare(CHAT, "shop", Kind::Volume, &db(), 5).unwrap();
        assert_eq!(again["db"], engine);
        let v = vols.access(CHAT, "shop", "db").unwrap();
        assert_eq!((v.generation, v.state), (1, State::Attached));
        assert!(v.mounts.is_empty() && v.dependents.is_empty());
        assert_eq!(fake.get(&engine).as_deref(), Some("orders:1,2,3"));
    }

    /// A deleted container's volume said "in use by [that container]" until the whole
    /// sandbox was cleared: nothing took the container out of the index.
    #[test]
    fn a_deleted_containers_volume_can_be_removed_and_another_users_can_not() {
        let (vols, fake) = (Volumes::in_memory(), Fake::new());
        let engine = shop(&vols, &fake);
        for c in ["lone-1", "lone-2"] {
            vols.mount(CHAT, "shop", "db", c, c, 2).unwrap();
        }
        let ask = || vols.request_delete(Actor::LocalPerson, CHAT, "shop", "db", 3);
        vols.container_gone(CHAT, "lone-1").unwrap();
        let held = ask().unwrap_err();
        assert!(held.contains("lone-2") && !held.contains("lone-1"), "{held}");
        vols.container_gone("another-chat", "lone-2").unwrap();
        assert!(ask().is_err(), "another chat's delete frees nothing here");
        vols.container_gone(CHAT, "lone-2").unwrap();
        vols.confirm_delete(Actor::LocalPerson, CHAT, &ask().unwrap().token, &fake, 3).unwrap();
        assert_eq!(fake.get(&engine), None);
    }

    #[test]
    fn clear_retains_volume_and_names_bind_mounts() {
        let (vols, fake) = (Volumes::in_memory(), Fake::new());
        let engine = shop(&vols, &fake);
        vols.record_bind(CHAT, "shop", "work/shop/static").unwrap();
        vols.mount(CHAT, "shop", "db", "c1", "shop", 2).unwrap();
        let preview = vols.clear_preview(CHAT);
        assert_eq!(preview["deleted_bind_mounts"][0]["path"], "work/shop/static");
        assert_eq!(preview["retained_volumes"][0], engine.as_str());
        assert_eq!(vols.clear(CHAT, 3).unwrap(), preview);
        assert_eq!(vols.clear_preview(CHAT)["deleted_bind_mounts"], json!([]));
        assert_eq!(vols.list(CHAT)[0].state, State::Retained);
        let again = vols.declare(CHAT, "shop", Kind::Volume, &db(), 4).unwrap();
        assert_eq!(again["db"], engine);
        let v = vols.access(CHAT, "shop", "db").unwrap();
        assert_eq!((v.generation, v.state), (2, State::Attached));
        assert_eq!(fake.get(&engine).as_deref(), Some("orders:1,2,3"));
    }

    #[test]
    fn a_measured_size_is_kept_and_an_unmeasured_volume_stays_unknown() {
        let (vols, fake) = (Volumes::in_memory(), Fake::new());
        let engine = shop(&vols, &fake);
        vols.declare(CHAT, "blog", Kind::Volume, &db(), 1).unwrap();
        let measured = BTreeMap::from([(engine.clone(), 5_000_000), ("ducky-vol-elsewhere.x.y".to_string(), 7)]);
        assert_eq!(vols.record_sizes(&measured), Ok(1), "only indexed volumes take a size");
        assert_eq!(vols.access(CHAT, "shop", "db").unwrap().size, Some(5_000_000));
        assert_eq!(vols.access(CHAT, "blog", "db").unwrap().size, None, "not measured: no size, never 0");
        assert_eq!(vols.record_sizes(&measured), Ok(0), "the same size again writes nothing");
        assert_eq!(vols.record_sizes(&BTreeMap::new()), Ok(0));
        assert_eq!(vols.access(CHAT, "shop", "db").unwrap().size, Some(5_000_000), "a measurement that left it out keeps the last size");
    }

    #[test]
    fn prune_skips_projects_with_saved_data() {
        let (vols, fake) = (Volumes::in_memory(), Fake::new());
        shop(&vols, &fake);
        vols.clear(CHAT, 2).unwrap(); // stale: no containers, nothing mounted
        assert!(!vols.prunable(CHAT, "shop"));
        assert!(vols.prunable(CHAT, "blog"));
        for actor in [Actor::Prune, Actor::Agent, Actor::Uninstall, Actor::Bulk] {
            assert!(vols.request_delete(actor, CHAT, "shop", "db", 3).is_err());
        }
        assert_eq!(vols.list(CHAT).len(), 1);
    }

    #[test]
    fn deleted_chat_keeps_index_on_disk() {
        let path = std::env::temp_dir().join(format!("ducky-volumes-test-{}.json", std::process::id()));
        let _ = std::fs::remove_file(&path);
        {
            let vols = Volumes::open(&path).unwrap();
            vols.declare(CHAT, "shop", Kind::Volume, &db(), 1).unwrap();
            vols.clear(CHAT, 2).unwrap(); // chat deleted
        }
        let vols = Volumes::open(&path).unwrap();
        let kept = vols.list(CHAT);
        assert_eq!((kept.len(), kept[0].state), (1, State::Retained));
        // The Volumes page finds a cleared chat (no rows left) through its kept data.
        vols.declare("chat-2", "blog", Kind::Volume, &db(), 3).unwrap();
        vols.declare("chat-2", "shop", Kind::Volume, &db(), 3).unwrap();
        assert_eq!(vols.chats(), vec![CHAT.to_string(), "chat-2".to_string()]);
        std::fs::write(&path, "not json").unwrap();
        assert!(Volumes::open(&path).is_err(), "a broken index never starts empty");
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn two_processes_on_one_index_never_write_over_each_other() {
        let path = std::env::temp_dir().join(format!("ducky-volumes-two-{}.json", std::process::id()));
        let _ = std::fs::remove_file(&path);
        // Two backends over one data root: two stores on one file.
        let (a, b) = (Volumes::open(&path).unwrap(), Volumes::open(&path).unwrap());
        let mut held = a.lock();
        let (tx, rx) = std::sync::mpsc::channel();
        let other = std::thread::spawn(move || {
            b.declare(CHAT, "shop", Kind::Volume, &db(), 1).unwrap();
            tx.send(()).unwrap();
        });
        assert!(rx.recv_timeout(std::time::Duration::from_millis(400)).is_err(), "b changed the index while a was changing it");
        held.resolved.insert("a-was-here".into(), "a".into());
        a.save(&held).unwrap();
        drop(held);
        other.join().unwrap();
        // Both changes are in the file: b read a's write before it wrote its own.
        let fresh = Volumes::open(&path).unwrap();
        assert_eq!(fresh.list(CHAT).len(), 1, "b's volume is kept");
        assert!(fresh.lock().resolved.contains_key("a-was-here"), "a's change is kept");
        for f in [path.clone(), path.with_extension("lock")] {
            let _ = std::fs::remove_file(f);
        }
    }

    #[test]
    fn forgotten_volumes_leave_the_listing_and_a_running_store_reads_that_again() {
        let path = std::env::temp_dir().join(format!("ducky-volumes-forget-{}.json", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let running = Volumes::open(&path).unwrap();
        let a = running.declare(CHAT, "shop", Kind::Volume, &db(), 1).unwrap()["db"].clone();
        let b = running.declare("chat-2", "blog", Kind::Volume, &db(), 1).unwrap()["db"].clone();
        // Another process (the removal) forgets machine A's volume; B's stays.
        std::thread::sleep(std::time::Duration::from_millis(20));
        let removal = Volumes::open(&path).unwrap();
        assert_eq!(removal.forget(std::slice::from_ref(&a)).unwrap(), vec![a.clone()]);
        assert!(removal.list(CHAT).is_empty() && removal.list("chat-2").len() == 1);
        // The running backend no longer answers the forgotten record.
        assert!(running.list(CHAT).is_empty(), "a running store reads the changed file again");
        assert_eq!(running.list("chat-2")[0].engine, b);
        // Nothing listed: nothing forgotten, nothing written.
        assert!(running.forget(&["ducky-vol-nobody.x.y".to_string()]).unwrap().is_empty());
        // A broken file never empties what a running store holds.
        std::fs::write(&path, "not json").unwrap();
        assert_eq!(running.list("chat-2").len(), 1);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn engine_volumes_with_no_record_are_adopted_for_their_owner_and_delete_through_the_confirmation() {
        let (vols, fake) = (Volumes::in_memory(), Fake::new());
        let known = shop(&vols, &fake);
        let listing = json!([
            {"Name": known, "Labels": {"ducky.chat": CHAT}},
            // Labelled with its chat: the label's own spelling owns it.
            {"Name": "ducky-vol-chat-1.blog.data", "Labels": {"ducky.chat": CHAT}},
            // No label: the chat part of its name.
            {"Name": "ducky-vol-ducky-fx-9-0-ab.shop.data", "Labels": null},
            // A label that doesn't name it is not believed.
            {"Name": "ducky-vol-chat-3.shop.data", "Labels": {"ducky.chat": "chat-other"}},
            {"Name": "ducky-vol-not-ours"},
            {"Name": "theirs"},
        ])
        .to_string();
        let found = engine_volumes(&listing).unwrap();
        assert_eq!(found.len(), 5, "every ducky-vol-* volume, the removal's set: {found:?}");
        let added = vols.adopt(&found, 7).unwrap();
        assert_eq!(added, ["ducky-vol-chat-1.blog.data", "ducky-vol-ducky-fx-9-0-ab.shop.data", "ducky-vol-chat-3.shop.data"]);
        assert!(vols.adopt(&found, 8).unwrap().is_empty(), "adopted once");
        // The engine is read with the index held: a delete (which holds it through its engine
        // call) can't land between the listing and the rows it adds.
        let held = vols.adopt_listed(|| Ok(vec![if vols.index.try_lock().is_err() { found[0].clone() } else { EngineVolume { name: "ducky-vol-chat-9.unheld.data".into(), chat: None } }]), 8).unwrap();
        assert!(held.is_empty(), "the listing ran outside the index lock: {held:?}");
        assert!(vols.adopt_listed(|| Err("engine down".into()), 8).is_err(), "an unread engine adds nothing");
        let blog = vols.list(CHAT).into_iter().find(|v| v.key.project == "blog").unwrap();
        assert_eq!((blog.state, blog.found, blog.engine.as_str()), (State::Retained, true, "ducky-vol-chat-1.blog.data"));
        assert!(!vols.access(CHAT, "shop", "db").unwrap().found, "a declared volume stays as it was");
        assert_eq!(vols.list("ducky-fx-9-0-ab")[0].key.name, "data");
        assert_eq!(vols.list("chat-3").len(), 1);
        assert!(vols.list("chat-other").is_empty());
        // Only the person deletes it, through the same two steps; an agent is refused.
        assert!(vols.request_delete(Actor::Agent, "ducky-fx-9-0-ab", "shop", "data", 9).is_err());
        let ok = vols.request_delete(Actor::LocalPerson, "ducky-fx-9-0-ab", "shop", "data", 9).unwrap();
        fake.put("ducky-vol-ducky-fx-9-0-ab.shop.data", "rows");
        vols.confirm_delete(Actor::LocalPerson, "ducky-fx-9-0-ab", &ok.token, &fake, 10).unwrap();
        assert!(vols.list("ducky-fx-9-0-ab").is_empty() && fake.get("ducky-vol-ducky-fx-9-0-ab.shop.data").is_none());
        // A name a cutover resolves elsewhere is not adopted over the declared one.
        let cut = Volumes::in_memory();
        cut.declare(CHAT, "shop", Kind::Volume, &db(), 1).unwrap();
        cut.lock().resolved.insert(known.clone(), "ducky-vol-chat-1.shop.db-copy".into());
        let stray = EngineVolume { name: "ducky-vol-chat-1.shop.db-copy".into(), chat: None };
        assert!(cut.adopt(&[stray], 2).unwrap().is_empty(), "a cutover's copy is known");
    }

    #[test]
    fn same_name_collision_and_bad_declarations() {
        let vols = Volumes::in_memory();
        let a = vols.declare("chat-a", "shop", Kind::Volume, &db(), 1).unwrap();
        let b = vols.declare("chat-b", "shop", Kind::Volume, &db(), 1).unwrap();
        assert_ne!(a["db"], b["db"]);
        // "Chat_A" sanitizes onto "chat-a": refused, and blocked from reading it.
        assert!(vols.declare("Chat_A", "shop", Kind::Volume, &db(), 1).unwrap_err().contains("collides"));
        assert!(vols.access("Chat_A", "shop", "db").unwrap_err().contains("unclear"));
        assert!(vols.declare("chat-a", "shop", Kind::Claim, &db(), 1).is_err(), "kind must match");
        for bad in [json!({"db": {"external": true}}), json!({"db": {"driver": "local"}}), json!({"db": {"name": "other_db"}}),
                    json!({"../db": null}), json!({"blog/db": null}), json!(["db"])] {
            assert!(vols.declare("chat-a", "shop", Kind::Volume, &bad, 1).is_err(), "{bad}");
        }
        assert!(vols.declare("", "shop", Kind::Volume, &db(), 1).is_err());
        assert!(vols.declare("chat-a", "Shop/x", Kind::Volume, &db(), 1).is_err());
        assert!(vols.declare("chat-a", "shop", Kind::Volume, &json!({"cache": {"labels": {"a": "b"}}}), 1).is_ok());
        assert_eq!(vols.list("chat-a").len(), 2);
    }

    #[test]
    fn duplicate_confirmation_deletes_once() {
        let (vols, fake) = (Volumes::in_memory(), Fake::new());
        let engine = shop(&vols, &fake);
        let c = vols.request_delete(Actor::LocalPerson, CHAT, "shop", "db", 10).unwrap();
        assert_eq!(c.scope["engine"], engine.as_str());
        assert!(vols.confirm_delete(Actor::Agent, CHAT, &c.token, &fake, 11).is_err());
        vols.confirm_delete(Actor::LocalPerson, CHAT, &c.token, &fake, 11).unwrap();
        assert_eq!(fake.get(&engine), None);
        assert!(vols.confirm_delete(Actor::LocalPerson, CHAT, &c.token, &fake, 12).unwrap_err().contains("already used"));
        assert!(vols.list(CHAT).is_empty());
    }

    #[test]
    fn reattach_during_deletion_and_other_refusals_keep_data() {
        let (vols, fake) = (Volumes::in_memory(), Fake::new());
        let engine = shop(&vols, &fake);
        // Re-attached between asking and confirming: stale.
        let c = vols.request_delete(Actor::LocalPerson, CHAT, "shop", "db", 10).unwrap();
        vols.mount(CHAT, "shop", "db", "c1", "shop", 11).unwrap();
        assert!(vols.confirm_delete(Actor::LocalPerson, CHAT, &c.token, &fake, 12).unwrap_err().contains("changed"));
        // Live mount: refused up front, naming a container that also depends on it once.
        vols.lock().volumes.get_mut(&engine).unwrap().dependents.insert("c1".into());
        let refused = vols.request_delete(Actor::LocalPerson, CHAT, "shop", "db", 13).unwrap_err();
        assert!(refused.contains("in use") && refused.matches("c1").count() == 1, "{refused}");
        vols.down(CHAT, "shop", 14).unwrap();
        // Expired.
        let c = vols.request_delete(Actor::LocalPerson, CHAT, "shop", "db", 15).unwrap();
        assert!(vols.confirm_delete(Actor::LocalPerson, CHAT, &c.token, &fake, 15 + CONFIRM_SECS + 1).unwrap_err().contains("expired"));
        // Another owner's token.
        let c = vols.request_delete(Actor::LocalPerson, CHAT, "shop", "db", 20).unwrap();
        assert!(vols.confirm_delete(Actor::LocalPerson, "chat-2", &c.token, &fake, 21).unwrap_err().contains("another owner"));
        // Engine down.
        let c = vols.request_delete(Actor::LocalPerson, CHAT, "shop", "db", 22).unwrap();
        let down = Fake { up: false, data: Mutex::new(BTreeMap::new()) };
        assert!(vols.confirm_delete(Actor::LocalPerson, CHAT, &c.token, &down, 23).unwrap_err().contains("not running"));
        assert_eq!(fake.get(&engine).as_deref(), Some("orders:1,2,3"));
        assert_eq!(vols.list(CHAT).len(), 1);
    }

    /// `shop/db` with a registered restored copy `r-17` holding other rows.
    fn shop_with_copy(vols: &Volumes, fake: &Fake) -> String {
        let engine = shop(vols, fake);
        fake.put("r-17", "orders:1,2");
        vols.register_restored("r-17", &engine, CHAT, "shop", 1, 2).unwrap();
        engine
    }

    #[test]
    fn cut_over_mounts_the_copy_and_keeps_the_old_volume() {
        let (vols, fake) = (Volumes::in_memory(), Fake::new());
        let engine = shop_with_copy(&vols, &fake);
        assert_eq!(vols.link("r-17").unwrap().role, Role::Restored);
        vols.register_restored("r-17", &engine, CHAT, "shop", 1, 3).unwrap(); // same copy again: no-op
        assert_eq!(vols.list(CHAT).len(), 2);
        vols.cut_over(&engine, "r-17", 1).unwrap();
        // `up`: declare then mount resolve to the copy.
        assert_eq!(vols.declare(CHAT, "shop", Kind::Volume, &db(), 4).unwrap()["db"], "r-17");
        let mounted = vols.mount(CHAT, "shop", "db", "c1", "shop", 5).unwrap();
        assert_eq!(fake.get(&mounted).as_deref(), Some("orders:1,2"));
        let v = vols.access(CHAT, "shop", "db").unwrap();
        assert_eq!((v.engine.as_str(), v.generation, v.state), ("r-17", 2, State::Attached));
        assert_eq!(vols.link("r-17"), None);
        vols.unmount(&mounted, "c1").unwrap();
        // The old engine volume: still listed, retained, marked for rollback, data untouched.
        let old = vols.list(CHAT).into_iter().find(|v| v.engine == engine).expect("old volume listed");
        assert_eq!(old.state, State::Retained);
        let link = vols.link(&engine).unwrap();
        assert_eq!((link.role, link.of.as_str(), link.from.as_str()), (Role::Rollback, "db", "r-17"));
        assert_eq!(fake.get(&engine).as_deref(), Some("orders:1,2,3"));
        // Switch back (undo), with the service stopped.
        vols.down(CHAT, "shop", 6).unwrap();
        vols.cut_over("r-17", &engine, 2).unwrap();
        assert_eq!(vols.mount(CHAT, "shop", "db", "c2", "shop", 7).unwrap(), engine);
        assert_eq!(vols.link("r-17").unwrap().role, Role::Rollback);
    }

    #[test]
    fn cut_over_refusals_leave_the_index_byte_identical() {
        let path = std::env::temp_dir().join(format!("ducky-volumes-cutover-refuse-{}.json", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let (vols, fake) = (Volumes::open(&path).unwrap(), Fake::new());
        let engine = shop_with_copy(&vols, &fake);
        // Copies that must never fit shop/db: another volume's, another project's, another owner's.
        let cache = vols.declare(CHAT, "shop", Kind::Volume, &json!({"cache": null}), 3).unwrap()["cache"].clone();
        vols.register_restored("r-cache", &cache, CHAT, "shop", 1, 3).unwrap();
        vols.register_restored("r-blog", &engine, CHAT, "blog", 1, 3).unwrap();
        let other = vols.declare("chat-2", "shop", Kind::Volume, &db(), 3).unwrap()["db"].clone();
        vols.register_restored("r-other", &other, "chat-2", "shop", 1, 3).unwrap();
        assert!(vols.register_restored("r-steal", &engine, "chat-2", "shop", 1, 3).unwrap_err().contains("another owner"));
        assert!(vols.register_restored("r-none", "no-such-volume", CHAT, "shop", 1, 3).is_err());
        assert!(vols.register_restored(&cache, &engine, CHAT, "shop", 1, 3).unwrap_err().contains("already"));
        let disk = || std::fs::read(&path).unwrap();
        let before = disk();
        let refused = |volume: &str, copy: &str, generation: u64, word: &str| {
            let error = vols.cut_over(volume, copy, generation).unwrap_err();
            assert!(error.contains(word), "{volume} -> {copy}: {error}");
        };
        refused(&engine, "r-17", 7, "changed"); // stale generation
        refused("no-such-volume", "r-17", 1, "not a declared volume");
        refused("r-17", "r-17", 1, "not a declared volume"); // a copy is not a declared volume
        refused(&engine, "r-nope", 1, "not a registered restored copy");
        refused(&engine, &cache, 1, "not a registered restored copy"); // a declared volume is not a copy
        refused(&engine, "r-cache", 1, "not a restored copy of shop/db");
        refused(&engine, "r-blog", 1, "not a restored copy of shop/db");
        refused(&engine, "r-other", 1, "not a restored copy of shop/db");
        assert_eq!(disk(), before, "a refusal writes nothing");
        // A live mount or dependent: the service is not stopped.
        vols.mount(CHAT, "shop", "db", "c1", "shop", 4).unwrap();
        let running = disk();
        refused(&engine, "r-17", 1, "stop it first");
        assert_eq!(disk(), running);
        vols.unmount(&engine, "c1").unwrap(); // container gone, stack still a dependent
        let half = disk();
        refused(&engine, "r-17", 1, "stop it first");
        assert_eq!(disk(), half);
        assert_ne!(running, half);
        assert_eq!(vols.access(CHAT, "shop", "db").unwrap().engine, engine);
        assert_eq!(fake.get(&engine).as_deref(), Some("orders:1,2,3"));
        // A stack cannot declare or mount a copy, by its id or by a name that lands on it.
        assert!(vols.mount(CHAT, "shop", "r-17", "c9", "shop", 5).is_err());
        vols.register_restored("ducky-vol-chat-1.shop.db-copy-9", &engine, CHAT, "shop", 1, 5).unwrap();
        let listed = disk();
        assert!(vols.declare(CHAT, "shop", Kind::Volume, &json!({"db-copy-9": null}), 6).unwrap_err().contains("kept data"));
        assert!(vols.mount(CHAT, "shop", "db-copy-9", "c9", "shop", 6).is_err());
        assert_eq!(disk(), listed);
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn cut_over_holds_after_reopening_the_index() {
        let path = std::env::temp_dir().join(format!("ducky-volumes-cutover-reopen-{}.json", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let fake = Fake::new();
        let engine = {
            let vols = Volumes::open(&path).unwrap();
            let engine = shop_with_copy(&vols, &fake);
            vols.cut_over(&engine, "r-17", 1).unwrap();
            engine
        };
        let vols = Volumes::open(&path).unwrap();
        assert_eq!(vols.declare(CHAT, "shop", Kind::Volume, &db(), 9).unwrap()["db"], "r-17");
        assert_eq!(vols.mount(CHAT, "shop", "db", "c1", "shop", 10).unwrap(), "r-17");
        let old = vols.list(CHAT).into_iter().find(|v| v.engine == engine).expect("old volume listed");
        assert_eq!(old.state, State::Retained);
        assert_eq!(vols.link(&engine).unwrap().role, Role::Rollback);
        // The rollback volume is the person's to delete by its own name; the live data stays.
        let c = vols.request_delete(Actor::LocalPerson, CHAT, "shop", &engine, 11).unwrap();
        assert_eq!(c.engine, engine);
        vols.confirm_delete(Actor::LocalPerson, CHAT, &c.token, &fake, 12).unwrap();
        assert_eq!(fake.get("r-17").as_deref(), Some("orders:1,2"));
        assert_eq!(vols.access(CHAT, "shop", "db").unwrap().engine, "r-17");
        // An index written before cutovers existed still opens.
        std::fs::write(&path, r#"{"volumes": {}, "binds": []}"#).unwrap();
        assert!(Volumes::open(&path).unwrap().list(CHAT).is_empty());
        std::fs::remove_file(&path).unwrap();
    }

    fn how(mode: Mode) -> Attach {
        Attach { mode, path: "/mnt/shop/db".into() }
    }

    #[test]
    fn one_writer_and_any_readers_attach_and_detach_keeps_data() {
        let (vols, fake) = (Volumes::in_memory(), Fake::new());
        let engine = shop(&vols, &fake);
        // By id or by <project>/<name>.
        vols.attach(CHAT, &engine, "blog/api", how(Mode::Rw), &[], 2).unwrap();
        let again = vols.attach(CHAT, "shop/db", "blog/api", how(Mode::Rw), &[], 3).unwrap();
        assert_eq!(again.attached_to.len(), 1, "the same attach again changes nothing");
        let second = vols.attach(CHAT, "shop/db", "container:tool", how(Mode::Rw), &[], 4).unwrap_err();
        assert!(second.contains("stop the writers first") && second.contains("blog/api"), "{second}");
        vols.attach(CHAT, "shop/db", "container:tool", how(Mode::Ro), &[], 5).unwrap();
        // A running writer the caller saw (the owner's own stack) blocks a read-write attach too.
        let running = vols.attach(CHAT, "shop/db", "report/web", how(Mode::Rw), &["shop-db-1".into()], 6).unwrap_err();
        assert!(running.contains("shop-db-1"), "{running}");
        let (v, had) = vols.detach(CHAT, "shop/db", "blog/api", 7).unwrap();
        assert_eq!(had.map(|a| a.mode), Some(Mode::Rw));
        assert_eq!(v.attached_to.keys().collect::<Vec<_>>(), ["container:tool"]);
        assert_eq!(vols.detach(CHAT, "shop/db", "blog/api", 8).unwrap().1, None, "detaching twice is a no-op");
        vols.attach(CHAT, "shop/db", "report/web", how(Mode::Rw), &[], 9).unwrap();
        assert_eq!(fake.get(&engine).as_deref(), Some("orders:1,2,3"));
        let mut listed: Vec<String> = vols.attachments(CHAT).into_iter().map(|(t, e, a)| format!("{t} {e} {}", a.mode.word())).collect();
        listed.sort();
        assert_eq!(listed, [format!("container:tool {engine} ro"), format!("report/web {engine} rw")]);
    }

    #[test]
    fn another_chats_volume_reads_as_unknown_and_bad_input_is_refused() {
        let (vols, fake) = (Volumes::in_memory(), Fake::new());
        let engine = shop(&vols, &fake);
        for (volume, said) in [(engine.as_str(), "No volume with that id in this chat.".to_string()), ("shop/db", "No volume 'shop/db' in this chat.".to_string())] {
            let error = vols.attach("chat-2", volume, "blog/api", how(Mode::Ro), &[], 2).unwrap_err();
            assert_eq!(error, said);
            assert!(!error.contains(CHAT) && !error.contains("chat-1"), "the owner is never named: {error}");
            assert_eq!(vols.detach("chat-2", volume, "blog/api", 2).unwrap_err(), said);
        }
        assert!(vols.attach(CHAT, "shop/nope", "blog/api", how(Mode::Ro), &[], 2).unwrap_err().contains("No volume"));
        assert!(vols.attach(CHAT, "../x", "blog/api", how(Mode::Ro), &[], 2).unwrap_err().contains("No volume"));
        assert!(vols.attach("", "shop/db", "blog/api", how(Mode::Ro), &[], 2).unwrap_err().contains("unclear"));
        assert!(vols.attach(CHAT, "shop/db", "", how(Mode::Ro), &[], 2).unwrap_err().contains("target"));
        for path in ["relative", "/", "/a/../b", "/a:b"] {
            let bad = Attach { mode: Mode::Ro, path: path.into() };
            assert!(vols.attach(CHAT, "shop/db", "blog/api", bad, &[], 2).unwrap_err().contains("path"), "{path}");
        }
        // A restored copy is kept data, not something to mount elsewhere.
        fake.put("r-1", "orders:1");
        vols.register_restored("r-1", &engine, CHAT, "shop", 1, 2).unwrap();
        assert!(vols.attach(CHAT, "r-1", "blog/api", how(Mode::Ro), &[], 3).unwrap_err().contains("No volume"));
        assert!(vols.attachments(CHAT).is_empty());
        assert_eq!(Mode::parse("").unwrap(), Mode::Ro);
        assert_eq!(Mode::parse("read-write").unwrap(), Mode::Rw);
        assert!(Mode::parse("wx").is_err());
    }

    #[test]
    fn an_attached_volume_is_not_deleted_or_switched_and_clear_drops_attaches() {
        let (vols, fake) = (Volumes::in_memory(), Fake::new());
        let engine = shop_with_copy(&vols, &fake);
        vols.attach(CHAT, "shop/db", "blog/api", how(Mode::Ro), &[], 3).unwrap();
        let refused = vols.request_delete(Actor::LocalPerson, CHAT, "shop", "db", 4).unwrap_err();
        assert!(refused.contains("detach it first") && refused.contains("blog/api"), "{refused}");
        assert!(vols.cut_over(&engine, "r-17", 1).unwrap_err().contains("detach it first"));
        // A confirmation asked before the attach is stale after it.
        vols.detach(CHAT, "shop/db", "blog/api", 5).unwrap();
        let c = vols.request_delete(Actor::LocalPerson, CHAT, "shop", "db", 6).unwrap();
        vols.attach(CHAT, "shop/db", "blog/api", how(Mode::Ro), &[], 7).unwrap();
        assert!(vols.confirm_delete(Actor::LocalPerson, CHAT, &c.token, &fake, 8).is_err());
        assert_eq!(fake.get(&engine).as_deref(), Some("orders:1,2,3"));
        // Undo puts the record back exactly.
        vols.restore_attach(&engine, "blog/api", None).unwrap();
        assert!(vols.attachments(CHAT).is_empty());
        vols.restore_attach(&engine, "blog/api", Some(how(Mode::Ro))).unwrap();
        vols.clear(CHAT, 9).unwrap();
        assert!(vols.attachments(CHAT).is_empty(), "a clear takes the chat's targets, so their attaches go");
        assert_eq!(fake.get(&engine).as_deref(), Some("orders:1,2,3"));
    }

    #[test]
    fn attaches_survive_reopening_the_index() {
        let path = std::env::temp_dir().join(format!("ducky-volumes-attach-{}.json", std::process::id()));
        let _ = std::fs::remove_file(&path);
        {
            let vols = Volumes::open(&path).unwrap();
            vols.declare(CHAT, "shop", Kind::Volume, &db(), 1).unwrap();
            vols.attach(CHAT, "shop/db", "blog/api", how(Mode::Rw), &[], 2).unwrap();
        }
        let vols = Volumes::open(&path).unwrap();
        assert_eq!(vols.own(CHAT, "shop/db").unwrap().attached_to["blog/api"], how(Mode::Rw));
        assert!(vols.attach(CHAT, "shop/db", "report/web", how(Mode::Rw), &[], 3).is_err(), "the writer is still recorded");
        std::fs::remove_file(&path).unwrap();
    }
}
