//! What a chat's engine things take on disk (S7.3 point 4): the last measured size of
//! its images, with when it was measured, or unknown. Measured while the engine runs,
//! read without it: `status` and `open_sandbox` never wake an engine to show a size.
//! Layers shared by several images count once.
//!
//! S7.17: `inventory` splits what the engine holds into separate figures, `preview_cleanup`
//! picks only unreferenced Ducky-owned images, finished build cache and disposable
//! artifacts (every other item says why it stays), and `apply_cleanup` removes a preview's
//! items after rechecking each one, then reports what the store and the host freed.
//! `PodmanDisk` is the real engine behind them; `production_disk` is None unless Ducky's
//! engine is already running.
//!
//! Disk work: call from `spawn_blocking`.
#![allow(clippy::disallowed_methods)]

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::paths::SIZE_WARN_BYTES;
use super::resources::{Index, Kind, State, INVENTORY_LIMIT};
use super::vm::build::Recording;
use super::vm::{EngineState, VmError, VmResult};

pub const VERSION: u64 = 1;

/// Measured sizes, one file per Ducky install, outside every sandbox.
pub fn store_path() -> PathBuf {
    crate::app_data_dir().join("sandbox-storage.json")
}

/// One chat's last measurement: layer digest -> bytes, and when.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Measured {
    pub layers: BTreeMap<String, u64>,
    pub at: f64,
}

impl Measured {
    /// Each layer once, however many of the chat's images share it.
    pub fn unique_bytes(&self) -> u64 {
        self.layers.values().sum()
    }
}

/// Layers of the chat's images as the engine reported them, `(digest, bytes)` per
/// image; a digest seen twice is one layer.
pub fn measure(images: &[Vec<(String, u64)>], at: f64) -> Measured {
    let mut layers = BTreeMap::new();
    for (digest, bytes) in images.iter().flatten() {
        layers.insert(digest.clone(), *bytes);
    }
    Measured { layers, at }
}

// ponytail: one process lock for the sizes file.
static FILE: Mutex<()> = Mutex::new(());

fn load(path: &Path) -> BTreeMap<String, Measured> {
    // ponytail: a damaged or newer file reads as "unknown"; the next measurement rewrites it.
    let Ok(text) = std::fs::read_to_string(path) else { return BTreeMap::new() };
    let Ok(v) = serde_json::from_str::<Value>(&text) else { return BTreeMap::new() };
    if v.get("version").and_then(Value::as_u64) != Some(VERSION) {
        return BTreeMap::new();
    }
    let Some(chats) = v.get("chats").and_then(Value::as_object) else { return BTreeMap::new() };
    chats
        .iter()
        .filter_map(|(chat, m)| {
            let layers = m.get("layers")?.as_object()?.iter().filter_map(|(d, b)| Some((d.clone(), b.as_u64()?))).collect();
            Some((chat.clone(), Measured { layers, at: m.get("at")?.as_f64()? }))
        })
        .collect()
}

fn write(path: &Path, all: &BTreeMap<String, Measured>) -> Result<(), String> {
    let chats: serde_json::Map<String, Value> = all.iter().map(|(c, m)| (c.clone(), json!({"layers": m.layers, "at": m.at}))).collect();
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(&json!({"version": VERSION, "chats": chats})).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, path).map_err(|e| e.to_string())
}

/// Save one chat's measurement (write-then-rename).
pub fn record(path: &Path, chat: &str, m: &Measured) -> Result<(), String> {
    let _g = FILE.lock().unwrap_or_else(|p| p.into_inner());
    let mut all = load(path);
    all.insert(chat.into(), m.clone());
    write(path, &all)
}

/// Forget a chat's measurement (its images were cleared): unknown again, not "0 MB".
pub fn forget(path: &Path, chat: &str) -> Result<(), String> {
    let _g = FILE.lock().unwrap_or_else(|p| p.into_inner());
    let mut all = load(path);
    if all.remove(chat).is_none() {
        return Ok(());
    }
    write(path, &all)
}

pub fn last(path: &Path, chat: &str) -> Option<Measured> {
    let _g = FILE.lock().unwrap_or_else(|p| p.into_inner());
    load(path).remove(chat)
}

fn mb(bytes: u64) -> f64 {
    (bytes as f64 / 1_048_576.0 * 10.0).round() / 10.0
}

/// Fields for `status` and `open_sandbox`: `images_mb` and `images_measured_at` (null
/// when never measured), and `size_warning` over the work folder plus the images'
/// unique bytes.
pub fn fields(path: &Path, chat: &str, work_bytes: u64) -> Value {
    let m = last(path, chat);
    let images = m.as_ref().map(Measured::unique_bytes);
    json!({
        "images_mb": images.map(mb),
        "images_measured_at": m.as_ref().map(|m| m.at),
        "size_warning": work_bytes.saturating_add(images.unwrap_or(0)) > SIZE_WARN_BYTES,
    })
}

// ---------------------------------------------------------------- S7.17 inventory

fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or_default()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Piece {
    Image,
    /// A build cache entry; `done` false while its build runs.
    BuildCache,
    /// A disposable leftover (stopped temporary container, export file).
    Artifact,
    Volume,
    Backup,
}

/// One thing the engine stores, as it reports it.
#[derive(Clone, Debug, PartialEq)]
pub struct Item {
    pub id: String,
    pub name: String,
    pub piece: Piece,
    /// Ducky's creation token from the item's metadata (images).
    pub token: Option<String>,
    /// Image layers `(digest, bytes)`; None = size unknown.
    pub layers: Vec<(String, Option<u64>)>,
    /// Size of anything that is not layered.
    pub bytes: Option<u64>,
    /// Containers or jobs using it right now.
    pub users: Vec<String>,
    pub done: bool,
}

/// Sizes measured outside the store's contents. None = unknown.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Usage {
    /// The VM disk's allocated size (its ceiling).
    pub allocation: Option<u64>,
    /// What the VM disk or store takes on the host now.
    pub host: Option<u64>,
    /// What the store says its contents take.
    pub store: Option<u64>,
    /// What the store says all its volumes take together: no list has a size for each.
    pub volumes: Option<u64>,
}

/// The storage engine, as cleanup needs it.
pub trait Disk {
    fn engine_id(&self) -> String;
    /// Read-only; never wakes the engine.
    fn state(&self) -> EngineState;
    /// The engine is Ducky's own machine (its build cache and leftovers are Ducky's).
    fn ducky_machine(&self) -> bool;
    /// At most `limit` items. Only called while Ready.
    fn items(&self, limit: usize) -> VmResult<Vec<Item>>;
    fn usage(&self) -> Usage;
    fn remove(&self, item: &Item) -> VmResult<()>;
    /// The engine `item` is in, by the name the resource index has for it.
    fn engine_of(&self, _item: &Item) -> String {
        self.engine_id()
    }
    /// An item with this id could be listed now: not one of a machine that sleeps.
    fn covers(&self, _id: &str) -> bool {
        true
    }
}

fn sum(values: impl IntoIterator<Item = Option<u64>>) -> Option<u64> {
    values.into_iter().try_fold(0u64, |acc, v| v.map(|v| acc.saturating_add(v)))
}

/// Layer digest -> (size, images holding it).
fn layer_map<'a>(items: impl Iterator<Item = &'a Item>) -> BTreeMap<&'a str, (Option<u64>, usize)> {
    let mut map: BTreeMap<&str, (Option<u64>, usize)> = BTreeMap::new();
    for item in items {
        // A digest listed twice in one image is still one layer.
        for (digest, bytes) in item.layers.iter().map(|(d, b)| (d, b)).collect::<BTreeMap<_, _>>() {
            let e = map.entry(digest.as_str()).or_insert((*bytes, 0));
            e.1 += 1;
        }
    }
    map
}

/// Separate figures; never added up. Shared layers once, VM disk apart from its contents.
#[derive(Clone, Debug, PartialEq)]
pub struct Inventory {
    pub usage: Usage,
    pub private_layers: Option<u64>,
    pub shared_layers: Option<u64>,
    pub build_cache: Option<u64>,
    pub artifacts: Option<u64>,
    pub volumes: Option<u64>,
    pub backups: Option<u64>,
    /// Sandbox work folders, measured by the caller.
    pub work_folders: Option<u64>,
    /// When measured; older than now when read from the cache.
    pub at: f64,
    pub live: bool,
}

impl Inventory {
    fn of(items: &[Item], usage: Usage, work_folders: Option<u64>) -> Self {
        let layers = layer_map(items.iter().filter(|i| i.piece == Piece::Image));
        let by = |p: Piece| sum(items.iter().filter(|i| i.piece == p).map(|i| i.bytes));
        let volumes = by(Piece::Volume).or(usage.volumes);
        Inventory {
            usage,
            private_layers: sum(layers.values().filter(|(_, n)| *n == 1).map(|(b, _)| *b)),
            shared_layers: sum(layers.values().filter(|(_, n)| *n > 1).map(|(b, _)| *b)),
            build_cache: by(Piece::BuildCache),
            artifacts: by(Piece::Artifact),
            volumes,
            backups: by(Piece::Backup),
            work_folders,
            at: now(),
            live: true,
        }
    }

    pub fn to_json(&self) -> Value {
        json!({"machine_allocation": self.usage.allocation, "host_usage": self.usage.host, "store_usage": self.usage.store,
               "private_layers": self.private_layers, "shared_layers": self.shared_layers, "build_cache": self.build_cache,
               "artifacts": self.artifacts, "volumes": self.volumes, "backups": self.backups, "work_folders": self.work_folders,
               "measured_at": self.at, "age_s": (now() - self.at).max(0.0).round(), "live": self.live})
    }

    fn from_json(v: &Value) -> Option<Self> {
        let n = |k: &str| v.get(k).and_then(Value::as_u64);
        Some(Inventory {
            usage: Usage { allocation: n("machine_allocation"), host: n("host_usage"), store: n("store_usage"), volumes: None },
            private_layers: n("private_layers"),
            shared_layers: n("shared_layers"),
            build_cache: n("build_cache"),
            artifacts: n("artifacts"),
            volumes: n("volumes"),
            backups: n("backups"),
            work_folders: n("work_folders"),
            at: v.get("measured_at")?.as_f64()?,
            live: false,
        })
    }
}

/// The last live inventory, outside every sandbox.
pub fn usage_cache_path() -> PathBuf {
    crate::app_data_dir().join("sandbox-storage-usage.json")
}

/// Ready engine: measured now and cached. Otherwise the cached figures with their age
/// (`live` false), or None when never measured. Never starts the engine.
pub fn inventory(disk: &dyn Disk, cache: &Path, work_folders: Option<u64>) -> Option<Inventory> {
    if disk.state() == EngineState::Ready {
        if let Ok(items) = disk.items(INVENTORY_LIMIT) {
            let inv = Inventory::of(&items, disk.usage(), work_folders);
            let _ = std::fs::write(cache, inv.to_json().to_string());
            return Some(inv);
        }
    }
    let v: Value = serde_json::from_str(&std::fs::read_to_string(cache).ok()?).ok()?;
    Inventory::from_json(&v)
}

// ---------------------------------------------------------------- S7.17 preview and apply

/// Why an item stays, or None when cleanup may remove it.
fn retain_reason(item: &Item, index: &Index, engine: &str, ducky_machine: bool, protect: &BTreeMap<String, String>) -> Option<String> {
    match item.piece {
        Piece::Volume => return Some("data volume".into()),
        Piece::Backup => return Some("backup".into()),
        _ => {}
    }
    if let Some(why) = protect.get(&item.id).or_else(|| protect.get(super::inventory::image_place(&item.id).0)).or_else(|| protect.get(&item.name)) {
        return Some(why.clone());
    }
    if !item.users.is_empty() {
        return Some(format!("in use by {}", item.users.join(", ")));
    }
    match item.piece {
        Piece::Image if super::vm::control::is_box_image(&item.name) => Some("Ducky's sandbox image".into()),
        Piece::Image => {
            let Some(rec) = index.get(&item.name) else { return Some("not made by Ducky".into()) };
            let ours = rec.owner.instance == index.instance
                && rec.owner.engine == engine
                && rec.kind == Kind::Image
                && item.token.as_deref() == Some(rec.token.as_str());
            if !ours {
                return Some("not made by Ducky".into());
            }
            // The record has the engine's own id, without the machine a row's id names.
            if rec.state != State::Ready || rec.id.as_deref() != Some(super::inventory::image_place(&item.id).0) {
                return Some("ownership uncertain".into());
            }
            let users: Vec<&str> = index
                .records
                .iter()
                .filter(|r| r.state != State::Missing && r.refs.contains(&rec.name))
                .map(|r| r.display.as_str())
                .collect();
            (!users.is_empty()).then(|| format!("used by {}", users.join(", ")))
        }
        _ if !ducky_machine => Some("not Ducky's engine".into()),
        Piece::BuildCache if !item.done => Some("build still running".into()),
        _ => None,
    }
}

/// What a removal is bound to: the item exactly as previewed.
fn fingerprint(item: &Item) -> String {
    let mut h = Sha256::new();
    h.update(format!("{:?}", item).as_bytes());
    h.finalize().iter().take(12).map(|b| format!("{b:02x}")).collect()
}

/// Preview time limit.
pub const PREVIEW_TTL: f64 = 300.0;

#[derive(Clone, Debug, PartialEq)]
pub struct Preview {
    /// Bound to the item set: a different set is a different id.
    pub id: String,
    pub engine: String,
    pub expires: f64,
    /// (item id, name, fingerprint) to remove.
    pub remove: Vec<(String, String, String)>,
    /// (name, why) kept.
    pub retained: Vec<(String, String)>,
    /// Store bytes the removal should free: layers no kept image holds, once each.
    /// None when a size is unknown.
    pub reclaim: Option<u64>,
    /// Item name -> what it is and takes, for every item removed or kept.
    pub sizes: BTreeMap<String, Footprint>,
}

/// One previewed item's kind and size. None = not measured.
#[derive(Clone, Debug, PartialEq)]
pub struct Footprint {
    pub piece: Piece,
    /// Its layers once each, or its own size.
    pub bytes: Option<u64>,
    /// What removing it alone frees: its layers no other listed image holds.
    pub unique: Option<u64>,
}

fn footprint(item: &Item, every_layer: &BTreeMap<&str, (Option<u64>, usize)>) -> Footprint {
    if item.piece != Piece::Image {
        return Footprint { piece: item.piece, bytes: item.bytes, unique: item.bytes };
    }
    let own = layer_map(std::iter::once(item));
    let bytes = sum(own.values().map(|(b, _)| *b));
    let unique = sum(own.iter().filter(|(d, _)| every_layer.get(*d).is_none_or(|(_, n)| *n <= 1)).map(|(_, (b, _))| *b));
    Footprint { piece: item.piece, bytes, unique }
}

impl Preview {
    pub fn to_json(&self) -> Value {
        json!({"id": self.id, "expires": self.expires, "reclaimable": self.reclaim,
               "remove": self.remove.iter().map(|(_, n, _)| n).collect::<Vec<_>>(),
               "retained": self.retained.iter().map(|(n, w)| json!({"name": n, "why": w})).collect::<Vec<_>>()})
    }
}

static PREVIEWS: LazyLock<Mutex<HashMap<String, Preview>>> = LazyLock::new(Default::default);
static APPLY: Mutex<()> = Mutex::new(());
static SEQ: AtomicU64 = AtomicU64::new(0);

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// Pick what cleanup may remove. Only while the engine is already Ready; a capped read
/// keeps everything (ownership can't be proven). Never a global prune.
pub fn preview_cleanup(disk: &dyn Disk, index: &Index, protect: &BTreeMap<String, String>) -> Result<Preview, String> {
    if disk.state() != EngineState::Ready {
        return Err("the engine is not running; nothing to preview (it is never started for cleanup)".into());
    }
    let engine = disk.engine_id();
    let items = disk.items(INVENTORY_LIMIT).map_err(|e| e.to_string())?;
    let complete = items.len() < INVENTORY_LIMIT;
    let mut remove = Vec::new();
    let mut retained = Vec::new();
    let mut going = Vec::new();
    let mut staying = Vec::new();
    for item in &items {
        let why = if complete { retain_reason(item, index, &disk.engine_of(item), disk.ducky_machine(), protect) } else { Some("inventory incomplete".into()) };
        match why {
            Some(why) => {
                retained.push((item.name.clone(), why));
                staying.push(item);
            }
            None => {
                remove.push((item.id.clone(), item.name.clone(), fingerprint(item)));
                going.push(item);
            }
        }
    }
    let kept_layers = layer_map(staying.into_iter());
    let freed_layers = layer_map(going.iter().copied().filter(|i| i.piece == Piece::Image));
    let reclaim = sum(
        freed_layers.iter().filter(|(d, _)| !kept_layers.contains_key(*d)).map(|(_, (b, _))| *b)
            .chain(going.iter().filter(|i| i.piece != Piece::Image).map(|i| i.bytes)),
    );
    let every_layer = layer_map(items.iter().filter(|i| i.piece == Piece::Image));
    let sizes = items.iter().map(|i| (i.name.clone(), footprint(i, &every_layer))).collect();
    let mut h = Sha256::new();
    h.update(engine.as_bytes());
    for (id, _, fp) in &remove {
        h.update(id.as_bytes());
        h.update(fp.as_bytes());
    }
    h.update(SEQ.fetch_add(1, Ordering::Relaxed).to_le_bytes());
    let id = h.finalize().iter().take(12).map(|b| format!("{b:02x}")).collect();
    let preview = Preview { id, engine, expires: now() + PREVIEW_TTL, remove, retained, reclaim, sizes };
    lock(&PREVIEWS).insert(preview.id.clone(), preview.clone());
    Ok(preview)
}

/// Who asks to apply. Only the person at this PC may.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Actor {
    LocalPerson,
    Agent,
    Remote,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Applied {
    pub removed: Vec<String>,
    /// (name, why) left alone because it changed or is referenced now.
    pub skipped: Vec<(String, String)>,
    /// (name, engine error).
    pub failed: Vec<(String, String)>,
    /// Measured before and after, not estimated. None when unknown.
    pub store_freed: Option<u64>,
    pub host_freed: Option<u64>,
}

impl Applied {
    pub fn to_json(&self) -> Value {
        json!({"removed": self.removed,
               "skipped": self.skipped.iter().map(|(n, w)| json!({"name": n, "why": w})).collect::<Vec<_>>(),
               "failed": self.failed.iter().map(|(n, e)| json!({"name": n, "error": e})).collect::<Vec<_>>(),
               "store_freed": self.store_freed, "host_freed": self.host_freed})
    }
}

fn freed(before: Option<u64>, after: Option<u64>) -> Option<u64> {
    Some(before?.saturating_sub(after?))
}

/// Remove a preview's items. One use per preview, within its time limit, local person
/// only. Each item is looked up again under the lock and removed only if it is the same
/// item and still removable.
pub fn apply_cleanup(actor: Actor, preview_id: &str, disk: &dyn Disk, index: &Index, protect: &BTreeMap<String, String>) -> Result<Applied, String> {
    if actor != Actor::LocalPerson {
        return Err("only the person at this PC can free storage".into());
    }
    let _held = lock(&APPLY);
    let preview = lock(&PREVIEWS).remove(preview_id).ok_or("this preview was used or never made; preview again")?;
    if now() > preview.expires {
        return Err("this preview expired; preview again".into());
    }
    if disk.engine_id() != preview.engine || disk.state() != EngineState::Ready {
        return Err("the engine changed or is not running; nothing was removed".into());
    }
    let items = disk.items(INVENTORY_LIMIT).map_err(|e| e.to_string())?;
    if items.len() >= INVENTORY_LIMIT {
        return Err("inventory incomplete; nothing was removed".into());
    }
    let before = disk.usage();
    let mut out = Applied::default();
    for (id, name, fp) in &preview.remove {
        let Some(item) = items.iter().find(|i| i.id == *id) else {
            out.skipped.push((name.clone(), "already gone".into()));
            continue;
        };
        if fingerprint(item) != *fp {
            out.skipped.push((name.clone(), "changed since the preview".into()));
            continue;
        }
        if let Some(why) = retain_reason(item, index, &disk.engine_of(item), disk.ducky_machine(), protect) {
            out.skipped.push((name.clone(), why));
            continue;
        }
        match disk.remove(item) {
            Ok(()) => out.removed.push(name.clone()),
            Err(e) => out.failed.push((name.clone(), e.to_string())),
        }
    }
    let after = disk.usage();
    out.store_freed = freed(before.store, after.store);
    out.host_freed = freed(before.host, after.host);
    Ok(out)
}

// ---------------------------------------------------------------- S7.17 the real disk

/// The image label that carries Ducky's creation token (`resources::Record::token`);
/// `vm::build` writes it on every image it builds. An image without it is "not made by
/// Ducky" and stays.
pub const TOKEN_LABEL: &str = "ducky.token";

/// `podman <argv>` on the engine: its stdout, or why it failed. It must never wake or
/// start the engine.
pub type Podman = Box<dyn Fn(&[&str]) -> Result<Vec<u8>, String> + Send + Sync>;

/// [`Disk`] over Ducky's Podman. Reads are `image ls`, `image inspect`, `manifest inspect`, `image history`,
/// `ps`, `container inspect`, `volume ls` and `system df`; the only changes it can make are
/// `image rm` of one image's exact tags (or its id when it has none) and `rm` of one ended run.
/// Never a prune, never `--force`.
pub struct PodmanDisk {
    pub podman: Podman,
    /// The machine's name, as `project_services::inspect_engine`.
    pub engine_id: String,
    /// Health read; never wakes the engine.
    pub state: Box<dyn Fn() -> EngineState + Send + Sync>,
    pub ducky_machine: bool,
    /// `(allocation, host bytes)` of the machine's disk; None = unknown.
    pub machine_disk: Box<dyn Fn() -> (Option<u64>, Option<u64>) + Send + Sync>,
    /// Where builds are recorded. Each listing confirms the built images it sees there
    /// (`vm::build::confirm_reported`): a stack's service build has no step of its own to
    /// confirm in. None: nothing is confirmed.
    pub confirm: Option<Recording>,
    /// The histories read already, by image id. An id never means other layers, and reading them
    /// is one call per image: with some 20 images the page's first look had no figures.
    pub histories: Histories,
}

type Histories = Arc<Mutex<BTreeMap<String, Vec<Value>>>>;
static HISTORIES: LazyLock<Histories> = LazyLock::new(Histories::default);

fn bad(reason: String) -> VmError {
    VmError::BadRequest { reason }
}

/// A required text field. Missing is an error: a guessed id could remove the wrong thing.
fn text(v: &Value, key: &str, what: &str) -> VmResult<String> {
    let found = v.get(key).and_then(Value::as_str).filter(|s| !s.is_empty());
    found.map(|s| s.trim_start_matches("sha256:").to_string()).ok_or_else(|| bad(format!("podman {what} answered a row without {key}")))
}

/// The name the index reserved, from the reference Podman shows for it.
fn engine_name(reference: &str) -> &str {
    let name = reference.strip_prefix("localhost/").unwrap_or(reference);
    name.strip_suffix(":latest").unwrap_or(name)
}

/// A one-off run's container that ended and that a Ducky before this one left behind: this
/// one's own are looked at once more, then removed (`run_image`).
fn ended_run(name: &str, row: &Value) -> bool {
    use super::vm::{engine, run_image};
    let over = matches!(row["State"].as_str().unwrap_or_default().to_ascii_lowercase().as_str(), "exited" | "stopped" | "dead");
    over && run_image::is_run_name(name) && row["Labels"][engine::RUN_LABEL].as_str() != Some(engine::run_id())
}

/// The image's tags as `image inspect` shows them (`localhost/ducky-ab12cd34/web:latest`).
fn repo_tags(doc: &Value) -> Vec<&str> {
    doc["RepoTags"].as_array().map(|tags| tags.iter().filter_map(Value::as_str).filter(|t| !t.is_empty()).collect()).unwrap_or_default()
}

/// Every manifest digest the image goes by, without `sha256:`.
fn image_digests(doc: &Value) -> Vec<&str> {
    let pulled = doc["RepoDigests"].as_array().into_iter().flatten().filter_map(Value::as_str).filter_map(|name| name.rsplit_once('@')).map(|(_, digest)| digest);
    doc["Digest"].as_str().into_iter().chain(pulled).map(|digest| digest.trim_start_matches("sha256:")).collect()
}

/// A `-rollback` tag (`vm::build::rollback_name`) holds the image a rebuild replaced: it
/// stays until the next rebuild moves that tag on.
fn rollback_holds(tags: &[&str]) -> Vec<String> {
    tags.iter().filter(|tag| tag.ends_with("-rollback")).map(|tag| format!("rollback tag {tag}")).collect()
}

/// Each layer digest (oldest first) with its size from `image history` (newest first,
/// where a step without a layer reports 0 bytes). The two line up only when the sized
/// steps are exactly the layers; anything else leaves every size unknown.
fn layer_sizes(digests: Vec<String>, history: &[Value]) -> Vec<(String, Option<u64>)> {
    let sizes: Vec<u64> = history.iter().rev().filter_map(|h| h.get("size").or_else(|| h.get("Size")).and_then(Value::as_u64)).filter(|b| *b > 0).collect();
    let known = sizes.len() == digests.len();
    digests.into_iter().enumerate().map(|(i, d)| (d, known.then(|| sizes[i]))).collect()
}

/// Podman's JSON list. Unreadable output is an error, never an empty list: an empty list
/// would offer nothing and hide the fault.
fn rows(out: &[u8], what: &str) -> VmResult<Vec<Value>> {
    match serde_json::from_slice::<Value>(out) {
        Ok(Value::Array(rows)) => Ok(rows),
        Ok(_) => Err(bad(format!("podman {what} did not answer a list"))),
        Err(e) => Err(bad(format!("podman {what} answered something unreadable: {e}"))),
    }
}

impl PodmanDisk {
    /// One podman call that must answer a JSON list.
    fn list(&self, args: &[&str]) -> VmResult<Vec<Value>> {
        let what = args.iter().take(2).copied().collect::<Vec<_>>().join(" ");
        rows(&(self.podman)(args).map_err(bad)?, &what)
    }

    /// The digests of the images in the list `id` (one image for several platforms). Anything
    /// that is no list is an error, so nothing is offered on a guess.
    fn list_parts(&self, id: &str) -> VmResult<Vec<String>> {
        let unread = || bad(format!("podman image inspect did not answer for image {id}"));
        let said = (self.podman)(&["manifest", "inspect", id]).map_err(bad)?;
        let doc: Value = serde_json::from_slice(&said).map_err(|_| unread())?;
        doc["manifests"].as_array().ok_or_else(unread)?.iter().map(|part| text(part, "digest", "manifest inspect")).collect()
    }

    fn history(&self, id: &str) -> VmResult<Vec<Value>> {
        if let Some(known) = lock(&self.histories).get(id) {
            return Ok(known.clone());
        }
        let read = self.list(&["image", "history", "--format", "json", id])?;
        lock(&self.histories).insert(id.to_string(), read.clone());
        Ok(read)
    }
}

impl Disk for PodmanDisk {
    fn engine_id(&self) -> String {
        self.engine_id.clone()
    }

    fn state(&self) -> EngineState {
        (self.state)()
    }

    fn ducky_machine(&self) -> bool {
        self.ducky_machine
    }

    // One `image history` call per new image (Podman has no per-layer sizes in one call).
    // An image with no name of any kind is what a build left over (its build cache): not
    // offered while a build works, whose own steps look the same.
    // ponytail: the cache mounts of `RUN --mount=type=cache` have no row in any JSON Podman
    // prints; the engine reset's Clean takes them.
    fn items(&self, limit: usize) -> VmResult<Vec<Item>> {
        let mut ids: Vec<String> = Vec::new();
        let mut shown: BTreeMap<String, String> = BTreeMap::new();
        for row in self.list(&["image", "ls", "--format", "json"])? {
            let id = text(&row, "Id", "image ls")?;
            if !ids.contains(&id) {
                shown.insert(id.clone(), row["Names"][0].as_str().unwrap_or_default().to_string());
                ids.push(id);
            }
        }
        lock(&self.histories).retain(|id, _| ids.contains(id));
        // Every container, build containers included (`--external`), holds its image.
        let mut users: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let (mut building, mut ended) = (false, Vec::new());
        for row in self.list(&["ps", "-a", "--external", "--format", "json"])? {
            let name = match row["Names"][0].as_str() {
                Some(name) if !name.is_empty() => name.to_string(),
                _ => text(&row, "Id", "ps")?,
            };
            building |= name.contains("working-container");
            if ended_run(&name, &row) {
                ended.push((text(&row, "Id", "ps")?, name.clone()));
            }
            // A build from scratch has no image.
            if let Some(image) = row.get("ImageID").and_then(Value::as_str).filter(|i| !i.is_empty()) {
                users.entry(image.trim_start_matches("sha256:").to_string()).or_default().push(name);
            }
        }
        let mut out = Vec::new();
        // By id: an untagged image. Its size is known once every image's layers are.
        let mut unnamed: Vec<String> = Vec::new();
        if !ids.is_empty() {
            let mut args = vec!["image", "inspect"];
            args.extend(ids.iter().map(String::as_str));
            let mut inspected: BTreeMap<String, Value> = BTreeMap::new();
            for doc in self.list(&args)? {
                inspected.insert(text(&doc, "Id", "image inspect")?, doc);
            }
            // One image for several platforms is a list: `image inspect` answers this PC's image
            // in it, never the list. Its images have no name of their own, so the list holds them.
            let mut parts: BTreeMap<String, String> = BTreeMap::new();
            for id in ids.iter().filter(|id| !inspected.contains_key(*id)) {
                let name: String = if shown[id].is_empty() { id.chars().take(12).collect() } else { engine_name(&shown[id]).to_string() };
                for digest in self.list_parts(id)? {
                    parts.insert(digest, name.clone());
                }
                // ponytail: never offered by a cleanup; the person deletes it by its name.
                out.push(Item { id: id.clone(), name, piece: Piece::Image, token: None, layers: Vec::new(), bytes: None, users: vec!["its platforms".into()], done: true });
            }
            let mut unseen: Vec<&String> = parts.keys().collect();
            for id in &ids {
                let Some(doc) = inspected.get(id) else { continue };
                let digests = image_digests(doc);
                unseen.retain(|part| !digests.contains(&part.as_str()));
                let list = digests.iter().find_map(|digest| parts.get(*digest));
                let digests = doc["RootFS"]["Layers"]
                    .as_array()
                    .and_then(|layers| layers.iter().map(|l| l.as_str().map(String::from)).collect::<Option<Vec<String>>>())
                    .ok_or_else(|| bad(format!("podman image inspect answered no layers for image {id}")))?;
                let history = self.history(id)?;
                let label = |at: &Value| at["Labels"][TOKEN_LABEL].as_str().map(String::from);
                let token = label(doc).or_else(|| label(&doc["Config"]));
                let tags = repo_tags(doc);
                // A built image has the caller's tag and the index's reserved name, which ends
                // with its token: that one is its name here. Anything else: its first tag.
                let reserved = token.as_ref().and_then(|t| tags.iter().copied().find(|tag| engine_name(tag).ends_with(&format!("-{t}"))));
                let reference = reserved.or(tags.first().copied()).unwrap_or(shown[id].as_str());
                // A pulled image without a tag still has the digest it was pulled by.
                if tags.is_empty() && list.is_none() && doc["RepoDigests"].as_array().is_none_or(Vec::is_empty) {
                    unnamed.push(id.clone());
                }
                let mut held = users.remove(id).unwrap_or_default();
                held.extend(rollback_holds(&tags));
                held.extend(list.map(|name| format!("{name} (several platforms)")));
                out.push(Item {
                    id: id.clone(),
                    name: if reference.is_empty() { id.chars().take(12).collect() } else { engine_name(reference).to_string() },
                    piece: Piece::Image,
                    token,
                    layers: layer_sizes(digests, &history),
                    bytes: None,
                    users: held,
                    done: true,
                });
            }
            // A list's image that no row here is known as: it may be any of the nameless ones.
            if !unseen.is_empty() {
                for item in out.iter_mut().filter(|item| unnamed.contains(&item.id)) {
                    item.users.push("an image for several platforms".into());
                }
            }
        }
        let own: BTreeMap<String, Option<u64>> = {
            let every_layer = layer_map(out.iter());
            out.iter().filter(|i: &&Item| unnamed.contains(&i.id)).map(|i| (i.id.clone(), footprint(i, &every_layer).unique)).collect()
        };
        for item in out.iter_mut() {
            if let Some(bytes) = own.get(&item.id) {
                (item.piece, item.bytes, item.done, item.layers) = (Piece::BuildCache, *bytes, !building, Vec::new());
            }
        }
        if !ended.is_empty() {
            let mut args = vec!["container", "inspect", "--size"];
            args.extend(ended.iter().map(|(id, _)| id.as_str()));
            // A run that went meanwhile makes the look fail: its size is unknown, nothing more.
            let sizes = self.list(&args).unwrap_or_default();
            for (id, name) in ended {
                let bytes = sizes.iter().find(|doc| doc["Id"].as_str() == Some(id.as_str())).and_then(|doc| doc["SizeRw"].as_u64());
                out.push(Item { id, name, piece: Piece::Artifact, token: None, layers: Vec::new(), bytes, users: Vec::new(), done: true });
            }
        }
        // Built images this listing shows turn their intents Ready, at no further podman call.
        // ponytail: an index read by the caller before this listing still says "ownership
        // uncertain" for them once; the next preview offers them. An index that can't be
        // read confirms nothing, and they stay kept.
        if let Some(recording) = &self.confirm {
            let built: Vec<(String, String, String)> = out.iter().filter_map(|i| Some((i.name.clone(), i.token.clone()?, i.id.clone()))).collect();
            if !built.is_empty() {
                let _ = super::vm::build::confirm_reported(recording, &built);
            }
        }
        // Volumes are only ever shown as kept. An old Podman prints nothing for none.
        let listed = (self.podman)(&["volume", "ls", "--format", "json"]).map_err(bad)?;
        let volumes = if listed.iter().all(u8::is_ascii_whitespace) { Vec::new() } else { rows(&listed, "volume ls")? };
        for row in volumes {
            let name = text(&row, "Name", "volume ls")?;
            // ponytail: no size per volume in any JSON Podman prints (`system df -v` is a text table); unknown.
            out.push(Item { id: name.clone(), name, piece: Piece::Volume, token: None, layers: Vec::new(), bytes: None, users: Vec::new(), done: true });
        }
        out.truncate(limit);
        Ok(out)
    }

    /// `store` is `system df`'s three rows (images with each layer once, containers,
    /// volumes) added up; unreadable is unknown.
    fn usage(&self) -> Usage {
        let (allocation, host) = (self.machine_disk)();
        let rows = self.list(&["system", "df", "--format", "json"]).unwrap_or_default();
        let store = if rows.is_empty() { None } else { sum(rows.iter().map(|r| r.get("RawSize").and_then(Value::as_u64))) };
        let volumes = rows.iter().find(|r| r["Type"] == "Local Volumes").and_then(|r| r["RawSize"].as_u64());
        Usage { allocation, host, store, volumes }
    }

    /// Removes one image, named by its full id. Podman refuses `image rm <id>` without
    /// force once an image has two tags (a built image has the caller's and the reserved
    /// one), so the image's tags are read again by that id and `image rm` gets exactly
    /// those names: each is untagged and the last one removes the image. No tags: the id.
    /// No flag, no force: an image a container still uses is refused by Podman and
    /// reported as failed.
    // ponytail: a container started between the read and the last name leaves the image
    // untagged, not removed; it is then listed by its id and offered again once unused.
    fn remove(&self, item: &Item) -> VmResult<()> {
        if !matches!(item.piece, Piece::Image | Piece::BuildCache | Piece::Artifact) {
            return Err(bad(format!("{} is not an image or a leftover; nothing else is removed here", item.name)));
        }
        if item.id.len() < 12 || !item.id.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(bad(format!("{:?} is not an engine id", item.id)));
        }
        if item.piece == Piece::Artifact {
            // No force: one that runs again is refused by Podman. Its volumes stay.
            return (self.podman)(&["rm", item.id.as_str()]).map(drop).map_err(bad);
        }
        let found = self.list(&["image", "inspect", item.id.as_str()])?;
        let [doc] = found.as_slice() else {
            return Err(bad(format!("podman image inspect did not answer one image for {}", item.id)));
        };
        if text(doc, "Id", "image inspect")? != item.id {
            return Err(bad(format!("podman answered another image for {}", item.id)));
        }
        let tags = repo_tags(doc);
        if tags.iter().any(|tag| tag.starts_with('-')) {
            return Err(bad(format!("{} has a tag that reads as a flag", item.name)));
        }
        let mut args = vec!["image", "rm"];
        if tags.is_empty() {
            args.push(item.id.as_str());
        } else {
            args.extend(tags);
        }
        (self.podman)(&args).map(drop).map_err(bad)
    }
}

/// The disks of several machines as one [`Disk`]: one page, one cleanup. What a chat's own machine
/// has is told apart by its ids ([`super::inventory::image_id`]); its layers are its own too, since
/// the same layer in two machines is there twice.
pub struct Together(pub Vec<(super::vm::Machine, PodmanDisk)>);

impl Together {
    fn with(&self, id: &str) -> Option<&(super::vm::Machine, PodmanDisk)> {
        let (_, machine) = super::inventory::image_place(id);
        self.0.iter().find(|(there, _)| *there == machine)
    }

    /// All of the machines' figures, or None when one is not known.
    fn total(&self, each: &[Usage], figure: fn(&Usage) -> Option<u64>) -> Option<u64> {
        sum(each.iter().map(figure))
    }
}

impl Disk for Together {
    fn engine_id(&self) -> String {
        self.0.iter().map(|(_, disk)| disk.engine_id()).collect::<Vec<_>>().join(" ")
    }
    fn state(&self) -> EngineState {
        // Each was up when this was made; one that went to sleep since makes its listing fail.
        self.0.iter().map(|(_, disk)| disk.state()).find(|state| *state != EngineState::Ready).unwrap_or(if self.0.is_empty() { EngineState::Sleeping } else { EngineState::Ready })
    }
    fn ducky_machine(&self) -> bool {
        self.0.iter().all(|(_, disk)| disk.ducky_machine())
    }
    fn items(&self, limit: usize) -> VmResult<Vec<Item>> {
        let mut out = Vec::new();
        for (machine, disk) in &self.0 {
            let mut items = disk.items(limit)?;
            if let Some(chat) = machine.chat() {
                for item in &mut items {
                    item.id = super::inventory::image_id(&item.id, machine);
                    item.layers.iter_mut().for_each(|(digest, _)| *digest = format!("{chat}:{digest}"));
                }
            }
            out.extend(items);
        }
        out.truncate(limit);
        Ok(out)
    }
    fn usage(&self) -> Usage {
        let each: Vec<Usage> = self.0.iter().map(|(_, disk)| disk.usage()).collect();
        Usage { allocation: self.total(&each, |u| u.allocation), host: self.total(&each, |u| u.host), store: self.total(&each, |u| u.store), volumes: self.total(&each, |u| u.volumes) }
    }
    fn remove(&self, item: &Item) -> VmResult<()> {
        let (id, _) = super::inventory::image_place(&item.id);
        let (_, disk) = self.with(&item.id).ok_or_else(|| bad(format!("the machine with {} is not running", item.name)))?;
        disk.remove(&Item { id: id.to_string(), ..item.clone() })
    }
    fn engine_of(&self, item: &Item) -> String {
        self.with(&item.id).map(|(_, disk)| disk.engine_id()).unwrap_or_default()
    }
    fn covers(&self, id: &str) -> bool {
        self.with(id).is_some()
    }
}

/// What disk files under `root` take on the host: files with one of `extensions` or named
/// one of `names`. None when the folder or every such file is missing (unknown, not 0).
pub(super) fn disk_files_bytes(root: &Path, extensions: &[&str], names: &[&str]) -> Option<u64> {
    let mut found = None;
    // ponytail: 8 folders deep covers a machine folder; no symlinks followed.
    let mut todo = vec![(root.to_path_buf(), 0u8)];
    while let Some((dir, depth)) = todo.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let Ok(meta) = entry.metadata() else { continue };
            let path = entry.path();
            if meta.is_dir() {
                if depth < 8 {
                    todo.push((path, depth + 1));
                }
                continue;
            }
            let ext = path.extension().and_then(|e| e.to_str()).unwrap_or_default();
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or_default();
            if meta.is_file() && (extensions.iter().any(|e| e.eq_ignore_ascii_case(ext)) || names.contains(&name)) {
                // A sparse disk takes its blocks, not its length.
                #[cfg(unix)]
                let bytes = std::os::unix::fs::MetadataExt::blocks(&meta).saturating_mul(512);
                #[cfg(not(unix))]
                let bytes = meta.len();
                found = Some(found.unwrap_or(0u64).saturating_add(bytes));
            }
        }
    }
    found
}

/// [`production_disk`] with everything passed in: None unless `engine` is there and
/// already Ready. Runs nothing.
fn production_disk_from(
    engine: Option<Arc<dyn super::vm::Engine>>,
    podman: Podman,
    engine_id: String,
    ducky_machine: bool,
    machine_disk: Box<dyn Fn() -> (Option<u64>, Option<u64>) + Send + Sync>,
    confirm: Option<Recording>,
) -> Option<PodmanDisk> {
    let engine = engine?;
    if engine.state() != EngineState::Ready {
        return None;
    }
    Some(PodmanDisk { podman, engine_id, state: Box::new(move || engine.state()), ducky_machine, machine_disk, confirm, histories: Arc::clone(&HISTORIES) })
}

/// The Storage page's disk: Ducky's Podman in every machine that is already running.
/// None when there is no engine on this PC or all are asleep; none is ever started or woken
/// for cleanup (`vm::podman_quiet_output` refuses anything but a ready machine).
pub fn production_disk() -> Option<Together> {
    let up: Vec<_> = super::vm::every_vm().into_iter().filter_map(|(machine, vm)| Some((machine.clone(), disk_of(&machine, Arc::new(vm))?))).collect();
    (!up.is_empty()).then_some(Together(up))
}

fn disk_of(machine: &super::vm::Machine, engine: Arc<dyn super::vm::Engine>) -> Option<PodmanDisk> {
    let driver = super::vm::engine::PodmanDriver::for_machine(machine);
    let which = machine.clone();
    let podman: Podman = Box::new(move |args: &[&str]| super::vm::podman_quiet_output(&which, &args.iter().map(|a| a.to_string()).collect::<Vec<_>>()));
    // Windows keeps the machine's `*.vhdx` under its private folder, macOS and Linux their Lima
    // disks under `LIMA_HOME/<machine>`. Every OS's machine is Ducky's own.
    let lima = driver.os.lima();
    let root = if lima { driver.paths.lima_home.join(&driver.machine) } else { super::vm::engine::windows_data(&driver.paths) };
    let names: &'static [&'static str] = if lima { super::vm_disk::LIMA_DISKS } else { &[] };
    // The ceiling is what `df` says inside the machine; one that doesn't answer stays unknown.
    let inside = super::vm::engine::PodmanDriver::for_machine(machine);
    // The disk's file where the machine has it now: a move takes it out of `root`.
    let machine_disk = Box::new(move || {
        let seen = super::vm_disk::measure(&inside);
        (seen.size, seen.file.or_else(|| disk_files_bytes(&root, &["vhdx"], names)))
    });
    let confirm = Recording { index: super::resources::index_path(), engine_id: driver.machine.clone() };
    let mut disk = production_disk_from(Some(engine), podman, driver.machine, true, machine_disk, Some(confirm))?;
    if *machine != super::vm::Machine::Shared {
        // The kept histories are the shared machine's: a listing drops what it doesn't have.
        disk.histories = Histories::default();
    }
    Some(disk)
}

// ---------------------------------------------------------------- volume sizes

/// Bytes of one `system df -v` size ("0B", "12.29kB", "1.073GB"): decimal units, as Podman
/// prints them. None for anything else.
fn human_bytes(text: &str) -> Option<u64> {
    let at = text.find(|c: char| c.is_ascii_alphabetic())?;
    let (number, unit) = text.split_at(at);
    let number: f64 = number.parse().ok()?;
    let scale = match unit {
        "B" => 1.0,
        "kB" | "KB" => 1e3,
        "MB" => 1e6,
        "GB" => 1e9,
        "TB" => 1e12,
        "PB" => 1e15,
        _ => return None,
    };
    (number.is_finite() && number >= 0.0).then(|| (number * scale).round() as u64)
}

/// Each volume's size by engine volume name, from `podman system df -v`'s "Local Volumes"
/// table: no JSON Podman prints has a size per volume (`-v` refuses `--format json`). A row
/// that can't be read is left out, so its volume stays unmeasured instead of 0.
pub fn volume_sizes(table: &str) -> BTreeMap<String, u64> {
    let mut out = BTreeMap::new();
    let mut lines = table.lines().skip_while(|l| !l.trim_start().starts_with("Local Volumes space usage")).skip(1).skip_while(|l| l.trim().is_empty());
    if !lines.next().is_some_and(|header| header.trim_start().starts_with("VOLUME NAME")) {
        return out;
    }
    for line in lines.take_while(|l| !l.trim().is_empty()) {
        let words: Vec<&str> = line.split_whitespace().collect();
        if let [name, _, .., size] = words.as_slice() {
            if let Some(bytes) = human_bytes(size) {
                out.insert(name.to_string(), bytes);
            }
        }
    }
    out
}

/// The volume measurement's podman words. A read-only listing to the VM's idle stop
/// (`vm::is_listing`): the timer runs it every ten minutes, the idle time itself.
pub const VOLUME_SIZES: [&str; 3] = ["system", "df", "-v"];

/// Measures every volume with `podman` (one `system df -v`, which changes nothing) and saves
/// the sizes in `store`. Answers how many records changed. It walks every volume's files, so
/// it is slow on big ones: only the inventory's timer thread calls it, never a page's answer.
pub fn record_volume_sizes(podman: &dyn Fn(&[&str]) -> Result<Vec<u8>, String>, store: &super::volumes::Volumes) -> Result<usize, String> {
    let table = podman(&VOLUME_SIZES)?;
    store.record_sizes(&volume_sizes(&String::from_utf8_lossy(&table)))
}

/// [`record_volume_sizes`] over Ducky's Podman and the live volume index, only while the
/// engine is already running: [`production_disk`] is None otherwise, so a stopped machine
/// is never started to measure.
pub fn measure_volume_sizes() {
    let Some(disk) = production_disk() else { return };
    let Ok(store) = super::containers::live_volumes() else { return };
    measured_into(&disk, store);
}

/// [`measure_volume_sizes`] for a caller that holds the index already: a backup of a volume
/// nobody has looked at yet, which needs its size to know there is room.
pub fn measure_sizes_into(store: &super::volumes::Volumes) {
    if let Some(disk) = production_disk() {
        measured_into(&disk, store);
    }
}

fn measured_into(disk: &Together, store: &super::volumes::Volumes) {
    for (_, disk) in &disk.0 {
        if let Err(why) = record_volume_sizes(&*disk.podman, store) {
            tracing::debug!(%why, "volume sizes were not measured");
        }
    }
}

#[cfg(test)]
mod cleanup_tests {
    use super::*;
    use crate::sandbox::resources::{update, Owner, Record};
    use crate::sandbox::vm::contracts::VmError;
    use std::cell::RefCell;

    struct Fake {
        state: EngineState,
        ours: bool,
        items: RefCell<Vec<Item>>,
        removed: RefCell<Vec<String>>,
        fail: Option<String>,
        /// Host file size: a VM disk that does not shrink.
        host: Option<u64>,
    }

    impl Fake {
        fn new() -> Self {
            Fake { state: EngineState::Ready, ours: true, items: RefCell::default(), removed: RefCell::default(), fail: None, host: Some(10_000) }
        }
        fn put(&self, item: Item) {
            self.items.borrow_mut().push(item);
        }
    }

    impl Disk for Fake {
        fn engine_id(&self) -> String {
            "vm-1".into()
        }
        fn state(&self) -> EngineState {
            self.state.clone()
        }
        fn ducky_machine(&self) -> bool {
            self.ours
        }
        fn items(&self, limit: usize) -> VmResult<Vec<Item>> {
            Ok(self.items.borrow().iter().take(limit).cloned().collect())
        }
        fn usage(&self) -> Usage {
            let items = self.items.borrow();
            let layers = sum(layer_map(items.iter()).values().map(|(b, _)| *b));
            let rest = sum(items.iter().filter(|i| i.layers.is_empty()).map(|i| i.bytes));
            Usage { allocation: Some(64_000), host: self.host, store: layers.zip(rest).map(|(a, b)| a + b), volumes: None }
        }
        fn remove(&self, item: &Item) -> VmResult<()> {
            if self.fail.as_deref() == Some(item.name.as_str()) {
                return Err(VmError::BadRequest { reason: "busy".into() });
            }
            self.removed.borrow_mut().push(item.id.clone());
            self.items.borrow_mut().retain(|i| i.id != item.id);
            Ok(())
        }
    }

    fn item(id: &str, name: &str, piece: Piece, layers: &[(&str, Option<u64>)], bytes: Option<u64>) -> Item {
        Item { id: id.into(), name: name.into(), piece, token: None, layers: layers.iter().map(|(d, b)| (d.to_string(), *b)).collect(), bytes, users: vec![], done: true }
    }

    fn tmp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ducky-storage17-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("index.json")
    }

    /// A Ducky image record confirmed against the fake; returns the engine item.
    fn ducky_image(path: &Path, disk: &Fake, owner: &Owner, id: &str, layers: &[(&str, Option<u64>)]) -> (Record, Item) {
        struct Seen<'a>(&'a Fake);
        impl crate::sandbox::resources::Store for Seen<'_> {
            fn engine_id(&self) -> String {
                "vm-1".into()
            }
            fn state(&self) -> EngineState {
                EngineState::Ready
            }
            fn list(&self, _: usize) -> VmResult<Vec<crate::sandbox::resources::Seen>> {
                Ok(self.0.items.borrow().iter().map(|i| crate::sandbox::resources::Seen {
                    id: i.id.clone(), name: i.name.clone(), kind: Kind::Image, token: i.token.clone(), labels: Default::default() }).collect())
            }
            fn remove(&self, _: &str) -> VmResult<()> {
                unreachable!()
            }
        }
        let rec = update(path, |ix| ix.reserve(owner, Kind::Image, "web", &[], &Default::default())).unwrap();
        let mut it = item(id, &rec.name, Piece::Image, layers, None);
        it.token = Some(rec.token.clone());
        disk.put(it.clone());
        update(path, |ix| ix.confirm(&rec.name, id, &Seen(disk))).unwrap();
        (rec, it)
    }

    fn setup(name: &str) -> (PathBuf, Owner) {
        let path = tmp(name);
        let ix = Index::load(&path).unwrap();
        ix.save(&path).unwrap();
        let owner = ix.owner("vm-1", "chat-a", "shop", 1).unwrap();
        (path, owner)
    }

    #[test]
    fn a_shared_layer_counts_once_and_the_tag_in_use_stays() {
        let (path, a) = setup("shared");
        let disk = Fake::new();
        let (_, old) = ducky_image(&path, &disk, &a, "img-old", &[("base", Some(100)), ("v1", Some(7))]);
        let (_, mut live) = ducky_image(&path, &disk, &a, "img-live", &[("base", Some(100)), ("v2", Some(9))]);
        live.users = vec!["box-1".into()];
        disk.items.borrow_mut().retain(|i| i.id != "img-live");
        disk.put(live);
        let ix = Index::load(&path).unwrap();

        let inv = inventory(&disk, &path.with_file_name("usage.json"), Some(5)).unwrap();
        assert_eq!((inv.private_layers, inv.shared_layers), (Some(16), Some(100)));
        assert_eq!(inv.usage.allocation, Some(64_000), "the VM disk is its own figure");

        let p = preview_cleanup(&disk, &ix, &BTreeMap::new()).unwrap();
        assert_eq!(p.remove.len(), 1);
        assert_eq!(p.remove[0].1, old.name);
        assert_eq!(p.reclaim, Some(7), "the base layer stays with the image in use");
        assert!(p.retained.iter().any(|(_, w)| w.contains("box-1")));

        let done = apply_cleanup(Actor::LocalPerson, &p.id, &disk, &ix, &BTreeMap::new()).unwrap();
        assert_eq!(done.removed, vec![old.name]);
        assert_eq!(done.store_freed, Some(7), "measured delta");
        assert_eq!(done.host_freed, Some(0), "the VM disk did not shrink");
        assert_eq!(*disk.removed.borrow(), vec!["img-old".to_string()]);
    }

    #[test]
    fn retained_data_and_foreign_things_are_never_offered() {
        let (path, _) = setup("retained");
        let disk = Fake::new();
        disk.put(item("vol", "ducky-vol-db", Piece::Volume, &[], Some(500)));
        disk.put(item("bak", "db-backup", Piece::Backup, &[], Some(300)));
        disk.put(item("pg", "postgres:16", Piece::Image, &[("pg", Some(80))], None));
        disk.put(item("box", "localhost/ducky-box:3", Piece::Image, &[("box", Some(90))], None));
        let mut running = item("bc-1", "cache-1", Piece::BuildCache, &[], Some(40));
        running.done = false;
        disk.put(running);
        disk.put(item("bc-2", "cache-2", Piece::BuildCache, &[], Some(60)));
        disk.put(item("tmp", "export.tar", Piece::Artifact, &[], Some(5)));
        disk.put(item("rb", "web-rollback", Piece::Artifact, &[], Some(9)));
        let protect: BTreeMap<String, String> = [("web-rollback".to_string(), "rollback target".to_string())].into();
        let ix = Index::load(&path).unwrap();
        let p = preview_cleanup(&disk, &ix, &protect).unwrap();
        let names: Vec<&str> = p.remove.iter().map(|(_, n, _)| n.as_str()).collect();
        assert_eq!(names, vec!["cache-2", "export.tar"]);
        assert_eq!(p.reclaim, Some(65));
        assert_eq!(p.retained.len(), 6);
        let why = |n: &str| p.retained.iter().find(|(x, _)| x == n).unwrap().1.clone();
        assert_eq!(why("ducky-vol-db"), "data volume");
        assert_eq!(why("db-backup"), "backup");
        assert_eq!(why("postgres:16"), "not made by Ducky");
        assert_eq!(why("localhost/ducky-box:3"), "Ducky's sandbox image");
        assert_eq!(why("cache-1"), "build still running");
        assert_eq!(why("web-rollback"), "rollback target");
    }

    #[test]
    fn an_unrelated_podman_project_is_left_alone() {
        let (path, _) = setup("podman");
        let mut disk = Fake::new();
        disk.ours = false;
        disk.put(item("i", "myapp", Piece::Image, &[("x", Some(1))], None));
        disk.put(item("c", "cache", Piece::BuildCache, &[], Some(2)));
        disk.put(item("a", "leftover", Piece::Artifact, &[], Some(3)));
        let p = preview_cleanup(&disk, &Index::load(&path).unwrap(), &BTreeMap::new()).unwrap();
        assert!(p.remove.is_empty());
        assert_eq!(p.retained.len(), 3);
        assert_eq!(p.reclaim, Some(0));
    }

    #[test]
    fn an_image_first_used_during_cleanup_is_skipped() {
        let (path, a) = setup("race");
        let disk = Fake::new();
        let (r1, _) = ducky_image(&path, &disk, &a, "img-1", &[("l1", Some(10))]);
        let (r2, _) = ducky_image(&path, &disk, &a, "img-2", &[("l2", Some(20))]);
        let ix = Index::load(&path).unwrap();
        let p = preview_cleanup(&disk, &ix, &BTreeMap::new()).unwrap();
        assert_eq!(p.remove.len(), 2);
        // img-1 started a container; img-2 got a new box record referencing it.
        disk.items.borrow_mut().iter_mut().find(|i| i.id == "img-1").unwrap().users = vec!["box-9".into()];
        update(&path, |ix| ix.reserve(&a, Kind::Box, "new-box", std::slice::from_ref(&r2.name), &Default::default())).unwrap();
        let ix = Index::load(&path).unwrap();
        let done = apply_cleanup(Actor::LocalPerson, &p.id, &disk, &ix, &BTreeMap::new()).unwrap();
        assert!(done.removed.is_empty());
        assert_eq!(done.skipped.len(), 2);
        assert_eq!(done.skipped[0], (r1.name, "changed since the preview".to_string()));
        assert!(done.skipped[1].1.contains("new-box"));
        assert!(disk.removed.borrow().is_empty());
        assert_eq!(done.store_freed, Some(0));
    }

    #[test]
    fn unknown_sizes_stay_unknown() {
        let (path, _) = setup("unknown");
        let mut disk = Fake::new();
        disk.host = None;
        disk.put(item("c", "cache", Piece::BuildCache, &[], None));
        disk.put(item("i", "other", Piece::Image, &[("x", None)], None));
        let inv = inventory(&disk, &path.with_file_name("usage.json"), None).unwrap();
        assert_eq!((inv.build_cache, inv.private_layers, inv.usage.host, inv.work_folders), (None, None, None, None));
        let p = preview_cleanup(&disk, &Index::load(&path).unwrap(), &BTreeMap::new()).unwrap();
        assert_eq!(p.reclaim, None);
        let done = apply_cleanup(Actor::LocalPerson, &p.id, &disk, &Index::load(&path).unwrap(), &BTreeMap::new()).unwrap();
        assert_eq!(done.removed, vec!["cache".to_string()]);
        assert_eq!((done.store_freed, done.host_freed), (None, None));
    }

    #[test]
    fn each_previewed_item_carries_its_kind_its_size_and_what_it_alone_frees() {
        let (path, _) = setup("sizes");
        let disk = Fake::new();
        disk.put(item("i1", "one", Piece::Image, &[("shared", Some(10)), ("own", Some(5))], None));
        disk.put(item("i2", "two", Piece::Image, &[("shared", Some(10))], None));
        disk.put(item("c", "cache", Piece::BuildCache, &[], Some(7)));
        disk.put(item("u", "unsized", Piece::Artifact, &[], None));
        let p = preview_cleanup(&disk, &Index::load(&path).unwrap(), &BTreeMap::new()).unwrap();
        assert_eq!(p.sizes["one"], Footprint { piece: Piece::Image, bytes: Some(15), unique: Some(5) }, "the shared layer is two's too");
        assert_eq!(p.sizes["cache"], Footprint { piece: Piece::BuildCache, bytes: Some(7), unique: Some(7) });
        assert_eq!(p.sizes["unsized"].bytes, None, "an unmeasured item stays unmeasured");
        assert_eq!(p.sizes.len(), 4, "kept items are sized too");
    }

    #[test]
    fn partial_failure_reports_each_item() {
        let (path, _) = setup("partial");
        let mut disk = Fake::new();
        disk.fail = Some("b".into());
        for n in ["a", "b", "c"] {
            disk.put(item(n, n, Piece::Artifact, &[], Some(1)));
        }
        let ix = Index::load(&path).unwrap();
        let p = preview_cleanup(&disk, &ix, &BTreeMap::new()).unwrap();
        let done = apply_cleanup(Actor::LocalPerson, &p.id, &disk, &ix, &BTreeMap::new()).unwrap();
        assert_eq!(done.removed, vec!["a".to_string(), "c".to_string()]);
        assert_eq!(done.failed.len(), 1);
        assert_eq!(done.store_freed, Some(2));
    }

    #[test]
    fn a_preview_is_one_use_local_only_and_never_wakes_the_engine() {
        let (path, _) = setup("rules");
        let mut disk = Fake::new();
        disk.put(item("a", "a", Piece::Artifact, &[], Some(1)));
        let ix = Index::load(&path).unwrap();
        let p = preview_cleanup(&disk, &ix, &BTreeMap::new()).unwrap();
        for who in [Actor::Agent, Actor::Remote] {
            assert!(apply_cleanup(who, &p.id, &disk, &ix, &BTreeMap::new()).is_err());
        }
        apply_cleanup(Actor::LocalPerson, &p.id, &disk, &ix, &BTreeMap::new()).unwrap();
        assert!(apply_cleanup(Actor::LocalPerson, &p.id, &disk, &ix, &BTreeMap::new()).is_err(), "one use");

        let cache = path.with_file_name("usage.json");
        inventory(&disk, &cache, Some(1)).unwrap();
        disk.state = EngineState::Sleeping;
        assert!(preview_cleanup(&disk, &ix, &BTreeMap::new()).is_err());
        let cached = inventory(&disk, &cache, Some(1)).unwrap();
        assert!(!cached.live);
        assert!(cached.to_json()["age_s"].as_f64().is_some());
        assert_eq!(cached.work_folders, Some(1));
    }

    // ------------------------------------------------------------ PodmanDisk

    const IMG_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const IMG_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    type Calls = std::sync::Arc<Mutex<Vec<String>>>;

    /// Podman answering recorded output: two images sharing the `base` layer, image B in
    /// use by `box-1`, one volume. `image_ls` replaces the image list's answer.
    fn recorded(name_a: &str, token_a: &str, image_ls: Option<&str>) -> (PodmanDisk, Calls) {
        let calls = Calls::default();
        let seen = calls.clone();
        let ls = image_ls.map(String::from).unwrap_or_else(|| {
            format!(r#"[{{"Id":"{IMG_A}","Names":["localhost/{name_a}:latest"],"Size":107}},
                       {{"Id":"{IMG_B}","Names":["docker.io/library/postgres:16"],"Size":109}}]"#)
        });
        // As `vm::build` leaves it: the caller's tag, the reserved name and the token label.
        let doc_a = format!(
            r#"{{"Id":"{IMG_A}","RepoTags":["localhost/ducky-chat-a/web:latest","localhost/{name_a}:latest"],"Labels":{{"ducky.token":"{token_a}"}},
                 "RootFS":{{"Type":"layers","Layers":["sha256:base","sha256:v1"]}}}}"#
        );
        let doc_b = format!(
            r#"{{"Id":"{IMG_B}","RepoTags":["docker.io/library/postgres:16"],"Labels":null,
                 "RootFS":{{"Type":"layers","Layers":["sha256:base","sha256:v2"]}}}}"#
        );
        let (inspect, inspect_a) = (format!("[{doc_a},{doc_b}]"), format!("[{doc_a}]"));
        let podman: Podman = Box::new(move |args: &[&str]| {
            let line = args.join(" ");
            seen.lock().unwrap().push(line.clone());
            let out = match line.as_str() {
                "image ls --format json" => ls.clone(),
                "ps -a --external --format json" => format!(r#"[{{"Id":"c1","ImageID":"{IMG_B}","Names":["box-1"],"State":"running"}}]"#),
                "volume ls --format json" => r#"[{"Name":"ducky-vol-db","Driver":"local"}]"#.into(),
                "system df --format json" => r#"[{"Type":"Images","RawSize":116},{"Type":"Containers","RawSize":4},{"Type":"Local Volumes","RawSize":500}]"#.into(),
                l if l == format!("image inspect {IMG_A} {IMG_B}") => inspect.clone(),
                // Newest first; a step without a layer (ENV, CMD) reports 0 bytes.
                l if l == format!("image history --format json {IMG_A}") => r#"[{"id":"x","size":7},{"id":"<missing>","size":0},{"id":"<missing>","size":100}]"#.into(),
                l if l == format!("image history --format json {IMG_B}") => r#"[{"id":"y","size":9},{"id":"<missing>","size":100}]"#.into(),
                l if l == format!("image inspect {IMG_A}") => inspect_a.clone(),
                l if l.starts_with("image rm ") => String::new(),
                other => return Err(format!("unexpected podman call: {other}")),
            };
            Ok(out.into_bytes())
        });
        let disk = PodmanDisk {
            podman,
            engine_id: "vm-1".into(),
            state: Box::new(|| EngineState::Ready),
            ducky_machine: true,
            machine_disk: Box::new(|| (None, Some(10_000))),
            confirm: None,
            histories: Default::default(),
        };
        (disk, calls)
    }

    #[test]
    fn recorded_podman_output_becomes_items_and_usage() {
        let (disk, calls) = recorded("ducky-image-chat-a-tok-1", "tok-1", None);
        let items = disk.items(INVENTORY_LIMIT).unwrap();
        let a = Item {
            id: IMG_A.into(),
            name: "ducky-image-chat-a-tok-1".into(),
            piece: Piece::Image,
            token: Some("tok-1".into()),
            layers: vec![("sha256:base".into(), Some(100)), ("sha256:v1".into(), Some(7))],
            bytes: None,
            users: vec![],
            done: true,
        };
        let b = Item {
            id: IMG_B.into(),
            name: "docker.io/library/postgres:16".into(),
            piece: Piece::Image,
            token: None,
            layers: vec![("sha256:base".into(), Some(100)), ("sha256:v2".into(), Some(9))],
            bytes: None,
            users: vec!["box-1".into()],
            done: true,
        };
        let volume = Item { id: "ducky-vol-db".into(), name: "ducky-vol-db".into(), piece: Piece::Volume, token: None, layers: vec![], bytes: None, users: vec![], done: true };
        assert_eq!(items, vec![a, b, volume], "the shared layer is in both images");
        assert_eq!(disk.usage(), Usage { allocation: None, host: Some(10_000), store: Some(620), volumes: Some(500) }, "an unknown allocation stays unknown");
        assert_eq!(disk.items(2).unwrap().len(), 2, "capped");
        let histories = calls.lock().unwrap().iter().filter(|call| call.starts_with("image history ")).count();
        assert_eq!(histories, 2, "each image's history is read once, however often the page looks");
    }

    #[test]
    fn two_podman_images_sharing_a_layer_count_it_once() {
        let (path, owner) = setup("podman-disk");
        let rec = update(&path, |ix| ix.reserve(&owner, Kind::Image, "web", &[], &Default::default())).unwrap();
        struct Made(crate::sandbox::resources::Seen);
        impl crate::sandbox::resources::Store for Made {
            fn engine_id(&self) -> String {
                "vm-1".into()
            }
            fn state(&self) -> EngineState {
                EngineState::Ready
            }
            fn list(&self, _: usize) -> VmResult<Vec<crate::sandbox::resources::Seen>> {
                Ok(vec![self.0.clone()])
            }
            fn remove(&self, _: &str) -> VmResult<()> {
                unreachable!()
            }
        }
        let made = Made(crate::sandbox::resources::Seen { id: IMG_A.into(), name: rec.name.clone(), kind: Kind::Image, token: Some(rec.token.clone()), labels: Default::default() });
        update(&path, |ix| ix.confirm(&rec.name, IMG_A, &made)).unwrap();
        let ix = Index::load(&path).unwrap();
        let (disk, calls) = recorded(&rec.name, &rec.token, None);

        let inv = inventory(&disk, &path.with_file_name("usage.json"), None).unwrap();
        assert_eq!((inv.private_layers, inv.shared_layers), (Some(16), Some(100)));
        assert_eq!(inv.volumes, Some(500), "podman lists no size per volume, but one for all of them");

        let p = preview_cleanup(&disk, &ix, &BTreeMap::new()).unwrap();
        assert_eq!(p.remove.iter().map(|(id, name, _)| (id.as_str(), name.as_str())).collect::<Vec<_>>(), vec![(IMG_A, rec.name.as_str())]);
        assert_eq!(p.reclaim, Some(7), "the base layer stays with postgres");
        let why = |n: &str| p.retained.iter().find(|(x, _)| x == n).unwrap().1.clone();
        assert_eq!(why("docker.io/library/postgres:16"), "in use by box-1");
        assert_eq!(why("ducky-vol-db"), "data volume");

        let done = apply_cleanup(Actor::LocalPerson, &p.id, &disk, &ix, &BTreeMap::new()).unwrap();
        assert_eq!(done.removed, vec![rec.name.clone()]);
        let calls = calls.lock().unwrap();
        let changing: Vec<&String> = calls.iter().filter(|c| c.contains(" rm") || c.contains("prune") || c.contains("--force") || c.contains("-f ")).collect();
        let both_tags = format!("image rm localhost/ducky-chat-a/web:latest localhost/{}:latest", rec.name);
        assert_eq!(changing, vec![&both_tags], "that image's exact tags, no force, no prune");
    }

    #[test]
    fn a_service_built_image_is_confirmed_by_the_listing_and_then_offered() {
        let (path, _) = setup("podman-service");
        let at = || Recording { index: path.clone(), engine_id: "vm-1".into() };
        // As `project_services` leaves it: an intent, and podman steps nothing confirms after.
        let owner = crate::sandbox::vm::OwnerKey::new("chat-a", "shop");
        let (_, rec) = crate::sandbox::vm::build::record_build(&at(), &owner, "api", vec!["build".into(), ".".into()]).unwrap();
        let (mut disk, calls) = recorded(&rec.name, &rec.token, None);

        // Without the index nothing is confirmed, and an intent is never offered.
        let p = preview_cleanup(&disk, &Index::load(&path).unwrap(), &BTreeMap::new()).unwrap();
        assert!(p.remove.is_empty());
        assert_eq!(p.retained.iter().find(|(n, _)| *n == rec.name).unwrap().1, "ownership uncertain");

        disk.confirm = Some(at());
        disk.items(INVENTORY_LIMIT).unwrap();
        let ix = Index::load(&path).unwrap();
        let ready = ix.get(&rec.name).unwrap();
        assert_eq!((ready.state, ready.id.as_deref()), (State::Ready, Some(IMG_A)));
        let p = preview_cleanup(&disk, &ix, &BTreeMap::new()).unwrap();
        assert_eq!(p.remove.iter().map(|(id, _, _)| id.as_str()).collect::<Vec<_>>(), vec![IMG_A], "unused: offered");
        assert!(!calls.lock().unwrap().iter().any(|c| c.contains(" rm")), "confirming removes nothing");
    }

    #[test]
    fn unreadable_podman_output_is_an_error_not_an_empty_list() {
        for broken in ["{nope", "", r#"{"Id":"x"}"#, r#"[{"Names":["no-id"]}]"#] {
            let (disk, _) = recorded("a", "t", Some(broken));
            assert!(disk.items(INVENTORY_LIMIT).is_err(), "{broken:?}");
        }
        // An image the list names and inspect can't answer for.
        let other = "c".repeat(64);
        let (disk, _) = recorded("a", "t", Some(&format!(r#"[{{"Id":"{other}"}}]"#)));
        assert!(disk.items(INVENTORY_LIMIT).is_err());
        let (path, _) = setup("podman-broken");
        let (disk, calls) = recorded("a", "t", Some("{nope"));
        assert!(preview_cleanup(&disk, &Index::load(&path).unwrap(), &BTreeMap::new()).is_err());
        assert!(inventory(&disk, &path.with_file_name("usage.json"), None).is_none(), "never a made-up inventory");
        assert!(!calls.lock().unwrap().iter().any(|c| c.contains(" rm")));
    }

    #[test]
    fn remove_takes_one_exact_image_id_only() {
        let (disk, calls) = recorded("a", "t", None);
        let image = |id: &str| item(id, "x", Piece::Image, &[], None);
        disk.remove(&image(IMG_A)).unwrap();
        assert!(disk.remove(&image(IMG_B)).is_err(), "an id Podman can't show again is not removed");
        assert_eq!(rollback_holds(&["localhost/ducky-chat-a/web:latest-rollback", "localhost/x:latest"]), vec!["rollback tag localhost/ducky-chat-a/web:latest-rollback"]);
        for bad in ["", "--all", "-a", "web:latest", "aaaa bbbb"] {
            assert!(disk.remove(&image(bad)).is_err(), "{bad:?}");
        }
        assert!(disk.remove(&item("ducky-vol-db", "ducky-vol-db", Piece::Volume, &[], None)).is_err(), "volumes are never removed here");
        // Two tags: Podman refuses the id without force, so the tags it has are named.
        assert_eq!(*calls.lock().unwrap(), vec![format!("image inspect {IMG_A}"), "image rm localhost/ducky-chat-a/web:latest localhost/a:latest".to_string(), format!("image inspect {IMG_B}")]);
    }

    #[test]
    fn what_builds_and_ended_runs_left_is_offered_and_goes_by_its_id() {
        let (left, pulled) = ("c".repeat(64), "d".repeat(64));
        let run = "e".repeat(64);
        let disk_with = |working: bool| {
            let (left, pulled, run) = (left.clone(), pulled.clone(), run.clone());
            let calls = Calls::default();
            let seen = calls.clone();
            let podman: Podman = Box::new(move |args: &[&str]| {
                let line = args.join(" ");
                seen.lock().unwrap().push(line.clone());
                let doc = |id: &str, digests: &str, own: &str| format!(r#"{{"Id":"{id}","RepoTags":[],"RepoDigests":[{digests}],"RootFS":{{"Layers":["sha256:base","{own}"]}}}}"#);
                let (a, b) = (doc(&left, "", "sha256:l"), doc(&pulled, r#""docker.io/library/nginx@sha256:1""#, "sha256:p"));
                let builder = if working { r#",{"Id":"w","Names":["node-working-container"],"State":"unknown"}"# } else { "" };
                Ok(match line.as_str() {
                    "image ls --format json" => format!(r#"[{{"Id":"{left}"}},{{"Id":"{pulled}"}}]"#),
                    "ps -a --external --format json" => format!(
                        r#"[{{"Id":"{run}","Names":["ducky-chat-a-run-3"],"State":"exited","Labels":{{"ducky.run":"an-older-ducky"}}}},
                            {{"Id":"mine","Names":["ducky-chat-a-run-4"],"State":"exited","Labels":{{"ducky.run":"{}"}}}},
                            {{"Id":"kept","Names":["ducky-chat-a-db"],"State":"exited","Labels":null}}{builder}]"#,
                        crate::sandbox::vm::engine::run_id()
                    ),
                    "volume ls --format json" => "[]".into(),
                    l if l == format!("image inspect {left} {pulled}") => format!("[{a},{b}]"),
                    l if l == format!("image inspect {left}") => format!("[{a}]"),
                    l if l.starts_with("image history ") => r#"[{"size":7},{"size":100}]"#.into(),
                    l if l == format!("container inspect --size {run}") => format!(r#"[{{"Id":"{run}","SizeRw":12}}]"#),
                    "system df --format json" => "[]".into(),
                    l if l.starts_with("rm ") || l.starts_with("image rm ") => String::new(),
                    other => return Err(format!("unexpected podman call: {other}")),
                }
                .into_bytes())
            });
            (PodmanDisk { podman, engine_id: "vm-1".into(), state: Box::new(|| EngineState::Ready), ducky_machine: true, machine_disk: Box::new(|| (None, None)), confirm: None, histories: Default::default() }, calls)
        };
        let (path, _) = setup("podman-leftovers");
        let index = Index::load(&path).unwrap();
        let (disk, calls) = disk_with(false);
        let p = preview_cleanup(&disk, &index, &BTreeMap::new()).unwrap();
        assert_eq!(p.remove.iter().map(|(id, _, _)| id.as_str()).collect::<Vec<_>>(), [left.as_str(), run.as_str()], "never the pulled image, this Ducky's run or a saved container");
        assert_eq!(p.reclaim, Some(19), "its own layer and the run's files; the base stays with the pulled one");
        let done = apply_cleanup(Actor::LocalPerson, &p.id, &disk, &index, &BTreeMap::new()).unwrap();
        assert_eq!((done.removed.len(), done.failed.len()), (2, 0));
        let changed: Vec<String> = calls.lock().unwrap().iter().filter(|c| c.starts_with("rm ") || c.starts_with("image rm ")).cloned().collect();
        assert_eq!(changed, [format!("image rm {left}"), format!("rm {run}")]);
        // While a build works its steps look like leftovers: they stay.
        let (disk, _) = disk_with(true);
        let p = preview_cleanup(&disk, &index, &BTreeMap::new()).unwrap();
        assert_eq!(p.remove.len(), 1);
        assert!(p.retained.iter().any(|(_, why)| why == "build still running"));
    }

    /// `image inspect` answers a list with this PC's image in it, so the listing ended with "did
    /// not answer" from the first image for two platforms on.
    #[test]
    fn an_image_for_several_platforms_is_listed_and_its_parts_stay() {
        let (list, x64, arm, left) = ("1".repeat(64), "2".repeat(64), "3".repeat(64), "4".repeat(64));
        let disk_with = |arm_digest: &'static str| {
            let (list, x64, arm, left) = (list.clone(), x64.clone(), arm.clone(), left.clone());
            let podman: Podman = Box::new(move |args: &[&str]| {
                let line = args.join(" ");
                let doc = |id: &str, digest: &str| format!(r#"{{"Id":"{id}","Digest":"sha256:{digest}","RepoTags":[],"RepoDigests":[],"RootFS":{{"Layers":["sha256:l-{digest}"]}}}}"#);
                let (a, b, c) = (doc(&x64, "da"), doc(&arm, arm_digest), doc(&left, "dc"));
                Ok(match line.as_str() {
                    "image ls --format json" => format!(r#"[{{"Id":"{list}","Names":["localhost/shop:1"]}},{{"Id":"{x64}"}},{{"Id":"{arm}"}},{{"Id":"{left}"}}]"#),
                    "ps -a --external --format json" | "volume ls --format json" | "system df --format json" => "[]".into(),
                    l if l == format!("image inspect {list} {x64} {arm} {left}") => format!("[{a},{a},{b},{c}]"),
                    l if l == format!("manifest inspect {list}") => r#"{"manifests":[{"digest":"sha256:da"},{"digest":"sha256:db"}]}"#.into(),
                    l if l.starts_with("image history ") => r#"[{"size":7}]"#.into(),
                    other => return Err(format!("unexpected podman call: {other}")),
                }
                .into_bytes())
            });
            PodmanDisk { podman, engine_id: "vm-1".into(), state: Box::new(|| EngineState::Ready), ducky_machine: true, machine_disk: Box::new(|| (None, None)), confirm: None, histories: Default::default() }
        };
        let (path, _) = setup("podman-platforms");
        let index = Index::load(&path).unwrap();
        let p = preview_cleanup(&disk_with("db"), &index, &BTreeMap::new()).unwrap();
        assert_eq!(p.remove.iter().map(|(id, _, _)| id.as_str()).collect::<Vec<_>>(), [left.as_str()], "only what no list holds");
        let kept = |name: &str| p.retained.iter().find(|(n, _)| n == name).map(|(_, why)| why.clone()).unwrap_or_default();
        assert_eq!(kept("shop:1"), "in use by its platforms");
        assert_eq!((kept(&x64[..12]), kept(&arm[..12])), ("in use by shop:1 (several platforms)".into(), "in use by shop:1 (several platforms)".into()));
        // A part no row is known as: any nameless image may be it, so none is offered.
        let p = preview_cleanup(&disk_with("other"), &index, &BTreeMap::new()).unwrap();
        assert!(p.remove.is_empty(), "{:?}", p.remove);
    }

    #[test]
    fn engine_off_means_no_disk_and_no_podman_call() {
        let called = std::sync::Arc::new(AtomicU64::new(0));
        let runner = |count: std::sync::Arc<AtomicU64>| -> Podman {
            Box::new(move |_: &[&str]| {
                count.fetch_add(1, Ordering::SeqCst);
                Ok(b"[]".to_vec())
            })
        };
        let disk_of = |engine: Option<std::sync::Arc<dyn crate::sandbox::vm::Engine>>| {
            production_disk_from(engine, runner(called.clone()), "vm-1".into(), true, Box::new(|| (None, None)), None)
        };
        assert!(disk_of(None).is_none(), "no VM on this PC");
        let asleep = std::sync::Arc::new(crate::sandbox::vm::FakeEngine::sleeping());
        let engine: std::sync::Arc<dyn crate::sandbox::vm::Engine> = asleep.clone();
        assert!(disk_of(Some(engine)).is_none());
        assert_eq!(asleep.starts(), 0, "never started for cleanup");
        assert_eq!(called.load(Ordering::SeqCst), 0);
        let engine: std::sync::Arc<dyn crate::sandbox::vm::Engine> = std::sync::Arc::new(crate::sandbox::vm::FakeEngine::ready());
        let ready = disk_of(Some(engine)).unwrap();
        assert_eq!((ready.engine_id(), ready.state(), ready.ducky_machine()), ("vm-1".to_string(), EngineState::Ready, true));
        assert_eq!(called.load(Ordering::SeqCst), 0, "building it runs nothing");
    }

    #[test]
    fn the_machine_disk_size_is_unknown_until_a_disk_file_is_found() {
        let root = tmp("machine-disk").with_file_name("machine");
        assert_eq!(disk_files_bytes(&root, &["vhdx"], &[]), None, "no folder");
        std::fs::create_dir_all(root.join("wsl").join("dist")).unwrap();
        std::fs::write(root.join("wsl").join("notes.txt"), b"x").unwrap();
        assert_eq!(disk_files_bytes(&root, &["vhdx"], &[]), None, "no disk file");
        std::fs::write(root.join("wsl").join("dist").join("ext4.vhdx"), vec![7u8; 4096]).unwrap();
        std::fs::write(root.join("disk"), vec![7u8; 4096]).unwrap();
        assert!(disk_files_bytes(&root, &["vhdx"], &[]).unwrap() >= 4096);
        assert!(disk_files_bytes(&root, &["vhdx"], crate::sandbox::vm_disk::LIMA_DISKS).unwrap() >= 8192);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ducky-storage-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("sizes.json")
    }

    #[test]
    fn shared_layers_count_once() {
        let m = measure(&[vec![("base".into(), 100), ("web".into(), 10)], vec![("base".into(), 100), ("api".into(), 5)]], 1.0);
        assert_eq!(m.unique_bytes(), 115);
    }

    #[test]
    fn unknown_until_measured_then_last_value_and_time() {
        let path = tmp("unknown");
        let f = fields(&path, "chat-a", 0);
        assert!(f["images_mb"].is_null() && f["images_measured_at"].is_null());
        assert_eq!(f["size_warning"], false);
        record(&path, "chat-a", &measure(&[vec![("l".into(), 2 * 1_048_576)]], 42.0)).unwrap();
        let f = fields(&path, "chat-a", 0);
        assert_eq!(f["images_mb"], 2.0);
        assert_eq!(f["images_measured_at"], 42.0);
        assert!(fields(&path, "chat-b", 0)["images_mb"].is_null(), "chats stay apart");
        forget(&path, "chat-a").unwrap();
        assert!(fields(&path, "chat-a", 0)["images_mb"].is_null());
    }

    #[test]
    fn images_count_toward_the_size_warning() {
        let path = tmp("warn");
        let half = SIZE_WARN_BYTES / 2 + 1;
        record(&path, "chat-a", &measure(&[vec![("big".into(), half)], vec![("big".into(), half)]], 1.0)).unwrap();
        assert_eq!(fields(&path, "chat-a", 0)["size_warning"], false, "a shared layer is not counted twice");
        assert_eq!(fields(&path, "chat-a", half)["size_warning"], true);
    }

    #[test]
    fn volume_sizes_come_from_the_volumes_table_and_an_unreadable_row_stays_unmeasured() {
        let table = "Images space usage:\n\n\
            REPOSITORY                  TAG   IMAGE ID  CREATED     SIZE   SHARED SIZE  UNIQUE SIZE  CONTAINERS\n\
            docker.io/library/postgres  16    abc123    2 days ago  450MB  0B           450MB        1\n\n\
            Containers space usage:\n\n\
            CONTAINER ID  IMAGE  COMMAND  LOCAL VOLUMES  SIZE  CREATED  STATUS  NAMES\n\n\
            Local Volumes space usage:\n\n\
            VOLUME NAME                   LINKS  SIZE\n\
            ducky-vol-chat-1.shop.db      1      1.5GB\n\
            ducky-vol-chat-1.shop.cache   0      12.29kB\n\
            ducky-vol-chat-1.blog.data    0      0B\n\
            ducky-vol-chat-1.odd.data     0      lots\n";
        let sizes = volume_sizes(table);
        assert_eq!(sizes.get("ducky-vol-chat-1.shop.db"), Some(&1_500_000_000));
        assert_eq!(sizes.get("ducky-vol-chat-1.shop.cache"), Some(&12_290));
        assert_eq!(sizes.get("ducky-vol-chat-1.blog.data"), Some(&0), "a measured empty volume is 0");
        assert_eq!(sizes.get("ducky-vol-chat-1.odd.data"), None, "an unreadable size stays unmeasured");
        assert!(!sizes.contains_key("docker.io/library/postgres"), "image rows are not volumes");
        assert!(volume_sizes("Error: the machine is not running").is_empty());
        assert!(volume_sizes("Local Volumes space usage:\n\nVOLUME NAME  LINKS  SIZE\n").is_empty());
    }

    #[test]
    fn measured_sizes_reach_the_volume_index_and_a_failed_read_keeps_the_last() {
        use crate::sandbox::volumes::{Kind, Volumes};
        let vols = Volumes::in_memory();
        let engine = vols.declare("chat-1", "shop", Kind::Volume, &serde_json::json!({"db": null}), 1).unwrap()["db"].clone();
        let asked = Mutex::new(Vec::new());
        let changed = record_volume_sizes(
            &|args: &[&str]| -> Result<Vec<u8>, String> {
                asked.lock().unwrap().push(args.join(" "));
                Ok(format!("Local Volumes space usage:\n\nVOLUME NAME  LINKS  SIZE\n{engine}  1  2MB\n").into_bytes())
            },
            &vols,
        );
        assert_eq!(changed, Ok(1));
        assert_eq!(vols.access("chat-1", "shop", "db").unwrap().size, Some(2_000_000));
        assert_eq!(*asked.lock().unwrap(), ["system df -v"], "one read, nothing changed in the engine");
        assert!(record_volume_sizes(&|_: &[&str]| -> Result<Vec<u8>, String> { Err("the machine is not running".to_string()) }, &vols).is_err());
        assert_eq!(vols.access("chat-1", "shop", "db").unwrap().size, Some(2_000_000), "a failed read keeps the last size");
    }

    #[test]
    fn a_damaged_file_reads_as_unknown() {
        let path = tmp("damaged");
        std::fs::write(&path, "{nope").unwrap();
        assert!(fields(&path, "chat-a", 0)["images_mb"].is_null());
        record(&path, "chat-a", &measure(&[], 3.0)).unwrap();
        assert_eq!(fields(&path, "chat-a", 0)["images_mb"], 0.0);
    }
}
