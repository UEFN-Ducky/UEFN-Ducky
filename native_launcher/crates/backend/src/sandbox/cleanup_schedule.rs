//! Cleans up unused images, build cache and leftovers by age or size on its own. Off until the
//! person turns it on in the Sandbox tab; volumes and backups are never candidates.
//!
//! What may go is `storage::preview_cleanup`'s answer and nothing else; the saved rule is the
//! person's yes for exactly those kinds, so [`run`] applies it as `Actor::LocalPerson`. A
//! sleeping VM is never woken, nothing is removed while a job runs, and at most one cleanup
//! runs a day. An item's age counts from when Ducky first saw it unused (Podman keeps no "last
//! used"), so a rule never removes something it has not watched for that long.

#![allow(clippy::disallowed_methods)] // sync file code: the async callers wrap it in spawn_blocking

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use super::compose_preview::now_secs;
use super::events::{self, Draft};
use super::panel::refusal;
use super::resources::{self, Index};
use super::storage::{self, Actor, Disk, Piece, Preview};
use super::vm::EngineState;
use crate::api::Api;

type Fields = Map<String, Value>;

const DAY: u64 = 86_400;
const GB: u64 = 1_000_000_000;
const MIB: u64 = 1024 * 1024;
/// The first look after Ducky's start, then one an hour: a look also dates what is unused.
const FIRST_LOOK: Duration = Duration::from_secs(600);
const LOOK_EVERY: Duration = Duration::from_secs(3600);
/// Items listed as gone; the count says how many there were.
const MAX_LISTED: usize = 50;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    #[default]
    Off,
    /// Unused for longer than `days` (`build_hours` for build cache).
    Age,
    /// The oldest first, until images and cache take less than `gb`.
    Size,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rule {
    pub mode: Mode,
    pub days: u64,
    pub build_hours: u64,
    pub gb: u64,
}

/// The numbers a rule starts at, Docker's builder's own: build cache unused for 48 hours, the
/// rest for 60 days, 20 GB. A VM disk that isn't bigger than that would be full before the
/// size rule ever ran, so there it is half the disk.
pub fn start_rule(disk_gb: u64) -> Rule {
    let gb = if disk_gb > 20 { 20 } else { (disk_gb / 2).max(1) };
    Rule { mode: Mode::Off, days: 60, build_hours: 48, gb }
}

fn disk_gb() -> u64 {
    u64::from(super::vm_disk::size_gb())
}

/// What the last cleanup did.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Last {
    pub at: u64,
    pub count: usize,
    pub removed: Vec<String>,
    pub failed: Vec<String>,
    /// Measured, None when it wasn't.
    pub freed_mb: Option<u64>,
    #[serde(default)]
    pub error: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Saved {
    #[serde(default)]
    rule: Option<Rule>,
    /// Item id -> when Ducky first saw it unused.
    #[serde(default)]
    unused: BTreeMap<String, u64>,
    #[serde(default)]
    last: Option<Last>,
}

impl Saved {
    fn rule(&self) -> Rule {
        self.rule.unwrap_or_else(|| start_rule(disk_gb()))
    }
}

fn path() -> PathBuf {
    crate::app_data_dir().join("sandbox-schedule.json")
}

static FILE: Mutex<()> = Mutex::new(());

fn locked() -> MutexGuard<'static, ()> {
    FILE.lock().unwrap_or_else(|poison| poison.into_inner())
}

/// A missing file is "never set"; an unreadable one is an error, never a rule that is on.
fn read(path: &Path) -> Result<Saved, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => serde_json::from_str(&text).map_err(|e| format!("The cleanup rule is damaged: {e}")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Saved::default()),
        Err(e) => Err(format!("The cleanup rule can't be read: {e}")),
    }
}

fn load(path: &Path) -> Result<Saved, String> {
    let _held = locked();
    read(path)
}

/// Read, change, write under one lock: a look never overwrites a rule saved meanwhile.
fn update(path: &Path, change: impl FnOnce(&mut Saved)) -> Result<Saved, String> {
    let _held = locked();
    let mut saved = read(path)?;
    change(&mut saved);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(&saved).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, path).map_err(|e| e.to_string())?;
    Ok(saved)
}

// ---------------------------------------------------------------- what goes

/// One thing the preview offers.
#[derive(Clone, Debug, PartialEq)]
struct Candidate {
    id: String,
    name: String,
    piece: Piece,
    /// What removing it alone frees; None = not measured.
    bytes: Option<u64>,
    unused_s: u64,
}

/// The preview's removable images, build cache and leftovers. `preview_cleanup` keeps volumes
/// and backups already; anything else is left out here too.
fn candidates(preview: &Preview, unused: &BTreeMap<String, u64>, now: u64) -> Vec<Candidate> {
    preview
        .remove
        .iter()
        .filter_map(|(id, name, _)| {
            let size = preview.sizes.get(name)?;
            matches!(size.piece, Piece::Image | Piece::BuildCache | Piece::Artifact).then(|| Candidate {
                id: id.clone(),
                name: name.clone(),
                piece: size.piece,
                bytes: size.unique,
                unused_s: now.saturating_sub(unused.get(id).copied().unwrap_or(now)),
            })
        })
        .collect()
}

/// Dates what is unused now and forgets what is used again or gone. What is in a machine that
/// sleeps (`disk` doesn't cover it) keeps its date.
fn observe(unused: &mut BTreeMap<String, u64>, preview: &Preview, disk: &dyn Disk, now: u64) {
    let offered: BTreeSet<&String> = preview.remove.iter().map(|(id, _, _)| id).collect();
    unused.retain(|id, _| offered.contains(id) || !disk.covers(id));
    for id in offered {
        unused.entry(id.clone()).or_insert(now);
    }
}

/// What images, cache and leftovers take, each layer once. A size nobody measured is left out,
/// so the size rule removes too little rather than too much.
fn used_bytes(disk: &dyn Disk) -> Result<u64, String> {
    let items = disk.items(usize::MAX).map_err(|e| e.to_string())?;
    let mut layers: BTreeMap<&str, u64> = BTreeMap::new();
    let mut rest = 0u64;
    for item in &items {
        match item.piece {
            Piece::Image => layers.extend(item.layers.iter().filter_map(|(digest, bytes)| Some((digest.as_str(), (*bytes)?)))),
            Piece::BuildCache | Piece::Artifact => rest = rest.saturating_add(item.bytes.unwrap_or(0)),
            Piece::Volume | Piece::Backup => {}
        }
    }
    Ok(layers.values().fold(rest, |sum, bytes| sum.saturating_add(*bytes)))
}

/// The candidates `rule` takes. `used` is read for the size rule only.
fn due(mut all: Vec<Candidate>, rule: &Rule, used: impl FnOnce() -> Result<u64, String>) -> Result<Vec<Candidate>, String> {
    match rule.mode {
        Mode::Off => Ok(Vec::new()),
        Mode::Age => {
            all.retain(|c| c.unused_s >= if c.piece == Piece::BuildCache { rule.build_hours * 3600 } else { rule.days * DAY });
            Ok(all)
        }
        Mode::Size => {
            let mut over = used()?.saturating_sub(rule.gb * GB);
            all.sort_by_key(|c| std::cmp::Reverse(c.unused_s));
            let mut out = Vec::new();
            for c in all {
                if over == 0 {
                    break;
                }
                // Unmeasured or fully shared: removing it brings the use down by nothing known.
                let Some(bytes) = c.bytes.filter(|b| *b > 0) else { continue };
                over = over.saturating_sub(bytes);
                out.push(c);
            }
            Ok(out)
        }
    }
}

// ---------------------------------------------------------------- one look

/// One look: dates what is unused, and once a day removes what the rule takes. None: nothing
/// was removed (off, asleep, a job runs, done today, nothing due).
fn run(path: &Path, disk: &dyn Disk, index: &Index, busy: &dyn Fn() -> bool, now: u64) -> Result<Option<Last>, String> {
    let rule = load(path)?.rule();
    if rule.mode == Mode::Off || disk.state() != EngineState::Ready || busy() {
        return Ok(None);
    }
    let templates = super::templates::protect();
    let preview = storage::preview_cleanup(disk, index, &templates)?;
    let saved = update(path, |s| observe(&mut s.unused, &preview, disk, now))?;
    if saved.last.as_ref().is_some_and(|last| now.saturating_sub(last.at) < DAY) {
        return Ok(None);
    }
    let going = due(candidates(&preview, &saved.unused, now), &rule, || used_bytes(disk))?;
    // The listing takes a while: a rule changed or a job started meanwhile stops it here.
    if going.is_empty() || busy() || load(path)?.rule() != rule {
        return Ok(None);
    }
    let picked: BTreeSet<&str> = going.iter().map(|c| c.id.as_str()).collect();
    let protect = preview.remove.iter().filter(|(id, _, _)| !picked.contains(id.as_str())).map(|(id, _, _)| (id.clone(), "not due yet".to_string())).chain(templates).collect();
    let last = match storage::apply_cleanup(Actor::LocalPerson, &preview.id, disk, index, &protect) {
        Ok(done) => Last {
            at: now,
            count: done.removed.len(),
            removed: done.removed.into_iter().take(MAX_LISTED).collect(),
            failed: done.failed.into_iter().map(|(name, why)| format!("{name}: {why}")).take(MAX_LISTED).collect(),
            freed_mb: done.store_freed.map(|b| b / MIB),
            error: String::new(),
        },
        // Recorded too, so a cleanup that can't run is tried once a day, not every hour.
        Err(error) => Last { at: now, error, ..Last::default() },
    };
    update(path, |s| s.last = Some(last.clone()))?;
    Ok(Some(last))
}

fn said(last: &Last) -> String {
    if !last.error.is_empty() {
        return format!("Cleanup on its own didn't run: {}", last.error);
    }
    let freed = last.freed_mb.map_or(String::new(), |mb| format!(", {mb} MB freed"));
    let failed = if last.failed.is_empty() { String::new() } else { format!(", {} couldn't be removed", last.failed.len()) };
    format!("Cleanup on its own: {} removed{freed}{failed}", last.count)
}

/// A job of any chat, a tab action or an image run is under way.
fn jobs_run() -> bool {
    use super::operations::JobState;
    super::active_container_runs() > 0
        || super::tab_jobs_kept().iter().any(|job| job["state"] == "running")
        || super::project_services::operations().list_all().iter().any(|job| matches!(job.state, JobState::Queued | JobState::Running))
}

fn look() {
    // Off (the default) costs one small file read: no engine is asked anything.
    if !load(&path()).is_ok_and(|saved| saved.rule().mode != Mode::Off) {
        return;
    }
    let Some(disk) = storage::production_disk() else { return };
    let out = Index::load(&resources::index_path()).and_then(|index| run(&path(), &disk, &index, &jobs_run, now_secs()));
    match out {
        Ok(Some(last)) => {
            let ok = last.error.is_empty() && last.failed.is_empty();
            events::store().append("sandbox-tab", "cleanup", Draft { service: "cleanup".into(), kind: events::Kind::Operation, action: "cleanup".into(), ok: Some(ok), detail: json!({"message": said(&last)}), ..Draft::default() });
        }
        Ok(None) => {}
        Err(why) => tracing::debug!(%why, "the cleanup rule didn't run"),
    }
}

/// Starts the hourly look. Called once from the sandbox's start-up; it only sets a timer.
pub fn start() {
    let Ok(rt) = tokio::runtime::Handle::try_current() else { return };
    rt.spawn(async {
        tokio::time::sleep(FIRST_LOOK).await;
        loop {
            let _ = tokio::task::spawn_blocking(look).await;
            tokio::time::sleep(LOOK_EVERY).await;
        }
    });
}

// ---------------------------------------------------------------- the tab

/// The rule the page sent, over the start numbers for what it left out.
fn checked(rule: &Value) -> Result<Rule, String> {
    let start = start_rule(disk_gb());
    let mode = match rule["mode"].as_str() {
        Some("off") => Mode::Off,
        Some("age") => Mode::Age,
        Some("size") => Mode::Size,
        _ => return Err("A cleanup rule is off, by age or by size.".into()),
    };
    let number = |key: &str, default: u64, most: u64, what: &str| match &rule[key] {
        Value::Null => Ok(default),
        value => value.as_u64().filter(|n| (1..=most).contains(n)).ok_or_else(|| format!("{what} must be a whole number from 1 to {most}.")),
    };
    Ok(Rule {
        mode,
        days: number("days", start.days, 3650, "The days")?,
        build_hours: number("build_hours", start.build_hours, 8760, "The build cache's hours")?,
        gb: number("gb", start.gb, 10_000, "The size in GB")?,
    })
}

/// What `rule` would remove now. Removes nothing; it only dates what is unused.
fn would_go(path: &Path, disk: Option<&dyn Disk>, index: &Index, rule: &Rule, now: u64) -> Result<Value, String> {
    let Some(disk) = disk.filter(|disk| disk.state() == EngineState::Ready) else {
        return Ok(json!({"ok": true, "awake": false, "count": 0, "items": [], "total_mb": 0, "unmeasured": 0}));
    };
    let preview = storage::preview_cleanup(disk, index, &super::templates::protect())?;
    let saved = update(path, |s| observe(&mut s.unused, &preview, disk, now))?;
    let going = due(candidates(&preview, &saved.unused, now), rule, || used_bytes(disk))?;
    let items: Vec<Value> = going
        .iter()
        .take(MAX_LISTED)
        .map(|c| {
            let kind = match c.piece {
                Piece::Image => "image",
                Piece::BuildCache => "build_cache",
                _ => "cache",
            };
            json!({"id": c.id, "name": c.name, "kind": kind, "size_mb": c.bytes.map(|b| b / MIB), "unused_days": c.unused_s / DAY})
        })
        .collect();
    let total: u64 = going.iter().filter_map(|c| c.bytes).sum();
    let unmeasured = going.iter().filter(|c| c.bytes.is_none()).count();
    Ok(json!({"ok": true, "awake": true, "count": going.len(), "items": items, "total_mb": total / MIB, "unmeasured": unmeasured}))
}

fn shown(saved: &Saved) -> Value {
    json!({"ok": true, "rule": saved.rule(), "start": start_rule(disk_gb()), "last": saved.last})
}

/// `sandbox_schedule(action, rule)`: `get`, `set` (saves the rule) or `preview` (what it would
/// remove now; without a rule, the saved one).
fn answer(path: &Path, args: &Fields, preview: impl FnOnce(&Rule) -> Result<Value, String>) -> Value {
    let action = args.get("action").and_then(Value::as_str).unwrap_or_default();
    let sent = args.get("rule").filter(|rule| !rule.is_null());
    let out = match (action, sent) {
        ("get", _) => load(path).map(|saved| shown(&saved)),
        ("set", Some(rule)) => match checked(rule) {
            Ok(rule) => update(path, |s| s.rule = Some(rule)).map(|saved| shown(&saved)),
            Err(why) => return refusal("invalid", why, None),
        },
        ("preview", Some(rule)) => match checked(rule) {
            Ok(rule) => preview(&rule),
            Err(why) => return refusal("invalid", why, None),
        },
        ("preview", None) => load(path).and_then(|saved| preview(&saved.rule())),
        _ => return refusal("invalid", format!("'{action}' is not a cleanup action (get, set with a rule, or preview); nothing changed."), None),
    };
    out.unwrap_or_else(|why| refusal("unavailable", why, Some("Try again.")))
}

/// The tab's calls; `name` is the panel method.
pub async fn tab(_api: Arc<Api>, _name: &'static str, args: Fields) -> Value {
    tokio::task::spawn_blocking(move || {
        answer(&path(), &args, |rule| {
            let disk = storage::production_disk();
            let index = Index::load(&resources::index_path())?;
            would_go(&path(), disk.as_ref().map(|d| d as &dyn Disk), &index, rule, now_secs())
        })
    })
    .await
    .unwrap_or_else(|error| refusal("unknown", error.to_string(), None))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::storage::{Item, Usage};
    use crate::sandbox::vm::contracts::VmResult;
    use std::cell::{Cell, RefCell};

    struct Fake {
        state: EngineState,
        items: RefCell<Vec<Item>>,
        listed: Cell<u32>,
    }

    impl Disk for Fake {
        fn engine_id(&self) -> String {
            "vm-1".into()
        }
        fn state(&self) -> EngineState {
            self.state.clone()
        }
        fn ducky_machine(&self) -> bool {
            true
        }
        fn items(&self, limit: usize) -> VmResult<Vec<Item>> {
            self.listed.set(self.listed.get() + 1);
            Ok(self.items.borrow().iter().take(limit).cloned().collect())
        }
        fn usage(&self) -> Usage {
            Usage { store: Some(self.items.borrow().iter().filter_map(|i| i.bytes).sum()), ..Usage::default() }
        }
        fn remove(&self, item: &Item) -> VmResult<()> {
            self.items.borrow_mut().retain(|i| i.id != item.id);
            Ok(())
        }
    }

    fn item(id: &str, piece: Piece, gb: u64) -> Item {
        Item { id: id.into(), name: id.into(), piece, token: None, layers: vec![], bytes: Some(gb * GB), users: vec![], done: true }
    }

    fn disk(items: Vec<Item>) -> Fake {
        Fake { state: EngineState::Ready, items: RefCell::new(items), listed: Cell::new(0) }
    }

    fn left(disk: &Fake) -> Vec<String> {
        disk.items.borrow().iter().map(|i| i.id.clone()).collect()
    }

    /// A state file and an empty resource index in a folder of their own.
    fn place(tag: &str) -> (PathBuf, Index) {
        let dir = std::env::temp_dir().join(format!("ducky-schedule-{tag}-{}", crate::api::uuid4()));
        std::fs::create_dir_all(&dir).unwrap();
        (dir.join("schedule.json"), Index::load(&dir.join("index.json")).unwrap())
    }

    fn turn_on(path: &Path, mode: Mode, days: u64, gb: u64) {
        update(path, |s| s.rule = Some(Rule { mode, days, build_hours: 48, gb })).unwrap();
    }

    const NOW: u64 = 1_800_000_000;
    const FREE: &dyn Fn() -> bool = &|| false;

    fn args(value: Value) -> Fields {
        value.as_object().cloned().unwrap()
    }

    #[test]
    fn off_by_default() {
        let (path, index) = place("off");
        let disk = disk(vec![item("old", Piece::Artifact, 1)]);
        assert_eq!(load(&path).unwrap().rule().mode, Mode::Off);
        assert_eq!(run(&path, &disk, &index, FREE, NOW).unwrap(), None);
        assert_eq!(run(&path, &disk, &index, FREE, NOW + 400 * DAY).unwrap(), None);
        assert_eq!((disk.listed.get(), left(&disk)), (0, vec!["old".to_string()]), "off asks the engine nothing");
        let shown = answer(&path, &args(json!({"action": "get"})), |_| unreachable!());
        assert_eq!((&shown["rule"]["mode"], &shown["last"]), (&json!("off"), &Value::Null));
        // A damaged file is an error, never a rule that is on.
        std::fs::write(&path, "{").unwrap();
        assert!(run(&path, &disk, &index, FREE, NOW).is_err());
    }

    #[test]
    fn a_volume_is_never_a_candidate() {
        for (mode, gb) in [(Mode::Age, 20), (Mode::Size, 1)] {
            let (path, index) = place("volume");
            turn_on(&path, mode, 14, gb);
            let disk = disk(vec![item("data", Piece::Volume, 30), item("backup", Piece::Backup, 30), item("left", Piece::Artifact, 3)]);
            assert_eq!(run(&path, &disk, &index, FREE, NOW - 15 * DAY).unwrap().map(|l| l.count), if mode == Mode::Size { Some(1) } else { None });
            run(&path, &disk, &index, FREE, NOW).unwrap();
            assert_eq!(left(&disk), ["data", "backup"], "{mode:?}");
        }
        // Not even when a preview names one.
        let (_, index) = place("volume-preview");
        let mut preview = storage::preview_cleanup(&disk(vec![item("data", Piece::Volume, 30)]), &index, &BTreeMap::new()).unwrap();
        preview.remove.push(("data".into(), "data".into(), "fp".into()));
        assert!(candidates(&preview, &BTreeMap::new(), NOW).is_empty());
    }

    #[test]
    fn a_sleeping_vm_is_not_woken() {
        let (path, index) = place("asleep");
        turn_on(&path, Mode::Age, 1, 20);
        let mut disk = disk(vec![item("left", Piece::Artifact, 1)]);
        disk.state = EngineState::Sleeping;
        assert_eq!(run(&path, &disk, &index, FREE, NOW).unwrap(), None);
        let shown = would_go(&path, Some(&disk), &index, &load(&path).unwrap().rule(), NOW).unwrap();
        assert_eq!((&shown["awake"], disk.listed.get()), (&json!(false), 0), "a sleeping engine is asked for nothing");
        assert!(include_str!("cleanup_schedule.rs").split("mod tests").next().unwrap().contains("storage::production_disk()"), "None unless the engine is ready");
    }

    #[test]
    fn the_start_numbers_fit_the_disk() {
        let big = start_rule(64);
        assert_eq!((big.mode, big.build_hours, big.days, big.gb), (Mode::Off, 48, 60, 20));
        assert_eq!(start_rule(20).gb, 10, "20 GB on a 20 GB disk would never run");
        assert_eq!(start_rule(12).gb, 6);
        assert_eq!(start_rule(1).gb, 1);
        assert_eq!(checked(&json!({"mode": "size"})).unwrap().gb, start_rule(disk_gb()).gb);
        for bad in [json!({"mode": "always"}), json!({"mode": "age", "days": 0}), json!({"mode": "size", "gb": -4}), Value::Null] {
            assert!(checked(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn age_counts_from_when_it_was_first_seen_unused() {
        let (path, index) = place("age");
        turn_on(&path, Mode::Age, 14, 20);
        let disk = disk(vec![item("left", Piece::Artifact, 2), item("cache", Piece::BuildCache, 1)]);
        assert_eq!(run(&path, &disk, &index, FREE, NOW).unwrap(), None, "just seen");
        disk.items.borrow_mut().push(item("newer", Piece::Artifact, 1));
        let first = run(&path, &disk, &index, FREE, NOW + 2 * DAY).unwrap().unwrap();
        assert_eq!(first.removed, ["cache"], "build cache goes after 48 hours");
        // Used in between: its age starts again.
        disk.items.borrow_mut()[0].users = vec!["web".into()];
        run(&path, &disk, &index, FREE, NOW + 10 * DAY).unwrap();
        disk.items.borrow_mut()[0].users.clear();
        assert_eq!(run(&path, &disk, &index, FREE, NOW + 15 * DAY).unwrap(), None);
        assert_eq!(run(&path, &disk, &index, FREE, NOW + 16 * DAY).unwrap().unwrap().removed, ["newer"]);
        assert_eq!(left(&disk), ["left"]);
        assert_eq!(load(&path).unwrap().last.unwrap().at, NOW + 16 * DAY);
    }

    #[test]
    fn the_size_rule_takes_the_oldest_until_it_fits() {
        let (path, index) = place("size");
        turn_on(&path, Mode::Off, 60, 5);
        let disk = disk(vec![item("a", Piece::Artifact, 3)]);
        let size = Rule { mode: Mode::Size, days: 60, build_hours: 48, gb: 5 };
        would_go(&path, Some(&disk), &index, &size, NOW).unwrap();
        disk.items.borrow_mut().push(item("b", Piece::Artifact, 3));
        let shown = would_go(&path, Some(&disk), &index, &size, NOW + DAY).unwrap();
        assert_eq!((&shown["count"], &shown["items"][0]["id"]), (&json!(1), &json!("a")));
        assert_eq!(left(&disk).len(), 2, "a preview removes nothing");
        turn_on(&path, Mode::Size, 60, 5);
        assert_eq!(run(&path, &disk, &index, FREE, NOW + DAY).unwrap().unwrap().removed, ["a"]);
        assert_eq!(run(&path, &disk, &index, FREE, NOW + 3 * DAY).unwrap(), None, "it fits now");
    }

    #[test]
    fn once_a_day_and_never_while_a_job_runs() {
        let (path, index) = place("daily");
        turn_on(&path, Mode::Size, 60, 1);
        let disk = disk(vec![item("a", Piece::Artifact, 3)]);
        assert_eq!(run(&path, &disk, &index, &|| true, NOW).unwrap(), None);
        assert_eq!(left(&disk), ["a"]);
        assert!(run(&path, &disk, &index, FREE, NOW).unwrap().is_some());
        disk.items.borrow_mut().push(item("b", Piece::Artifact, 3));
        assert_eq!(run(&path, &disk, &index, FREE, NOW + DAY - 1).unwrap(), None);
        assert_eq!(run(&path, &disk, &index, FREE, NOW + DAY).unwrap().unwrap().removed, ["b"]);
    }

    #[test]
    fn the_page_saves_a_rule_and_an_unknown_action_changes_nothing() {
        let (path, _) = place("tab");
        let set = answer(&path, &args(json!({"action": "set", "rule": {"mode": "age", "days": 14}})), |_| unreachable!());
        assert_eq!((&set["ok"], &set["rule"]["days"], &set["rule"]["build_hours"]), (&json!(true), &json!(14), &json!(48)));
        assert_eq!(answer(&path, &args(json!({"action": "nope"})), |_| unreachable!())["code"], "invalid");
        assert_eq!(answer(&path, &args(json!({"action": "set"})), |_| unreachable!())["code"], "invalid");
        assert_eq!(load(&path).unwrap().rule().days, 14);
        let seen = Cell::new(0);
        answer(&path, &args(json!({"action": "preview"})), |rule| {
            seen.set(rule.days);
            Ok(json!({"ok": true}))
        });
        assert_eq!(seen.get(), 14, "no rule sent: the saved one");
    }
}
