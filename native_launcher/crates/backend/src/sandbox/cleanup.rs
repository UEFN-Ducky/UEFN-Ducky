//! Clearing one chat's engine things (S7.3): its containers, stacks, networks and images
//! live in the engine, outside the chat folder, and can outlive a crash.
//!
//! Only records in the resource index (S6.17) whose full owner equals the caller's
//! (install, engine, chat, project, generation) are touched, each removed by id after
//! `resources::remove` rechecks it under the project lock. Named volumes, kube objects
//! (persistent claims) and clusters are kept (S7.15); foreign or shared images are never
//! records, so never touched. A sleeping or missing engine is never started: the removal
//! waits as a pending record (app data, outside the chat) and is rechecked when the engine
//! is already Ready. Stopping the chat's programs and terminals stays with `sandbox::clear`,
//! which calls this after them.
//!
//! Disk work: call from `spawn_blocking`.
#![allow(clippy::disallowed_methods)]

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

use super::resources::{self, Index, Kind, Owner, State, Store};
use super::vm::EngineState;

pub const VERSION: u64 = 1;

/// Pending removals for engines that were not running at clear time.
pub fn pending_path() -> PathBuf {
    crate::app_data_dir().join("sandbox-cleanup.json")
}

fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or_default()
}

/// Kinds a clear removes, in removal order (users before what they use). Volumes,
/// kube objects and clusters hold data and are kept.
fn order(kind: Kind) -> Option<u8> {
    match kind {
        Kind::Box => Some(0),
        Kind::Compose => Some(1),
        Kind::Network => Some(2),
        Kind::Image => Some(3),
        Kind::Volume | Kind::Kube | Kind::Cluster => None,
    }
}

pub fn disposable(kind: Kind) -> bool {
    order(kind).is_some()
}

// ---------------------------------------------------------------- pending records

/// One removal waiting for its engine. Every field must still match the index, and the
/// project's generation must be unchanged, or it is dropped.
#[derive(Clone, Debug, PartialEq)]
pub struct Pending {
    pub owner: Owner,
    pub kind: Kind,
    pub name: String,
    pub token: String,
    pub id: String,
    pub at: f64,
}

impl Pending {
    fn to_json(&self) -> Value {
        let o = &self.owner;
        json!({"instance": o.instance, "engine": o.engine, "chat": o.chat, "project": o.project,
               "generation": o.generation, "kind": self.kind.as_str(), "name": self.name,
               "token": self.token, "id": self.id, "at": self.at})
    }
    fn from_json(v: &Value) -> Option<Self> {
        let s = |k: &str| v.get(k).and_then(Value::as_str).map(String::from);
        Some(Self {
            owner: Owner { instance: s("instance")?, engine: s("engine")?, chat: s("chat")?, project: s("project")?, generation: v.get("generation")?.as_u64()? },
            kind: Kind::parse(v.get("kind")?.as_str()?)?,
            name: s("name")?,
            token: s("token")?,
            id: s("id")?,
            at: v.get("at")?.as_f64()?,
        })
    }
}

// ponytail: one process lock for the pending file; clears are rare.
static FILE: Mutex<()> = Mutex::new(());

fn load(path: &Path) -> Result<Vec<Pending>, String> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("cleanup list unreadable: {e}")),
    };
    let v: Value = serde_json::from_str(&text).map_err(|e| format!("cleanup list damaged: {e}"))?;
    if v.get("version").and_then(Value::as_u64) != Some(VERSION) {
        return Err("cleanup list is from another Ducky version".into());
    }
    let rows = v.get("pending").and_then(Value::as_array).ok_or("cleanup list has no rows")?;
    rows.iter().map(Pending::from_json).collect::<Option<Vec<_>>>().ok_or_else(|| "cleanup list has a damaged row".into())
}

fn save(path: &Path, rows: &[Pending]) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    let body = json!({"version": VERSION, "pending": rows.iter().map(Pending::to_json).collect::<Vec<_>>()});
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(&body).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, path).map_err(|e| e.to_string())
}

fn locked() -> std::sync::MutexGuard<'static, ()> {
    FILE.lock().unwrap_or_else(|p| p.into_inner())
}

/// What is waiting for this chat (status shows it).
pub fn pending_for(path: &Path, chat: &str) -> Vec<Pending> {
    let _g = locked();
    load(path).unwrap_or_default().into_iter().filter(|p| p.owner.chat == chat).collect()
}

// ---------------------------------------------------------------- clear

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Outcome {
    /// Engine names removed now.
    pub removed: Vec<String>,
    /// (display name, why) for everything left in place on purpose.
    pub kept: Vec<(String, String)>,
    /// Engine names waiting for the engine to be running.
    pub pending: Vec<String>,
    /// (engine name, error): the engine refused or the recheck failed.
    pub failed: Vec<(String, String)>,
}

impl Outcome {
    /// `binds`: the bind mounts the clear takes away (S7.15's clear answer), shown as is.
    pub fn to_json(&self, binds: &Value) -> Value {
        json!({
            "removed": self.removed,
            "kept": self.kept.iter().map(|(n, why)| json!({"name": n, "why": why})).collect::<Vec<_>>(),
            "pending": self.pending,
            "failed": self.failed.iter().map(|(n, e)| json!({"name": n, "error": e})).collect::<Vec<_>>(),
            "binds": binds,
        })
    }
}

/// Explicit clear of `caller`'s exact project generation. Ready engine: each disposable
/// record is rechecked and removed by id. Otherwise nothing in the engine changes and
/// the removals wait in `pending`. Never starts the engine.
pub fn clear(index: &Path, pending: &Path, caller: &Owner, store: &dyn Store) -> Result<Outcome, String> {
    let ix = Index::load(index)?;
    let mut out = Outcome::default();
    let mut todo = Vec::new();
    for r in ix.records.iter().filter(|r| r.owner == *caller) {
        match order(r.kind) {
            None => out.kept.push((r.display.clone(), format!("{} keeps project data", r.kind.as_str()))),
            Some(_) if r.state == State::Intent || r.id.is_none() => {
                out.kept.push((r.display.clone(), "not confirmed by the engine yet".into()))
            }
            Some(_) if r.state == State::Missing => out.kept.push((r.display.clone(), "already gone from the engine".into())),
            Some(n) => todo.push((n, r.clone())),
        }
    }
    todo.sort_by_key(|(n, _)| *n);

    if store.state() != EngineState::Ready || store.engine_id() != caller.engine {
        let _g = locked();
        let mut rows = load(pending)?;
        for (_, r) in &todo {
            rows.retain(|p| p.name != r.name);
            rows.push(Pending { owner: r.owner.clone(), kind: r.kind, name: r.name.clone(), token: r.token.clone(), id: r.id.clone().unwrap_or_default(), at: now() });
            out.pending.push(r.name.clone());
        }
        save(pending, &rows)?;
        return Ok(out);
    }
    for (_, r) in todo {
        match resources::remove(index, caller, &r.name, store) {
            Ok(()) => out.removed.push(r.name),
            Err(e) => out.failed.push((r.name, e)),
        }
    }
    Ok(out)
}

/// Finish waiting removals for `store`'s engine, only if it is already Ready.
/// `generation(chat, project)` is the project's current generation (None: gone).
/// A row is dropped without touching the engine when its record is gone or changed,
/// the generation moved on, or something references it now. A failed engine call keeps
/// it for next time. Returns the engine names removed.
pub fn resume(index: &Path, pending: &Path, store: &dyn Store, generation: &dyn Fn(&str, &str) -> Option<u64>) -> Result<Vec<String>, String> {
    if store.state() != EngineState::Ready {
        return Ok(Vec::new());
    }
    let engine = store.engine_id();
    let _g = locked();
    let mut rows = load(pending)?;
    rows.sort_by_key(|p| order(p.kind).unwrap_or(u8::MAX));
    let mut keep = Vec::new();
    let mut removed = Vec::new();
    for p in rows {
        if p.owner.engine != engine {
            keep.push(p);
            continue;
        }
        let ix = Index::load(index)?;
        let same = ix.get(&p.name).is_some_and(|r| {
            r.owner == p.owner && r.token == p.token && r.id.as_deref() == Some(p.id.as_str()) && r.state == State::Ready
        });
        let current = generation(&p.owner.chat, &p.owner.project) == Some(p.owner.generation);
        if !same || !current || !disposable(p.kind) || ix.check(&p.owner, &p.name, store).is_err() {
            continue; // cancelled: stale name, new generation or a new reference
        }
        match resources::remove(index, &p.owner, &p.name, store) {
            Ok(()) => removed.push(p.name),
            Err(_) => keep.push(p),
        }
    }
    save(pending, &keep)?;
    Ok(removed)
}

// ---------------------------------------------------------------- automatic pruning

/// What a sandbox holds that automatic pruning must not touch.
#[derive(Clone, Debug, Default)]
pub struct Holds {
    /// The project was saved (S7.15 named volumes or a kept project).
    pub saved: bool,
    pub mounts: bool,
    pub live_jobs: bool,
}

/// Automatic pruning runs only with nothing held and every record certain. Explicit
/// clear does not use this. Err names why it is skipped.
pub fn auto_prunable(index: &Index, caller: &Owner, holds: &Holds) -> Result<(), String> {
    if holds.saved {
        return Err("the project has saved data".into());
    }
    if holds.mounts {
        return Err("a mount is in use".into());
    }
    if holds.live_jobs {
        return Err("a job is running".into());
    }
    let mine: Vec<_> = index.records.iter().filter(|r| r.owner.chat == caller.chat && r.owner.instance == caller.instance).collect();
    if mine.iter().any(|r| !disposable(r.kind)) {
        return Err("the chat keeps volumes, claims or a cluster".into());
    }
    if mine.iter().any(|r| r.state == State::Intent || r.owner != *caller) {
        return Err("an engine record is unconfirmed or from another generation".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::resources::{update, Record, Seen};
    use crate::sandbox::vm::VmResult;
    use std::cell::RefCell;
    use std::collections::BTreeMap;

    struct Fake {
        state: EngineState,
        items: RefCell<Vec<Seen>>,
        removes: RefCell<Vec<String>>,
        fail: RefCell<bool>,
    }

    impl Fake {
        fn new(state: EngineState) -> Self {
            Fake { state, items: RefCell::default(), removes: RefCell::default(), fail: RefCell::default() }
        }
        fn put(&self, id: &str, name: &str, kind: Kind, token: Option<&str>) {
            self.items.borrow_mut().push(Seen { id: id.into(), name: name.into(), kind, token: token.map(String::from), labels: BTreeMap::new() });
        }
    }

    impl Store for Fake {
        fn engine_id(&self) -> String {
            "vm-1".into()
        }
        fn state(&self) -> EngineState {
            self.state.clone()
        }
        fn list(&self, limit: usize) -> VmResult<Vec<Seen>> {
            Ok(self.items.borrow().iter().take(limit).cloned().collect())
        }
        fn remove(&self, id: &str) -> VmResult<()> {
            if *self.fail.borrow() {
                return Err(crate::sandbox::vm::contracts::VmError::Unavailable { op: "remove" });
            }
            self.removes.borrow_mut().push(id.into());
            self.items.borrow_mut().retain(|s| s.id != id);
            Ok(())
        }
    }

    struct T {
        index: PathBuf,
        pending: PathBuf,
    }

    fn tmp(name: &str) -> T {
        let n = COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("ducky-cleanup-{name}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        T { index: dir.join("index.json"), pending: dir.join("pending.json") }
    }
    static COUNT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    fn owner(t: &T, chat: &str, generation: u64) -> Owner {
        let ix = Index::load(&t.index).unwrap();
        ix.save(&t.index).unwrap();
        ix.owner("vm-1", chat, "shop", generation).unwrap()
    }

    fn made(t: &T, fake: &Fake, o: &Owner, kind: Kind, display: &str, id: &str, refs: &[String]) -> Record {
        let rec = update(&t.index, |ix| ix.reserve(o, kind, display, refs, &BTreeMap::new())).unwrap();
        fake.put(id, &rec.name, kind, Some(&rec.token));
        update(&t.index, |ix| ix.confirm(&rec.name, id, fake)).unwrap();
        rec
    }

    /// A chat's image, a box on it, a network and a database volume.
    fn project(t: &T, fake: &Fake, o: &Owner, tag: &str) -> (Record, Record, Record, Record) {
        let img = made(t, fake, o, Kind::Image, "web", &format!("img-{tag}"), &[]);
        let vol = made(t, fake, o, Kind::Volume, "db", &format!("vol-{tag}"), &[]);
        let net = made(t, fake, o, Kind::Network, "net", &format!("net-{tag}"), &[]);
        let bx = made(t, fake, o, Kind::Box, "web-box", &format!("box-{tag}"), &[img.name.clone(), vol.name.clone(), net.name.clone()]);
        (img, bx, net, vol)
    }

    fn ids(fake: &Fake) -> Vec<String> {
        fake.items.borrow().iter().map(|s| s.id.clone()).collect()
    }

    #[test]
    fn clear_removes_disposables_and_keeps_the_database() {
        let t = tmp("keep");
        let fake = Fake::new(EngineState::Ready);
        let a = owner(&t, "chat-a", 1);
        let (img, bx, net, vol) = project(&t, &fake, &a, "a");
        let out = clear(&t.index, &t.pending, &a, &fake).unwrap();
        assert_eq!(out.removed, vec![bx.name, net.name, img.name]);
        assert!(out.failed.is_empty(), "{:?}", out.failed);
        assert_eq!(out.kept, vec![("db".to_string(), "volume keeps project data".to_string())]);
        assert_eq!(ids(&fake), vec!["vol-a".to_string()]);
        assert!(Index::load(&t.index).unwrap().get(&vol.name).is_some());
        let shown = out.to_json(&json!([{"path": "/work/src"}]));
        assert_eq!(shown["binds"][0]["path"], "/work/src");
    }

    #[test]
    fn two_chats_with_one_prefix_stay_apart() {
        let t = tmp("two");
        let fake = Fake::new(EngineState::Ready);
        let a = owner(&t, "abcdefgh-1111", 1);
        let b = owner(&t, "abcdefgh-2222", 1);
        assert_eq!(a.short(), b.short());
        project(&t, &fake, &a, "a");
        project(&t, &fake, &b, "b");
        clear(&t.index, &t.pending, &a, &fake).unwrap();
        let left = ids(&fake);
        for id in ["img-b", "box-b", "net-b", "vol-b", "vol-a"] {
            assert!(left.contains(&id.to_string()), "{id} gone: {left:?}");
        }
        assert_eq!(left.len(), 5);
    }

    #[test]
    fn foreign_and_shared_images_are_never_removed() {
        let t = tmp("shared");
        let fake = Fake::new(EngineState::Ready);
        let a = owner(&t, "chat-a", 1);
        let b = owner(&t, "chat-b", 1);
        fake.put("pg", "postgres:16", Kind::Image, None);
        fake.put("forged", "ducky-image-chat-a-xyz", Kind::Image, Some("xyz"));
        let img = made(&t, &fake, &a, Kind::Image, "web", "img-a", &[]);
        // Chat b's box runs on chat a's image: a shared image stays.
        made(&t, &fake, &b, Kind::Box, "b-box", "box-b", std::slice::from_ref(&img.name));
        let out = clear(&t.index, &t.pending, &a, &fake).unwrap();
        assert!(out.removed.is_empty());
        assert_eq!(out.failed.len(), 1);
        assert!(out.failed[0].1.contains("b-box"));
        assert_eq!(fake.removes.borrow().len(), 0);
        assert_eq!(ids(&fake).len(), 4);
    }

    #[test]
    fn a_stopped_vm_is_not_started_and_removal_waits() {
        let t = tmp("stopped");
        let awake = Fake::new(EngineState::Ready);
        let a = owner(&t, "chat-a", 1);
        let (_, bx, _, _) = project(&t, &awake, &a, "a");
        let asleep = Fake::new(EngineState::Sleeping);
        *asleep.items.borrow_mut() = awake.items.borrow().clone();
        let out = clear(&t.index, &t.pending, &a, &asleep).unwrap();
        assert_eq!(out.pending.len(), 3);
        assert!(asleep.removes.borrow().is_empty());
        assert_eq!(asleep.state(), EngineState::Sleeping);
        assert_eq!(pending_for(&t.pending, "chat-a").len(), 3);
        assert!(pending_for(&t.pending, "chat-b").is_empty());
        // Still asleep: resume does nothing.
        assert!(resume(&t.index, &t.pending, &asleep, &|_, _| Some(1)).unwrap().is_empty());
        // Awake later: removed in order, volume kept, list emptied.
        let done = resume(&t.index, &t.pending, &awake, &|_, _| Some(1)).unwrap();
        assert_eq!(done.first(), Some(&bx.name));
        assert_eq!(ids(&awake), vec!["vol-a".to_string()]);
        assert!(pending_for(&t.pending, "chat-a").is_empty());
    }

    #[test]
    fn delayed_cleanup_after_recreation_is_cancelled() {
        let t = tmp("recreate");
        let awake = Fake::new(EngineState::Ready);
        let a = owner(&t, "chat-a", 1);
        project(&t, &awake, &a, "a");
        clear(&t.index, &t.pending, &a, &Fake::new(EngineState::Sleeping)).unwrap();
        // The project was recreated as generation 2 before the engine came back.
        let done = resume(&t.index, &t.pending, &awake, &|_, _| Some(2)).unwrap();
        assert!(done.is_empty());
        assert!(awake.removes.borrow().is_empty());
        assert!(pending_for(&t.pending, "chat-a").is_empty(), "cancelled rows are dropped");
    }

    #[test]
    fn stale_records_and_new_references_cancel_removal() {
        let t = tmp("stale");
        let awake = Fake::new(EngineState::Ready);
        let a = owner(&t, "chat-a", 1);
        let img = made(&t, &awake, &a, Kind::Image, "web", "img-a", &[]);
        let net = made(&t, &awake, &a, Kind::Network, "net", "net-a", &[]);
        clear(&t.index, &t.pending, &a, &Fake::new(EngineState::Sleeping)).unwrap();
        // The network was replaced under the same name with another token: stale.
        awake.items.borrow_mut().retain(|s| s.id != "net-a");
        awake.put("net-z", &net.name, Kind::Network, Some("other"));
        // A new box started using the image: a new reference.
        let b = owner(&t, "chat-b", 1);
        made(&t, &awake, &b, Kind::Box, "b-box", "box-b", std::slice::from_ref(&img.name));
        let done = resume(&t.index, &t.pending, &awake, &|_, _| Some(1)).unwrap();
        assert!(done.is_empty());
        assert!(awake.removes.borrow().is_empty());
        assert!(pending_for(&t.pending, "chat-a").is_empty());
    }

    #[test]
    fn a_failed_engine_call_keeps_the_row_for_next_time() {
        let t = tmp("retry");
        let awake = Fake::new(EngineState::Ready);
        let a = owner(&t, "chat-a", 1);
        made(&t, &awake, &a, Kind::Box, "box", "box-a", &[]);
        clear(&t.index, &t.pending, &a, &Fake::new(EngineState::Absent)).unwrap();
        *awake.fail.borrow_mut() = true;
        assert!(resume(&t.index, &t.pending, &awake, &|_, _| Some(1)).unwrap().is_empty());
        assert_eq!(pending_for(&t.pending, "chat-a").len(), 1);
        *awake.fail.borrow_mut() = false;
        assert_eq!(resume(&t.index, &t.pending, &awake, &|_, _| Some(1)).unwrap().len(), 1);
    }

    #[test]
    fn automatic_pruning_skips_held_or_uncertain_projects() {
        let t = tmp("auto");
        let fake = Fake::new(EngineState::Ready);
        let a = owner(&t, "chat-a", 1);
        made(&t, &fake, &a, Kind::Box, "box", "box-a", &[]);
        let ix = Index::load(&t.index).unwrap();
        assert!(auto_prunable(&ix, &a, &Holds::default()).is_ok());
        for h in [Holds { saved: true, ..Default::default() }, Holds { mounts: true, ..Default::default() }, Holds { live_jobs: true, ..Default::default() }] {
            assert!(auto_prunable(&ix, &a, &h).is_err());
        }
        update(&t.index, |ix| ix.reserve(&a, Kind::Image, "web", &[], &BTreeMap::new())).unwrap();
        assert!(auto_prunable(&Index::load(&t.index).unwrap(), &a, &Holds::default()).unwrap_err().contains("unconfirmed"));
        let v = tmp("auto-vol");
        let b = owner(&v, "chat-b", 1);
        made(&v, &fake, &b, Kind::Volume, "db", "vol-b", &[]);
        assert!(auto_prunable(&Index::load(&v.index).unwrap(), &b, &Holds::default()).is_err());
    }
}
