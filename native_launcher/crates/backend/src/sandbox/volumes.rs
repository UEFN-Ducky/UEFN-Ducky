//! Persistent named volumes (S7.15). A stack's `volumes:` entries (and supported Kubernetes
//! claims) get a stable engine name owned by one chat and project, recorded with the S6.17
//! inventory's generation/revision idea. Stop, down, rebuild and an explicit sandbox clear keep
//! the data: clear and a deleted chat move it to the owner's retained list, and the index lives
//! in its own file so it outlives the chat. Only a local person deletes a volume, through a
//! short-lived confirmation bound to the owner, generation and revision, rechecked under lock.

use std::collections::{BTreeMap, BTreeSet};
use std::hash::{BuildHasher, Hasher};
use std::path::PathBuf;
use std::sync::{LazyLock, Mutex, MutexGuard};

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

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
    #[serde(skip)]
    pending: BTreeMap<String, Pending>,
}

pub struct Volumes {
    path: Option<PathBuf>,
    index: Mutex<Index>,
}

/// The engine name for a key: `ducky-vol-<chat>.<project>.<name>`. Parts never contain `.`,
/// so the name is unambiguous; a chat id that sanitizes onto another one is a collision
/// [`Volumes::declare`] refuses.
pub fn engine_name(key: &VolumeKey) -> String {
    let chat: String = key.chat.to_lowercase().chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '-' }).collect();
    format!("ducky-vol-{chat}.{}.{}", key.project, key.name)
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
        Self { path: None, index: Mutex::new(Index::default()) }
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
        Ok(Self { path: Some(path), index: Mutex::new(index) })
    }

    fn lock(&self) -> MutexGuard<'_, Index> {
        self.index.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn save(&self, ix: &Index) -> Result<(), String> {
        let Some(path) = &self.path else { return Ok(()) };
        let text = serde_json::to_string_pretty(ix).map_err(|e| e.to_string())?;
        let tmp = path.with_extension("tmp");
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
        std::fs::write(&tmp, text).and_then(|_| std::fs::rename(&tmp, path)).map_err(|e| format!("volume index {}: {e}", path.display()))
    }

    /// Declare a stack's top-level `volumes:` map (or a set of claims). Each value may be empty
    /// or carry `labels` only: `external`, `name`, `driver`, `driver_opts` and anything else are
    /// refused, Ducky names and places project volumes itself. All or none. Returns
    /// declared name -> engine name: the checked native mapping the stack runs with.
    pub fn declare(&self, chat: &str, project: &str, kind: Kind, decls: &Value, now: u64) -> Result<BTreeMap<String, String>, String> {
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
            if let Some(v) = ix.volumes.get(&engine_name(key)) {
                if v.key != *key || v.kind != kind {
                    return Err(format!("volume {} collides with another owner's volume; rename it", key.name));
                }
            }
        }
        let mut out = BTreeMap::new();
        for key in keys {
            let engine = engine_name(&key);
            let v = ix.volumes.entry(engine.clone()).or_insert_with(|| Volume {
                key: key.clone(), kind, engine: engine.clone(), generation: 1, revision: 1,
                mounts: BTreeSet::new(), dependents: BTreeSet::new(), last_used: now, size: None, state: State::Attached,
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
        match ix.volumes.get(&engine_name(&key)) {
            None => Err(format!("{project}/{name} is not a declared volume of this chat")),
            Some(v) if v.key != key => Err(format!("{project}/{name}: ownership is unclear; access is blocked")),
            Some(v) => Ok(v),
        }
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

    /// A container stopped or was removed. The data stays.
    pub fn unmount(&self, engine: &str, container: &str) -> Result<(), String> {
        let mut ix = self.lock();
        if let Some(v) = ix.volumes.get_mut(engine) {
            if v.mounts.remove(container) {
                v.revision += 1;
            }
        }
        self.save(&ix)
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

    /// Measured size of a volume, when the engine reports one.
    pub fn record_size(&self, engine: &str, bytes: u64) -> Result<(), String> {
        let mut ix = self.lock();
        if let Some(v) = ix.volumes.get_mut(engine) {
            v.size = Some(bytes);
        }
        self.save(&ix)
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
        let v = Self::find(&ix, chat, project, name)?;
        if !v.mounts.is_empty() || !v.dependents.is_empty() {
            return Err(format!("{project}/{name} is in use by {:?}; stop it first", v.mounts.iter().chain(&v.dependents).collect::<Vec<_>>()));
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
        if !engine.available() {
            return Err("the container engine is not running; nothing was deleted".into());
        }
        engine.remove(&p.engine)?;
        ix.volumes.remove(&p.engine);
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
        std::fs::write(&path, "not json").unwrap();
        assert!(Volumes::open(&path).is_err(), "a broken index never starts empty");
        std::fs::remove_file(&path).unwrap();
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
        // Live mount: refused up front.
        assert!(vols.request_delete(Actor::LocalPerson, CHAT, "shop", "db", 13).unwrap_err().contains("in use"));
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
}
