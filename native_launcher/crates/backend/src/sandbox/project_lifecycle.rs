//! Clear, down, prune, engine removal and migration over a project's retained data
//! (storage-link). Clearing a chat never erases saved project data implicitly.
//!
//! - Every engine removal is an [`Operations`] `Delete` job keyed by the caller's request id:
//!   a retry after a lost reply returns the first jobs, and a delete a backend exit cut short
//!   is never replayed (a new request id deletes again).
//! - Named volumes are never removed here. `clear` moves them to the owner's retained list
//!   before anything is removed, `down` keeps them attached, `prune` refuses a project that
//!   holds any, and engine removal and migration need a verified backup kept outside the
//!   engine's folders. Permanent deletion stays `Volumes::request_delete` / `confirm_delete`
//!   (a local person only); nothing here calls it.
//! - Only the inventory kinds a change touched are invalidated. Another chat's things are
//!   skipped without being named; anything still referenced elsewhere is kept.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use serde_json::{json, Value};

use super::backup::{self, Cutover, Limits, VolumeIo};
use super::cleanup::Holds;
use super::operations::{Action, Job, JobState, Operations, Request};
use super::vm::{OperationKey, ResourceRef};
use super::volumes::{Volume, Volumes};

/// Removal order: users before what they use. Kinds after `Image` hold data and are kept.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind {
    Service,
    Stack,
    Network,
    Image,
    Volume,
    Claim,
    Cluster,
}

impl Kind {
    /// The inventory kind (`inventory::KINDS`) a change to this invalidates.
    pub fn word(self) -> &'static str {
        match self {
            Kind::Service => "service",
            Kind::Stack => "stack",
            Kind::Network => "network",
            Kind::Image => "image",
            Kind::Volume | Kind::Claim => "volume",
            Kind::Cluster => "cluster",
        }
    }
    pub fn disposable(self) -> bool {
        self <= Kind::Image
    }
}

/// One engine thing as the inventory lists it.
#[derive(Clone, Debug)]
pub struct Thing {
    pub kind: Kind,
    pub project: String,
    pub res: ResourceRef,
    /// Something outside this change still uses it (an image another project runs).
    pub referenced: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Report {
    pub removed: Vec<String>,
    /// (name, why) left in place on purpose.
    pub kept: Vec<(String, String)>,
    pub failed: Vec<(String, String)>,
    /// Interrupted or uncertain after a backend exit: refresh, or a new request deletes again.
    pub unsure: Vec<(String, String)>,
    /// Still being removed under this request (a retry while the first is at work).
    pub running: Vec<String>,
    /// `Volumes::clear`'s answer: bind mounts that went, named volumes retained.
    pub volumes: Value,
}

impl Report {
    pub fn to_json(&self) -> Value {
        let pairs = |v: &[(String, String)], k: &str| v.iter().map(|(n, d)| json!({"name": n, k: d})).collect::<Vec<_>>();
        json!({"removed": self.removed, "kept": pairs(&self.kept, "why"), "failed": pairs(&self.failed, "error"),
               "unsure": pairs(&self.unsure, "detail"), "running": self.running, "volumes": self.volumes})
    }

    fn file(&mut self, name: String, job: Job) {
        match job.state {
            JobState::Succeeded => self.removed.push(name),
            JobState::Failed(e) => self.failed.push((name, e)),
            JobState::Cancelled => self.failed.push((name, "cancelled".into())),
            JobState::Queued | JobState::Running => self.running.push(name),
            JobState::Interrupted => self.unsure.push((name, "interrupted; refresh, or clear again".into())),
            JobState::Uncertain(d) => self.unsure.push((name, d)),
        }
    }
}

pub struct Lifecycle<'a> {
    pub ops: &'a Operations,
    pub volumes: &'a Volumes,
    /// `Inventory::invalidate` for one kind.
    pub invalidate: &'a dyn Fn(&str),
}

impl Lifecycle<'_> {
    /// Explicit clear of `chat` (or the chat was deleted). Its named volumes go to the
    /// retained list first; then its services, stacks, networks and images are removed.
    pub fn clear(&self, request: &str, chat: &str, things: &[Thing], now: u64) -> Result<Report, String> {
        let volumes = self.volumes.clear(chat, now)?;
        let mut out = Report { volumes, ..Report::default() };
        self.remove("clear", request, chat, things, |_| true, &mut out);
        Ok(out)
    }

    /// `down`: the project's services and stacks go; volumes stay attached, networks and
    /// images stay for the next `up`.
    pub fn down(&self, request: &str, chat: &str, project: &str, things: &[Thing], now: u64) -> Result<Report, String> {
        self.volumes.down(chat, project, now)?;
        let mut out = Report::default();
        self.remove("down", request, chat, things, |t| t.project == project && !matches!(t.kind, Kind::Network | Kind::Image), &mut out);
        Ok(out)
    }

    /// Automatic pruning of one project: only when it holds no data, mounts or live jobs.
    pub fn prune(&self, request: &str, chat: &str, project: &str, things: &[Thing], holds: &Holds) -> Result<Report, String> {
        if !self.volumes.prunable(chat, project) {
            return Err(format!("{project} holds named volumes; automatic pruning leaves it alone"));
        }
        if things.iter().any(|t| t.res.owner.chat == chat && t.project == project && !t.kind.disposable()) {
            return Err(format!("{project} holds claims or a cluster; automatic pruning leaves it alone"));
        }
        let live = self.ops.list(chat).iter().any(|j| matches!(j.state, JobState::Queued | JobState::Running));
        if holds.saved || holds.mounts || holds.live_jobs || live {
            return Err(format!("{project} is saved, mounted or busy; automatic pruning leaves it alone"));
        }
        let mut out = Report::default();
        self.remove("prune", request, chat, things, |t| t.project == project, &mut out);
        Ok(out)
    }

    fn remove(&self, verb: &str, request: &str, chat: &str, things: &[Thing], pick: impl Fn(&Thing) -> bool, out: &mut Report) {
        let mut todo = Vec::new();
        for t in things.iter().filter(|t| t.res.owner.chat == chat && pick(t)) {
            if !t.kind.disposable() {
                out.kept.push((t.res.name.clone(), format!("{} keeps project data", t.kind.word())));
            } else if t.referenced {
                out.kept.push((t.res.name.clone(), "still used by something else".into()));
            } else {
                todo.push(t);
            }
        }
        todo.sort_by_key(|t| t.kind);
        let mut touched = BTreeSet::new();
        for t in todo {
            let r = &t.res;
            let req = Request {
                key: OperationKey(format!("{verb}/{request}/{}/{}@{}", r.owner.sandbox, r.name, r.generation.0)),
                owner: r.owner.clone(),
                resource: r.name.clone(),
                generation: r.generation,
                action: Action::Delete,
                heavy: false,
                temps: Vec::new(),
            };
            touched.insert(t.kind.word());
            match self.ops.start(req) {
                Ok(job) => out.file(r.name.clone(), job),
                Err(e) => out.failed.push((r.name.clone(), e.to_string())),
            }
        }
        for kind in touched {
            (self.invalidate)(kind);
        }
    }
}

// ---------------------------------------------------------------- engine removal and migration

/// Where backups are read: the engine side and the folders that go with the engine.
pub struct Store<'s> {
    pub io: &'s dyn VolumeIo,
    /// The VM and engine folders: a backup inside them is removed with the engine.
    pub engine_dirs: &'s [PathBuf],
    pub limits: Limits,
}

impl Store<'_> {
    fn separate(&self, manifest: &Path) -> Result<(), String> {
        match self.engine_dirs.iter().find(|d| inside(manifest, d)) {
            Some(d) => Err(format!("the backup is inside {}; keep it in a separate store before switching engines", d.display())),
            None => Ok(()),
        }
    }
}

fn inside(child: &Path, root: &Path) -> bool {
    let canon = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    child.starts_with(root) || canon(child).starts_with(canon(root))
}

/// An engine removal or rebuild may go ahead only when every named volume has a backup
/// that verifies and is kept outside the engine's folders.
pub fn engine_removal(store: &Store, volumes: &[Volume], manifests: &[PathBuf]) -> Result<(), String> {
    let resolved: BTreeSet<String> = manifests
        .iter()
        .filter(|m| store.separate(m).is_ok())
        .filter_map(|m| backup::verify(m, &store.limits).ok())
        .map(|b| b.manifest.source.engine)
        .collect();
    let held: Vec<String> = volumes.iter().map(|v| v.engine.clone()).collect();
    backup::guard_engine_removal(&held, &resolved)
}

/// One service moving to a restored copy of its volume on the new engine.
pub struct Switch<'w> {
    pub chat: &'w str,
    pub project: &'w str,
    pub service: &'w str,
    pub new_engine: &'w str,
    pub service_stopped: bool,
}

/// Restore `manifest` into a new volume (verified by read-back), then point the stopped
/// service at it. The source volume and the backup are never written; any failure leaves the
/// service on its original volume and removes the new copy so no orphan stays behind.
pub fn migrate(store: &Store, manifest: &Path, sw: &Switch, mappings: &mut BTreeMap<String, String>, apply: impl FnOnce(&str) -> Result<(), String>, cancel: &AtomicBool) -> Result<Cutover, String> {
    store.separate(manifest)?;
    let restored = backup::restore_copy(store.io, manifest, sw.chat, sw.project, sw.new_engine, &store.limits, cancel)?;
    backup::cut_over(mappings, sw.service, &restored, sw.service_stopped, apply).map_err(|e| match store.io.remove(&restored.engine) {
        Ok(()) => format!("{e} (the restored copy was removed)"),
        Err(r) => format!("{e}; removing the restored copy {} also failed, remove it before using it: {r}", restored.engine),
    })
}

/// Back to the original volume after a migration.
pub fn rollback(mappings: &mut BTreeMap<String, String>, cut: &Cutover, apply: impl FnOnce(&str) -> Result<(), String>) -> Result<(), String> {
    backup::undo(mappings, cut, apply)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::backup::{Consistency, Source};
    use crate::sandbox::operations::{Journal, MemJournal};
    use crate::sandbox::vm::{
        Capacity, Commands, EngineState, Generation, Health, Installer, InventorySnapshot, OwnerKey, Recovery, Services, Storage, VmError,
        VmResult,
    };
    use crate::sandbox::volumes::{engine_name, Kind as VolKind, State, VolumeKey};
    use std::cell::{Cell, RefCell};
    use std::collections::HashSet;
    use std::io::{Read, Write};
    use std::sync::{Arc, Mutex};

    const ORDER: &[u8] = b"order 42: two lamps";

    // --- the engine behind Operations ----------------------------------------------------

    #[derive(Default)]
    struct Eng {
        resources: Mutex<Vec<ResourceRef>>,
        /// Every delete the engine was asked for, refused or not.
        calls: Mutex<Vec<String>>,
        refuse: Mutex<HashSet<String>>,
    }

    impl Eng {
        fn names(&self) -> Vec<String> {
            self.resources.lock().unwrap().iter().map(|r| r.name.clone()).collect()
        }
        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl Commands for Eng {}
    impl Capacity for Eng {}
    impl Services for Eng {}
    impl Recovery for Eng {}
    impl Installer for Eng {}
    impl Health for Eng {
        fn state(&self) -> EngineState {
            EngineState::Ready
        }
    }
    impl Storage for Eng {
        fn inventory(&self) -> VmResult<InventorySnapshot> {
            Ok(InventorySnapshot { state: EngineState::Ready, resources: self.resources.lock().unwrap().clone() })
        }
        fn delete(&self, _: &OperationKey, owner: &OwnerKey, name: &str, expected: Generation) -> VmResult<()> {
            self.calls.lock().unwrap().push(name.into());
            if self.refuse.lock().unwrap().contains(name) {
                return Err(VmError::Unavailable { op: "delete" });
            }
            let mut rs = self.resources.lock().unwrap();
            let i = rs.iter().position(|r| &r.owner == owner && r.name == name).ok_or(VmError::NotFound { name: name.into() })?;
            if rs[i].generation != expected {
                return Err(VmError::RevisionConflict { expected, actual: rs[i].generation });
            }
            rs.remove(i);
            Ok(())
        }
    }

    fn me() -> OwnerKey {
        OwnerKey::new("chat-1", "box-1")
    }

    fn thing(owner: OwnerKey, kind: Kind, name: &str) -> Thing {
        Thing { kind, project: "shop".into(), res: ResourceRef { owner, name: name.into(), generation: Generation(1) }, referenced: false }
    }

    /// The shop project: an app, its stack, network and image, the database volume, and a
    /// foreign sentinel another chat owns under the same names' neighbourhood.
    fn shop() -> Vec<Thing> {
        vec![
            thing(me(), Kind::Image, "shop-img"),
            thing(me(), Kind::Network, "shop-net"),
            thing(me(), Kind::Service, "shop-web"),
            thing(me(), Kind::Stack, "shop"),
            thing(me(), Kind::Volume, &db()),
            thing(OwnerKey::new("chat-10", "box-1"), Kind::Service, "sentinel"),
        ]
    }

    fn db() -> String {
        engine_name(&VolumeKey { chat: "chat-1".into(), project: "shop".into(), name: "db".into() })
    }

    fn engine_for(things: &[Thing]) -> Arc<Eng> {
        let e = Eng::default();
        *e.resources.lock().unwrap() = things.iter().map(|t| t.res.clone()).collect();
        Arc::new(e)
    }

    fn declared() -> Volumes {
        let v = Volumes::in_memory();
        v.declare("chat-1", "shop", VolKind::Volume, &json!({"db": null}), 1).unwrap();
        v.mount("chat-1", "shop", "db", "shop-web", "shop", 1).unwrap();
        v
    }

    fn noop(_: &str) {}

    // --- clear, down, prune ------------------------------------------------------------

    #[test]
    fn clear_keeps_order_42_and_removes_only_the_chats_disposables_in_order() {
        let things = shop();
        let eng = engine_for(&things);
        let ops = Operations::open(eng.clone(), Arc::new(MemJournal::default()), 2);
        let vols = declared();
        let hit = RefCell::new(Vec::new());
        let inv = |k: &str| hit.borrow_mut().push(k.to_string());
        let life = Lifecycle { ops: &ops, volumes: &vols, invalidate: &inv };

        let out = life.clear("r1", "chat-1", &things, 2).unwrap();
        assert_eq!(eng.calls(), ["shop-web", "shop", "shop-net", "shop-img"], "users before what they use");
        assert_eq!(out.removed.len(), 4);
        assert_eq!(eng.names(), [db(), "sentinel".to_string()], "the database volume and the foreign sentinel stay");
        assert_eq!(out.kept, [(db(), "volume keeps project data".to_string())]);
        assert!(!out.to_json().to_string().contains("sentinel"), "another chat's things are never named");
        let v = vols.access("chat-1", "shop", "db").unwrap();
        assert_eq!((v.state, v.mounts.len()), (State::Retained, 0));
        assert_eq!(out.volumes["retained_volumes"], json!([db()]));
        assert_eq!(*hit.borrow(), ["image", "network", "service", "stack"], "only the kinds it touched");
    }

    #[test]
    fn a_foreign_sentinel_and_a_referenced_image_are_never_touched() {
        let mut things = shop();
        things[0].referenced = true;
        let sentinel = OwnerKey::new("chat-1x", "box-1");
        things.push(thing(sentinel.clone(), Kind::Image, "shop-img"));
        let eng = engine_for(&things);
        let ops = Operations::open(eng.clone(), Arc::new(MemJournal::default()), 2);
        let vols = declared();
        let out = Lifecycle { ops: &ops, volumes: &vols, invalidate: &noop }.clear("r1", "chat-1", &things, 2).unwrap();
        assert!(!eng.calls().contains(&"sentinel".to_string()));
        assert!(eng.resources.lock().unwrap().iter().any(|r| r.owner == sentinel && r.name == "shop-img"), "same name, other owner: kept");
        assert!(out.kept.contains(&("shop-img".into(), "still used by something else".into())));
        assert!(vols.list("chat-1x").is_empty());
    }

    #[test]
    fn an_interrupted_clear_is_never_replayed_and_a_new_request_finishes_it() {
        let things = shop();
        let eng = engine_for(&things);
        eng.refuse.lock().unwrap().insert("shop-net".into());
        let first = Arc::new(MemJournal::default());
        let vols = declared();
        {
            let ops = Operations::open(eng.clone(), first.clone(), 2);
            Lifecycle { ops: &ops, volumes: &vols, invalidate: &noop }.clear("r1", "chat-1", &things, 2).unwrap();
        }
        // The backend exits right after journaling the network delete as running.
        let lines = first.lines();
        let cut = lines.iter().position(|l| l.contains("shop-net") && l.contains("\"running\"")).unwrap();
        let after_exit = Arc::new(MemJournal::default());
        for l in &lines[..=cut] {
            after_exit.append(l).unwrap();
        }
        let ops = Operations::open(eng.clone(), after_exit, 2);
        let life = Lifecycle { ops: &ops, volumes: &vols, invalidate: &noop };
        let calls = eng.calls().len();

        let left: Vec<Thing> = things.iter().filter(|t| eng.names().contains(&t.res.name)).cloned().collect();
        let retry = life.clear("r1", "chat-1", &left, 3).unwrap();
        assert_eq!(eng.calls().len(), calls, "the same request never deletes again");
        assert_eq!(retry.unsure.iter().map(|u| u.0.as_str()).collect::<Vec<_>>(), ["shop-net"]);

        eng.refuse.lock().unwrap().clear();
        let again = life.clear("r2", "chat-1", &left, 4).unwrap();
        assert!(again.removed.contains(&"shop-net".to_string()));
        assert_eq!(eng.names(), [db(), "sentinel".to_string()], "order 42's volume is still there");
        assert_eq!(vols.access("chat-1", "shop", "db").unwrap().state, State::Retained);
    }

    #[test]
    fn a_lost_reply_retry_returns_the_first_removals() {
        let things = shop();
        let eng = engine_for(&things);
        let ops = Operations::open(eng.clone(), Arc::new(MemJournal::default()), 2);
        let vols = declared();
        let life = Lifecycle { ops: &ops, volumes: &vols, invalidate: &noop };
        let a = life.clear("r1", "chat-1", &things, 2).unwrap();
        let b = life.clear("r1", "chat-1", &things, 3).unwrap();
        assert_eq!(a.removed, b.removed);
        assert_eq!(eng.calls().len(), 4);
    }

    #[test]
    fn down_keeps_volumes_attached_and_the_image_for_the_next_up() {
        let things = shop();
        let eng = engine_for(&things);
        let ops = Operations::open(eng.clone(), Arc::new(MemJournal::default()), 2);
        let vols = declared();
        let out = Lifecycle { ops: &ops, volumes: &vols, invalidate: &noop }.down("d1", "chat-1", "shop", &things, 2).unwrap();
        assert_eq!(out.removed, ["shop-web", "shop"]);
        assert!(eng.names().contains(&"shop-img".to_string()) && eng.names().contains(&db()));
        let v = vols.access("chat-1", "shop", "db").unwrap();
        assert_eq!((v.state, v.mounts.len()), (State::Attached, 0));
    }

    #[test]
    fn prune_refuses_a_project_with_named_volumes() {
        let things = shop();
        let eng = engine_for(&things);
        let ops = Operations::open(eng.clone(), Arc::new(MemJournal::default()), 2);
        let vols = declared();
        let err = Lifecycle { ops: &ops, volumes: &vols, invalidate: &noop }.prune("p1", "chat-1", "shop", &things, &Holds::default()).unwrap_err();
        assert!(err.contains("named volumes"), "{err}");
        assert!(eng.calls().is_empty());
    }

    // --- backups, engine removal and migration ----------------------------------------

    #[derive(Clone, Copy, PartialEq)]
    enum Import {
        Ok,
        /// Keeps half the data and exits 125, as Podman does with a truncated archive.
        Truncated125,
    }

    struct Io {
        vols: RefCell<BTreeMap<String, Vec<u8>>>,
        import: Cell<Import>,
    }

    impl VolumeIo for Io {
        fn writers(&self, _: &str) -> Result<Vec<String>, String> {
            Ok(Vec::new())
        }
        fn exists(&self, engine: &str) -> Result<bool, String> {
            Ok(self.vols.borrow().contains_key(engine))
        }
        fn export(&self, engine: &str, out: &mut dyn Write) -> Result<(), String> {
            let data = self.vols.borrow().get(engine).cloned().ok_or("no such volume")?;
            out.write_all(&data).map_err(|e| e.to_string())
        }
        fn create(&self, engine: &str) -> Result<(), String> {
            self.vols.borrow_mut().insert(engine.into(), Vec::new());
            Ok(())
        }
        fn import(&self, engine: &str, input: &mut dyn Read) -> Result<(), String> {
            let mut data = Vec::new();
            input.read_to_end(&mut data).map_err(|e| e.to_string())?;
            if self.import.get() == Import::Truncated125 {
                self.vols.borrow_mut().insert(engine.into(), data[..data.len() / 2].to_vec());
                return Err("exit status 125: unexpected EOF".into());
            }
            self.vols.borrow_mut().insert(engine.into(), data);
            Ok(())
        }
        fn remove(&self, engine: &str) -> Result<(), String> {
            self.vols.borrow_mut().remove(engine);
            Ok(())
        }
    }

    fn header(name: &str, typeflag: u8, size: u64, mode: u32) -> [u8; 512] {
        let octal = |out: &mut [u8], v: u64| {
            let s = format!("{:0width$o}\0", v, width = out.len() - 1);
            out.copy_from_slice(s.as_bytes());
        };
        let mut h = [0u8; 512];
        h[..name.len()].copy_from_slice(name.as_bytes());
        octal(&mut h[100..108], u64::from(mode));
        octal(&mut h[108..116], 0);
        octal(&mut h[116..124], 0);
        octal(&mut h[124..136], size);
        octal(&mut h[136..148], 0);
        h[156] = typeflag;
        h[257..263].copy_from_slice(b"ustar\0");
        h[263..265].copy_from_slice(b"00");
        h[148..156].copy_from_slice(b"        ");
        let sum: u64 = h.iter().map(|b| u64::from(*b)).sum();
        h[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
        h
    }

    /// The database volume as Podman exports it: `data/orders.db` holding order 42.
    fn orders_tar() -> Vec<u8> {
        let mut t = Vec::new();
        t.extend_from_slice(&header("./", b'5', 0, 0o755));
        t.extend_from_slice(&header("data/", b'5', 0, 0o700));
        t.extend_from_slice(&header("data/orders.db", b'0', ORDER.len() as u64, 0o640));
        t.extend_from_slice(ORDER);
        t.extend(vec![0u8; 512 - ORDER.len() % 512]);
        t.extend(vec![0u8; 1024]);
        t
    }

    struct Dir(PathBuf);

    impl Dir {
        fn new(tag: &str) -> Dir {
            let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
            let d = std::env::temp_dir().join(format!("ducky-lifecycle-{tag}-{}-{nanos}", std::process::id()));
            std::fs::create_dir_all(&d).unwrap();
            Dir(d)
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn io() -> Io {
        Io { vols: RefCell::new(BTreeMap::from([(db(), orders_tar())])), import: Cell::new(Import::Ok) }
    }

    fn back_up(io: &Io, into: &Path) -> PathBuf {
        let src = Source { chat: "chat-1".into(), project: "shop".into(), name: "db".into(), engine: db() };
        let pf = backup::preflight(io, &src, 4096, u64::MAX, into, &[], Consistency::WritersStopped).unwrap();
        backup::export_volume(io, &pf, "b1", 1, &Limits::default(), &mut |_| {}, &AtomicBool::new(false)).unwrap().manifest_path
    }

    fn switch() -> Switch<'static> {
        Switch { chat: "chat-1", project: "shop", service: "shop-web", new_engine: "ducky-vol-new.shop.db", service_stopped: true }
    }

    fn mapped() -> BTreeMap<String, String> {
        BTreeMap::from([("shop-web".to_string(), db())])
    }

    #[test]
    fn a_truncated_restore_leaves_the_original_and_the_mapping() {
        let (dir, io) = (Dir::new("trunc"), io());
        let manifest = back_up(&io, &dir.0);
        io.import.set(Import::Truncated125);
        let store = Store { io: &io, engine_dirs: &[], limits: Limits::default() };
        let mut map = mapped();
        let err = migrate(&store, &manifest, &switch(), &mut map, |_| Ok(()), &AtomicBool::new(false)).unwrap_err();
        assert!(err.contains("removed"), "{err}");
        assert_eq!(map, mapped());
        assert!(!io.vols.borrow().contains_key("ducky-vol-new.shop.db"), "no orphaned partial volume");
        assert_eq!(io.vols.borrow()[&db()], orders_tar(), "order 42 untouched");
    }

    #[test]
    fn a_failed_migration_keeps_order_42_and_the_original_available() {
        let (dir, io) = (Dir::new("fail"), io());
        let manifest = back_up(&io, &dir.0);
        let store = Store { io: &io, engine_dirs: &[], limits: Limits::default() };
        let mut map = mapped();
        let err = migrate(&store, &manifest, &switch(), &mut map, |_| Err("the new engine refused the mount".into()), &AtomicBool::new(false)).unwrap_err();
        assert!(err.contains("restored copy was removed"), "{err}");
        assert_eq!(map, mapped());
        assert_eq!(io.vols.borrow().keys().collect::<Vec<_>>(), [&db()]);
        assert!(backup::verify(&manifest, &Limits::default()).is_ok(), "the backup is still good");
    }

    #[test]
    fn rollback_returns_the_service_to_its_original_volume() {
        let (dir, io) = (Dir::new("rollback"), io());
        let manifest = back_up(&io, &dir.0);
        let store = Store { io: &io, engine_dirs: &[], limits: Limits::default() };
        let mut map = mapped();
        let cut = migrate(&store, &manifest, &switch(), &mut map, |_| Ok(()), &AtomicBool::new(false)).unwrap();
        assert_eq!(map["shop-web"], "ducky-vol-new.shop.db");
        let restored = io.vols.borrow()["ducky-vol-new.shop.db"].clone();
        assert!(restored.windows(ORDER.len()).any(|w| w == ORDER), "order 42 came across");
        rollback(&mut map, &cut, |_| Ok(())).unwrap();
        assert_eq!(map, mapped());
        assert_eq!(io.vols.borrow()[&db()], orders_tar());
    }

    #[test]
    fn engine_removal_needs_a_verified_backup_outside_the_engine() {
        let (store_dir, engine_dir, io) = (Dir::new("store"), Dir::new("engine"), io());
        let vols = declared();
        let held = vols.list("chat-1");
        let engine_dirs = [engine_dir.0.clone()];
        let store = Store { io: &io, engine_dirs: &engine_dirs, limits: Limits::default() };

        assert!(engine_removal(&store, &held, &[]).is_err(), "no backup: refused");
        let inside = back_up(&io, &engine_dir.0);
        assert!(engine_removal(&store, &held, std::slice::from_ref(&inside)).is_err(), "a backup inside the engine goes with it");
        assert!(migrate(&store, &inside, &switch(), &mut mapped(), |_| Ok(()), &AtomicBool::new(false)).unwrap_err().contains("separate store"));

        let outside = back_up(&io, &store_dir.0);
        engine_removal(&store, &held, std::slice::from_ref(&outside)).unwrap();
        // A damaged backup no longer counts.
        let archive = outside.with_file_name("b1.tar");
        let mut bytes = std::fs::read(&archive).unwrap();
        bytes.truncate(bytes.len() / 2);
        std::fs::write(&archive, bytes).unwrap();
        assert!(engine_removal(&store, &held, &[outside]).is_err());
    }
}
