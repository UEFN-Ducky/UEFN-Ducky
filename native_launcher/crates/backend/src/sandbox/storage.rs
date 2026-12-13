//! What a chat's engine things take on disk (S7.3 point 4): the last measured size of
//! its images, with when it was measured, or unknown. Measured while the engine runs,
//! read without it: `status` and `open_sandbox` never wake an engine to show a size.
//! Layers shared by several images count once.
//!
//! S7.17: `inventory` splits what the engine holds into separate figures, `preview_cleanup`
//! picks only unreferenced Ducky-owned images, finished build cache and disposable
//! artifacts (every other item says why it stays), and `apply_cleanup` removes a preview's
//! items after rechecking each one, then reports what the store and the host freed.
//!
//! Disk work: call from `spawn_blocking`.
#![allow(clippy::disallowed_methods)]

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::paths::SIZE_WARN_BYTES;
use super::resources::{Index, Kind, State, INVENTORY_LIMIT};
use super::vm::{EngineState, VmResult};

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
        Inventory {
            usage,
            private_layers: sum(layers.values().filter(|(_, n)| *n == 1).map(|(b, _)| *b)),
            shared_layers: sum(layers.values().filter(|(_, n)| *n > 1).map(|(b, _)| *b)),
            build_cache: by(Piece::BuildCache),
            artifacts: by(Piece::Artifact),
            volumes: by(Piece::Volume),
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
            usage: Usage { allocation: n("machine_allocation"), host: n("host_usage"), store: n("store_usage") },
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
    if let Some(why) = protect.get(&item.id).or_else(|| protect.get(&item.name)) {
        return Some(why.clone());
    }
    if !item.users.is_empty() {
        return Some(format!("in use by {}", item.users.join(", ")));
    }
    match item.piece {
        Piece::Image => {
            let Some(rec) = index.get(&item.name) else { return Some("not made by Ducky".into()) };
            let ours = rec.owner.instance == index.instance
                && rec.owner.engine == engine
                && rec.kind == Kind::Image
                && item.token.as_deref() == Some(rec.token.as_str());
            if !ours {
                return Some("not made by Ducky".into());
            }
            if rec.state != State::Ready || rec.id.as_deref() != Some(item.id.as_str()) {
                return Some("ownership uncertain".into());
            }
            let users: Vec<&str> = index
                .records
                .iter()
                .filter(|r| r.state != State::Missing && r.refs.iter().any(|n| *n == rec.name))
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
        let why = if complete { retain_reason(item, index, &engine, disk.ducky_machine(), protect) } else { Some("inventory incomplete".into()) };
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
    let mut h = Sha256::new();
    h.update(engine.as_bytes());
    for (id, _, fp) in &remove {
        h.update(id.as_bytes());
        h.update(fp.as_bytes());
    }
    h.update(SEQ.fetch_add(1, Ordering::Relaxed).to_le_bytes());
    let id = h.finalize().iter().take(12).map(|b| format!("{b:02x}")).collect();
    let preview = Preview { id, engine, expires: now() + PREVIEW_TTL, remove, retained, reclaim };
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
        if let Some(why) = retain_reason(item, index, &preview.engine, disk.ducky_machine(), protect) {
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
            Usage { allocation: Some(64_000), host: self.host, store: layers.zip(rest).map(|(a, b)| a + b) }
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
        assert_eq!(p.retained.len(), 5);
        let why = |n: &str| p.retained.iter().find(|(x, _)| x == n).unwrap().1.clone();
        assert_eq!(why("ducky-vol-db"), "data volume");
        assert_eq!(why("db-backup"), "backup");
        assert_eq!(why("postgres:16"), "not made by Ducky");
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
    fn a_damaged_file_reads_as_unknown() {
        let path = tmp("damaged");
        std::fs::write(&path, "{nope").unwrap();
        assert!(fields(&path, "chat-a", 0)["images_mb"].is_null());
        record(&path, "chat-a", &measure(&[], 3.0)).unwrap();
        assert_eq!(fields(&path, "chat-a", 0)["images_mb"], 0.0);
    }
}
