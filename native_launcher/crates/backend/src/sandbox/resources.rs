//! Who owns each engine resource (box, image, volume, network, compose stack, kube
//! object, cluster): a versioned index in Ducky's app data, outside every sandbox.
//!
//! Control comes only from a record here whose full owner (Ducky instance, engine id,
//! chat id, project, generation) matches the caller the backend resolved, and whose
//! engine id, returned resource id and creation token match what the engine reports.
//! A name, a short prefix, a label or a UI row never grants control: anything else is
//! read-only. Reads never start a sleeping engine. No environment values or
//! credentials are stored.
//!
//! Index writes touch the disk: call them from `spawn_blocking`.
#![allow(clippy::disallowed_methods)]

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::vm::{EngineState, VmResult};

pub const VERSION: u64 = 1;
/// Most resources one reconcile reads from the engine.
pub const INVENTORY_LIMIT: usize = 2000;
/// Label keys Ducky writes itself; a caller may not set them.
pub const RESERVED_LABEL: &str = "ducky.";
const SHORT: usize = 8;

fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or_default()
}

/// The index file: one per Ducky install, never inside a sandbox.
pub fn index_path() -> PathBuf {
    crate::app_data_dir().join("sandbox-resources.json")
}

// ---------------------------------------------------------------- identity

/// Full owner identity. Every field must match for control.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Owner {
    pub instance: String,
    pub engine: String,
    pub chat: String,
    pub project: String,
    pub generation: u64,
}

impl Owner {
    /// Short chat prefix for display only; never used to match.
    pub fn short(&self) -> &str {
        let end = self.chat.char_indices().nth(SHORT).map_or(self.chat.len(), |(i, _)| i);
        &self.chat[..end]
    }
    fn to_json(&self) -> Value {
        json!({"instance": self.instance, "engine": self.engine, "chat": self.chat,
               "project": self.project, "generation": self.generation})
    }
    fn from_json(v: &Value) -> Option<Self> {
        Some(Self {
            instance: v.get("instance")?.as_str()?.into(),
            engine: v.get("engine")?.as_str()?.into(),
            chat: v.get("chat")?.as_str()?.into(),
            project: v.get("project")?.as_str()?.into(),
            generation: v.get("generation")?.as_u64()?,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    Box,
    Image,
    Volume,
    Network,
    Compose,
    Kube,
    Cluster,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Box => "box",
            Kind::Image => "image",
            Kind::Volume => "volume",
            Kind::Network => "network",
            Kind::Compose => "compose",
            Kind::Kube => "kube",
            Kind::Cluster => "cluster",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        [Kind::Box, Kind::Image, Kind::Volume, Kind::Network, Kind::Compose, Kind::Kube, Kind::Cluster]
            .into_iter()
            .find(|k| k.as_str() == s)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    /// Recorded before the engine was asked to create it; not usable yet.
    Intent,
    /// Created and verified against the engine.
    Ready,
    /// Not in the engine's last full inventory.
    Missing,
}

impl State {
    fn as_str(self) -> &'static str {
        match self {
            State::Intent => "intent",
            State::Ready => "ready",
            State::Missing => "missing",
        }
    }
    fn parse(s: &str) -> Option<Self> {
        [State::Intent, State::Ready, State::Missing].into_iter().find(|k| k.as_str() == s)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Record {
    pub owner: Owner,
    pub kind: Kind,
    /// Unique engine name, reserved before create.
    pub name: String,
    /// What the UI shows (the caller's name for it).
    pub display: String,
    /// Unique creation token; the engine carries it as metadata.
    pub token: String,
    /// Engine id returned at create; None while an intent.
    pub id: Option<String>,
    /// Engine names this resource depends on (a box's image, volumes, network).
    pub refs: Vec<String>,
    pub created: f64,
    pub state: State,
    /// When the engine last confirmed it.
    pub verified: Option<f64>,
}

impl Record {
    fn to_json(&self) -> Value {
        json!({"owner": self.owner.to_json(), "kind": self.kind.as_str(), "name": self.name,
               "display": self.display, "token": self.token, "id": self.id, "refs": self.refs,
               "created": self.created, "state": self.state.as_str(), "verified": self.verified})
    }
    fn from_json(v: &Value) -> Option<Self> {
        let s = |k: &str| v.get(k).and_then(Value::as_str).map(String::from);
        Some(Self {
            owner: Owner::from_json(v.get("owner")?)?,
            kind: Kind::parse(v.get("kind")?.as_str()?)?,
            name: s("name")?,
            display: s("display")?,
            token: s("token")?,
            id: s("id"),
            refs: v.get("refs")?.as_array()?.iter().filter_map(|r| r.as_str().map(String::from)).collect(),
            created: v.get("created")?.as_f64()?,
            state: State::parse(v.get("state")?.as_str()?)?,
            verified: v.get("verified").and_then(Value::as_f64),
        })
    }
    /// The engine reports this exact resource: same name, same creation token and,
    /// once confirmed, same id.
    fn is(&self, seen: &Seen) -> bool {
        seen.name == self.name
            && seen.token.as_deref() == Some(self.token.as_str())
            && self.id.as_ref().is_none_or(|id| *id == seen.id)
    }
}

// ---------------------------------------------------------------- engine port

/// One resource as the engine reports it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Seen {
    pub id: String,
    pub name: String,
    pub kind: Kind,
    /// Ducky's creation token from the resource's metadata, if any.
    pub token: Option<String>,
    /// Shown, never trusted.
    pub labels: BTreeMap<String, String>,
}

/// What ownership needs from an engine. Box, image, compose, kube, cluster, network and
/// cleanup paths hand theirs in.
pub trait Store {
    /// Stable id of this engine (the VM install, the Docker daemon).
    fn engine_id(&self) -> String;
    /// Read-only; never wakes the engine.
    fn state(&self) -> EngineState;
    /// At most `limit` resources. Only called while Ready.
    fn list(&self, limit: usize) -> VmResult<Vec<Seen>>;
    fn remove(&self, id: &str) -> VmResult<()>;
}

// ---------------------------------------------------------------- the index

#[derive(Clone, Debug, PartialEq)]
pub struct Index {
    /// This Ducky install; made once with the index.
    pub instance: String,
    pub records: Vec<Record>,
}

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn fresh_token(seed: &str) -> String {
    let mut h = Sha256::new();
    h.update(SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos().to_le_bytes());
    h.update(COUNTER.fetch_add(1, Ordering::Relaxed).to_le_bytes());
    h.update(std::process::id().to_le_bytes());
    h.update(seed.as_bytes());
    h.finalize().iter().take(16).map(|b| format!("{b:02x}")).collect()
}

fn plain(value: &str) -> bool {
    !value.is_empty() && value.len() <= 200 && !value.chars().any(char::is_control)
}

/// Who may do what with a name.
#[derive(Debug, PartialEq)]
pub enum Access<'a> {
    Control(&'a Record),
    ReadOnly(String),
}

impl Index {
    pub fn new() -> Self {
        Self { instance: fresh_token("instance"), records: Vec::new() }
    }

    /// Missing file: a fresh index (everything in the engine is then foreign).
    /// Unreadable or newer version: an error, so nothing overwrites it.
    pub fn load(path: &Path) -> Result<Self, String> {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::new()),
            Err(e) => return Err(format!("resource index unreadable: {e}")),
        };
        let v: Value = serde_json::from_str(&text).map_err(|e| format!("resource index damaged: {e}"))?;
        let version = v.get("version").and_then(Value::as_u64).unwrap_or(0);
        if version != VERSION {
            return Err(format!("resource index version {version}; this Ducky reads {VERSION}"));
        }
        let instance = v.get("instance").and_then(Value::as_str).filter(|s| plain(s)).ok_or("resource index has no instance")?;
        let records = v.get("records").and_then(Value::as_array).ok_or("resource index has no records")?;
        let records = records.iter().map(Record::from_json).collect::<Option<Vec<_>>>().ok_or("resource index has a damaged record")?;
        Ok(Self { instance: instance.into(), records })
    }

    /// Write-then-rename, so a crash leaves the old index or the new one.
    pub fn save(&self, path: &Path) -> Result<(), String> {
        let body = json!({"version": VERSION, "instance": self.instance,
                          "records": self.records.iter().map(Record::to_json).collect::<Vec<_>>()});
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(&body).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
        std::fs::rename(&tmp, path).map_err(|e| e.to_string())
    }

    /// The caller's owner, resolved on the backend from the signed-in chat and project.
    /// Never take this from a request body.
    pub fn owner(&self, engine: &str, chat: &str, project: &str, generation: u64) -> Result<Owner, String> {
        if ![engine, chat, project].iter().all(|v| plain(v)) {
            return Err("unknown engine, chat or project".into());
        }
        Ok(Owner { instance: self.instance.clone(), engine: engine.into(), chat: chat.into(), project: project.into(), generation })
    }

    pub fn get(&self, name: &str) -> Option<&Record> {
        self.records.iter().find(|r| r.name == name)
    }

    /// Record the intent to create before asking the engine; returns the reserved record.
    pub fn reserve(&mut self, owner: &Owner, kind: Kind, display: &str, refs: &[String], labels: &BTreeMap<String, String>) -> Result<Record, String> {
        if owner.instance != self.instance {
            return Err("owner is from another Ducky install".into());
        }
        if !plain(display) {
            return Err("name is empty or not plain text".into());
        }
        if let Some(key) = labels.keys().find(|k| k.to_ascii_lowercase().starts_with(RESERVED_LABEL)) {
            return Err(format!("label {key} is reserved for Ducky"));
        }
        let token = fresh_token(&owner.chat);
        let name = format!("ducky-{}-{}-{}", kind.as_str(), owner.short(), token);
        if self.get(&name).is_some() {
            return Err(format!("engine name {name} is already taken"));
        }
        let record = Record {
            owner: owner.clone(),
            kind,
            name,
            display: display.into(),
            token,
            id: None,
            refs: refs.to_vec(),
            created: now(),
            state: State::Intent,
            verified: None,
        };
        self.records.push(record.clone());
        Ok(record)
    }

    /// After create: the engine is the one recorded, and it reports this name with this
    /// token under the returned id, which no other record holds.
    pub fn confirm(&mut self, name: &str, returned_id: &str, store: &dyn Store) -> Result<(), String> {
        let rec = self.get(name).ok_or("no reservation for this name")?;
        if rec.state != State::Intent {
            return Err("already confirmed".into());
        }
        if store.engine_id() != rec.owner.engine {
            return Err("a different engine answered".into());
        }
        if self.records.iter().any(|r| r.id.as_deref() == Some(returned_id)) {
            return Err("the returned id belongs to another record".into());
        }
        let seen = live(store)?;
        let found = seen.iter().find(|s| s.id == returned_id).ok_or("the engine does not report the returned id")?;
        if !rec.is(found) || found.kind != rec.kind {
            return Err("the engine's resource does not carry this reservation".into());
        }
        let rec = self.records.iter_mut().find(|r| r.name == name).ok_or("no reservation for this name")?;
        rec.id = Some(returned_id.into());
        rec.state = State::Ready;
        rec.verified = Some(now());
        Ok(())
    }

    /// Control only for a Ready record whose full owner equals the caller's.
    pub fn resolve(&self, caller: &Owner, name: &str) -> Access<'_> {
        match self.get(name) {
            None => Access::ReadOnly("not created by Ducky for this chat".into()),
            Some(r) if r.owner != *caller => Access::ReadOnly("owned by another chat, project, engine or generation".into()),
            Some(r) if r.state != State::Ready => Access::ReadOnly(format!("{} is {}", r.display, r.state.as_str())),
            Some(r) => Access::Control(r),
        }
    }

    /// Everything a use or removal needs, with no change anywhere: control, a running
    /// engine (never started for this), the same resource in it, and no dependents.
    pub fn check(&self, caller: &Owner, name: &str, store: &dyn Store) -> Result<Record, String> {
        let rec = match self.resolve(caller, name) {
            Access::Control(r) => r.clone(),
            Access::ReadOnly(why) => return Err(format!("read-only: {why}")),
        };
        if store.engine_id() != rec.owner.engine {
            return Err("read-only: a different engine answered".into());
        }
        let seen = live(store)?;
        if !seen.iter().any(|s| rec.is(s) && s.kind == rec.kind) {
            return Err("read-only: the engine's resource under this name is not the one Ducky made".into());
        }
        let users: Vec<&str> = self
            .records
            .iter()
            .filter(|r| r.state != State::Missing && r.refs.iter().any(|n| *n == rec.name))
            .map(|r| r.display.as_str())
            .collect();
        if !users.is_empty() {
            return Err(format!("still used by {}", users.join(", ")));
        }
        Ok(rec)
    }

    /// The engine's resources next to the index. Ready: a bounded live read, records
    /// updated. Otherwise: saved records as last known, engine untouched.
    pub fn reconcile(&mut self, caller: &Owner, store: &dyn Store) -> Inventory {
        let engine = store.engine_id();
        let ready = store.state() == EngineState::Ready;
        let seen = if ready { store.list(INVENTORY_LIMIT).ok() } else { None };
        let Some(seen) = seen else {
            let rows = self
                .records
                .iter()
                .filter(|r| r.owner.engine == engine)
                .map(|r| Row::of(r, caller, r.state.as_str()))
                .collect();
            return Inventory { live: false, complete: false, at: None, rows };
        };
        let at = now();
        // A capped read can't prove anything missing.
        let complete = seen.len() < INVENTORY_LIMIT;
        let mut rows = Vec::new();
        let mut matched = vec![false; seen.len()];
        for rec in self.records.iter_mut().filter(|r| r.owner.engine == engine) {
            match seen.iter().position(|s| rec.is(s) && s.kind == rec.kind) {
                Some(i) => {
                    matched[i] = true;
                    if rec.state == State::Intent {
                        // Created, but Ducky stopped before confirming.
                        rec.id = Some(seen[i].id.clone());
                    }
                    rec.state = State::Ready;
                    rec.verified = Some(at);
                }
                None if complete && rec.state == State::Ready => rec.state = State::Missing,
                None => {}
            }
            rows.push(Row::of(rec, caller, rec.state.as_str()));
        }
        for (s, _) in seen.iter().zip(&matched).filter(|(_, m)| !**m) {
            rows.push(Row { name: s.name.clone(), display: s.name.clone(), kind: s.kind, state: "foreign", mine: false, verified: Some(at) });
        }
        Inventory { live: true, complete, at: Some(at), rows }
    }

    fn forget(&mut self, name: &str) {
        self.records.retain(|r| r.name != name);
    }
}

impl Default for Index {
    fn default() -> Self {
        Self::new()
    }
}

/// The engine's resources, only while Ready.
fn live(store: &dyn Store) -> Result<Vec<Seen>, String> {
    match store.state() {
        EngineState::Ready => store.list(INVENTORY_LIMIT).map_err(|e| e.to_string()),
        other => Err(format!("the engine is {other:?}; nothing was changed")),
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    pub name: String,
    pub display: String,
    pub kind: Kind,
    /// intent, ready, missing or foreign.
    pub state: &'static str,
    /// The caller controls it; every other row is read-only.
    pub mine: bool,
    pub verified: Option<f64>,
}

impl Row {
    fn of(r: &Record, caller: &Owner, state: &'static str) -> Self {
        Row {
            name: r.name.clone(),
            display: r.display.clone(),
            kind: r.kind,
            state,
            mine: r.owner == *caller && r.state == State::Ready,
            verified: r.verified,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Inventory {
    /// Read from the engine now; false = saved records, last known at `verified`.
    pub live: bool,
    /// The live read was under the cap.
    pub complete: bool,
    pub at: Option<f64>,
    pub rows: Vec<Row>,
}

// ---------------------------------------------------------------- on disk

// ponytail: one process lock around load-change-save of the index file; engine calls
// stay outside it, under the per-project lock.
static FILE: Mutex<()> = Mutex::new(());
static PROJECTS: LazyLock<Mutex<HashMap<(String, String, String), Arc<Mutex<()>>>>> = LazyLock::new(Default::default);

fn locked<T>(lock: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Load, change, save the index in one step.
pub fn update<T>(path: &Path, change: impl FnOnce(&mut Index) -> Result<T, String>) -> Result<T, String> {
    let _file = locked(&FILE);
    let mut index = Index::load(path)?;
    let out = change(&mut index)?;
    index.save(path)?;
    Ok(out)
}

/// Serializes use and removal within one project (any chat).
pub fn project_lock(owner: &Owner) -> Arc<Mutex<()>> {
    locked(&PROJECTS).entry((owner.instance.clone(), owner.engine.clone(), owner.project.clone())).or_default().clone()
}

/// Remove one resource the caller owns: rechecked under the project lock, then the
/// engine removes it by id, then the record goes.
pub fn remove(path: &Path, caller: &Owner, name: &str, store: &dyn Store) -> Result<(), String> {
    let lock = project_lock(caller);
    let _held = locked(&lock);
    let rec = { Index::load(path)?.check(caller, name, store)? };
    let id = rec.id.as_deref().ok_or("read-only: no engine id")?;
    store.remove(id).map_err(|e| e.to_string())?;
    update(path, |ix| {
        ix.forget(name);
        Ok(())
    })
}

/// The inventory for the UI; saves what a live read learned.
pub fn reconcile(path: &Path, caller: &Owner, store: &dyn Store) -> Result<Inventory, String> {
    update(path, |ix| Ok(ix.reconcile(caller, store)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    struct Fake {
        engine: String,
        state: EngineState,
        items: RefCell<Vec<Seen>>,
        lists: RefCell<u32>,
        removes: RefCell<Vec<String>>,
    }

    impl Fake {
        fn new(state: EngineState) -> Self {
            Fake { engine: "vm-1".into(), state, items: RefCell::default(), lists: RefCell::default(), removes: RefCell::default() }
        }
        fn add(&self, id: &str, name: &str, kind: Kind, token: Option<&str>, labels: &[(&str, &str)]) {
            self.items.borrow_mut().push(Seen {
                id: id.into(),
                name: name.into(),
                kind,
                token: token.map(String::from),
                labels: labels.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
            });
        }
        /// Create what a reservation asked for, as an engine would.
        fn create(&self, rec: &Record, id: &str) {
            self.add(id, &rec.name, rec.kind, Some(&rec.token), &[]);
        }
    }

    impl Store for Fake {
        fn engine_id(&self) -> String {
            self.engine.clone()
        }
        fn state(&self) -> EngineState {
            self.state.clone()
        }
        fn list(&self, limit: usize) -> VmResult<Vec<Seen>> {
            *self.lists.borrow_mut() += 1;
            Ok(self.items.borrow().iter().take(limit).cloned().collect())
        }
        fn remove(&self, id: &str) -> VmResult<()> {
            self.removes.borrow_mut().push(id.into());
            self.items.borrow_mut().retain(|s| s.id != id);
            Ok(())
        }
    }

    fn tmp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ducky-resources-{}-{}", name, fresh_token(name)));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("index.json")
    }

    /// Reserve, create in the fake, confirm, save.
    fn made(path: &Path, store: &Fake, owner: &Owner, kind: Kind, display: &str, id: &str) -> Record {
        let rec = update(path, |ix| ix.reserve(owner, kind, display, &[], &BTreeMap::new())).unwrap();
        store.create(&rec, id);
        update(path, |ix| ix.confirm(&rec.name, id, store)).unwrap();
        Index::load(path).unwrap().get(&rec.name).unwrap().clone()
    }

    fn owners(path: &Path) -> (Owner, Owner) {
        let ix = Index::load(path).unwrap();
        ix.save(path).unwrap();
        (
            ix.owner("vm-1", "abcdefgh-1111-chat", "shop", 1).unwrap(),
            ix.owner("vm-1", "abcdefgh-2222-chat", "shop", 1).unwrap(),
        )
    }

    #[test]
    fn two_chats_with_one_prefix_and_project_stay_apart() {
        let path = tmp("prefix");
        let fake = Fake::new(EngineState::Ready);
        let (a, b) = owners(&path);
        assert_eq!(a.short(), b.short());
        let ra = made(&path, &fake, &a, Kind::Box, "shop", "id-a");
        let rb = made(&path, &fake, &b, Kind::Box, "shop", "id-b");
        assert_ne!(ra.name, rb.name);

        let ix = Index::load(&path).unwrap();
        assert!(matches!(ix.resolve(&a, &rb.name), Access::ReadOnly(_)));
        assert!(remove(&path, &a, &rb.name, &fake).is_err());
        assert!(fake.removes.borrow().is_empty());

        remove(&path, &a, &ra.name, &fake).unwrap();
        assert_eq!(*fake.removes.borrow(), vec!["id-a".to_string()]);
        let ix = Index::load(&path).unwrap();
        assert!(matches!(ix.resolve(&b, &rb.name), Access::Control(_)));
        assert!(ix.check(&b, &rb.name, &fake).is_ok());
    }

    #[test]
    fn a_recreated_name_is_not_ours_and_is_left_alone() {
        let path = tmp("recreated");
        let fake = Fake::new(EngineState::Ready);
        let (a, _) = owners(&path);
        let rec = made(&path, &fake, &a, Kind::Volume, "data", "vol-1");
        // Someone removed it and made another with the same name and copied token label.
        fake.items.borrow_mut().clear();
        fake.add("vol-2", &rec.name, Kind::Volume, Some(&rec.token), &[("ducky.chat", &a.chat)]);
        assert!(remove(&path, &a, &rec.name, &fake).unwrap_err().contains("read-only"));
        assert!(fake.removes.borrow().is_empty());
        // Same id but no token (volumes are matched by name plus token).
        fake.items.borrow_mut().clear();
        fake.add("vol-1", &rec.name, Kind::Volume, None, &[]);
        assert!(remove(&path, &a, &rec.name, &fake).is_err());
        assert!(fake.removes.borrow().is_empty());
    }

    #[test]
    fn labels_never_grant_control_and_reserved_ones_are_refused() {
        let path = tmp("labels");
        let fake = Fake::new(EngineState::Ready);
        let (a, _) = owners(&path);
        fake.add("img-x", "ducky-image-abcdefgh-forged", Kind::Image, Some("forged"),
                 &[("ducky.chat", &a.chat), ("ducky.project", "shop"), ("ducky.instance", &a.instance)]);
        assert!(remove(&path, &a, "ducky-image-abcdefgh-forged", &fake).is_err());
        assert!(fake.removes.borrow().is_empty());

        let labels: BTreeMap<String, String> = [("Ducky.owner".to_string(), "me".to_string())].into();
        let err = update(&path, |ix| ix.reserve(&a, Kind::Image, "web", &[], &labels)).unwrap_err();
        assert!(err.contains("reserved"));
        assert!(Index::load(&path).unwrap().records.is_empty());
    }

    #[test]
    fn a_missing_index_makes_everything_foreign_and_retained() {
        let path = tmp("missing");
        let fake = Fake::new(EngineState::Ready);
        fake.add("img-1", "ducky-image-abcdefgh-0123", Kind::Image, Some("0123"), &[]);
        fake.add("img-2", "postgres", Kind::Image, None, &[]);
        let ix = Index::load(&path).unwrap();
        let me = ix.owner("vm-1", "abcdefgh-1111-chat", "shop", 1).unwrap();
        ix.save(&path).unwrap();
        for name in ["ducky-image-abcdefgh-0123", "postgres"] {
            assert!(remove(&path, &me, name, &fake).is_err());
        }
        let inv = reconcile(&path, &me, &fake).unwrap();
        assert!(inv.live);
        assert_eq!(inv.rows.len(), 2);
        assert!(inv.rows.iter().all(|r| r.state == "foreign" && !r.mine));
        assert!(fake.removes.borrow().is_empty());
        assert_eq!(fake.items.borrow().len(), 2);
    }

    #[test]
    fn a_repeated_remove_changes_nothing_the_second_time() {
        let path = tmp("twice");
        let fake = Fake::new(EngineState::Ready);
        let (a, _) = owners(&path);
        let rec = made(&path, &fake, &a, Kind::Network, "net", "net-1");
        remove(&path, &a, &rec.name, &fake).unwrap();
        assert!(remove(&path, &a, &rec.name, &fake).is_err());
        assert_eq!(fake.removes.borrow().len(), 1);
    }

    #[test]
    fn a_sleeping_engine_is_never_listed_or_changed() {
        let path = tmp("sleep");
        let awake = Fake::new(EngineState::Ready);
        let (a, _) = owners(&path);
        let rec = made(&path, &awake, &a, Kind::Box, "web", "box-1");
        let asleep = Fake::new(EngineState::Sleeping);
        *asleep.items.borrow_mut() = awake.items.borrow().clone();

        let inv = reconcile(&path, &a, &asleep).unwrap();
        assert!(!inv.live);
        assert_eq!(inv.rows.len(), 1);
        assert!(inv.rows[0].verified.is_some(), "last known time is shown");
        assert!(remove(&path, &a, &rec.name, &asleep).is_err());
        assert_eq!(*asleep.lists.borrow(), 0);
        assert!(asleep.removes.borrow().is_empty());
        assert_eq!(asleep.state(), EngineState::Sleeping);
    }

    #[test]
    fn another_generation_engine_or_install_is_read_only() {
        let path = tmp("generation");
        let fake = Fake::new(EngineState::Ready);
        let (a, _) = owners(&path);
        let rec = made(&path, &fake, &a, Kind::Cluster, "k", "cl-1");
        let ix = Index::load(&path).unwrap();
        for other in [
            Owner { generation: 2, ..a.clone() },
            Owner { engine: "vm-2".into(), ..a.clone() },
            Owner { instance: "other-install".into(), ..a.clone() },
            Owner { project: "shop2".into(), ..a.clone() },
        ] {
            assert!(matches!(ix.resolve(&other, &rec.name), Access::ReadOnly(_)));
        }
        let other_engine = Fake { engine: "vm-2".into(), ..Fake::new(EngineState::Ready) };
        *other_engine.items.borrow_mut() = fake.items.borrow().clone();
        assert!(ix.check(&a, &rec.name, &other_engine).is_err());
    }

    #[test]
    fn a_used_resource_is_kept_until_its_dependents_go() {
        let path = tmp("deps");
        let fake = Fake::new(EngineState::Ready);
        let (a, _) = owners(&path);
        let img = made(&path, &fake, &a, Kind::Image, "web", "img-1");
        let boxed = update(&path, |ix| ix.reserve(&a, Kind::Box, "web-box", std::slice::from_ref(&img.name), &BTreeMap::new())).unwrap();
        fake.create(&boxed, "box-1");
        update(&path, |ix| ix.confirm(&boxed.name, "box-1", &fake)).unwrap();
        assert!(remove(&path, &a, &img.name, &fake).unwrap_err().contains("web-box"));
        remove(&path, &a, &boxed.name, &fake).unwrap();
        remove(&path, &a, &img.name, &fake).unwrap();
    }

    #[test]
    fn confirm_checks_the_engine_id_and_token() {
        let path = tmp("confirm");
        let fake = Fake::new(EngineState::Ready);
        let (a, _) = owners(&path);
        let rec = update(&path, |ix| ix.reserve(&a, Kind::Box, "web", &[], &BTreeMap::new())).unwrap();
        // Nothing created under that id.
        assert!(update(&path, |ix| ix.confirm(&rec.name, "box-1", &fake)).is_err());
        // Created by someone else under our name without the token.
        fake.add("box-1", &rec.name, Kind::Box, None, &[]);
        assert!(update(&path, |ix| ix.confirm(&rec.name, "box-1", &fake)).is_err());
        assert!(matches!(Index::load(&path).unwrap().resolve(&a, &rec.name), Access::ReadOnly(_)));
        // A different engine answering.
        let other = Fake { engine: "vm-2".into(), ..Fake::new(EngineState::Ready) };
        other.create(&rec, "box-2");
        assert!(update(&path, |ix| ix.confirm(&rec.name, "box-2", &other)).is_err());
    }

    #[test]
    fn reconcile_adopts_an_unconfirmed_create_and_marks_gone_ones_missing() {
        let path = tmp("reconcile");
        let fake = Fake::new(EngineState::Ready);
        let (a, _) = owners(&path);
        let gone = made(&path, &fake, &a, Kind::Box, "old", "box-0");
        fake.items.borrow_mut().clear();
        let pending = update(&path, |ix| ix.reserve(&a, Kind::Box, "new", &[], &BTreeMap::new())).unwrap();
        fake.create(&pending, "box-1");
        let inv = reconcile(&path, &a, &fake).unwrap();
        let state = |n: &str| inv.rows.iter().find(|r| r.name == n).unwrap().state;
        assert_eq!(state(&gone.name), "missing");
        assert_eq!(state(&pending.name), "ready");
        let ix = Index::load(&path).unwrap();
        assert_eq!(ix.get(&pending.name).unwrap().id.as_deref(), Some("box-1"));
    }

    #[test]
    fn a_damaged_or_newer_index_is_refused_not_overwritten() {
        let path = tmp("damaged");
        std::fs::write(&path, r#"{"version": 99, "instance": "x", "records": []}"#).unwrap();
        assert!(update(&path, |_| Ok(())).is_err());
        assert!(std::fs::read_to_string(&path).unwrap().contains("99"));
        std::fs::write(&path, "{not json").unwrap();
        assert!(Index::load(&path).is_err());
    }

    #[test]
    fn the_index_round_trips_without_secrets() {
        let path = tmp("roundtrip");
        let fake = Fake::new(EngineState::Ready);
        let (a, _) = owners(&path);
        made(&path, &fake, &a, Kind::Compose, "stack", "c-1");
        let ix = Index::load(&path).unwrap();
        ix.save(&path).unwrap();
        assert_eq!(Index::load(&path).unwrap(), ix);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("env") && !text.contains("password"));
    }
}
