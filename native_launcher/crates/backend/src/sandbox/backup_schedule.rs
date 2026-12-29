//! Backs up a volume by itself, every day or every week, and keeps the last few. Off until the
//! person turns it on for that volume on the Volumes page.
//!
//! A scheduled backup goes the way of one made by hand (`backup::preflight`, `export_volume`,
//! `verify`) and its manifest says the clock made it (`Manifest::scheduled`). Only such
//! backups, and only once a newer one is verified, are ever removed here.
//!
//! - Due from the first midnight after the last one (a week: the seventh). Days with the PC off
//!   or the VM asleep make one backup, not one each; a sleeping VM is never woken.
//! - What is copied is never written meanwhile, as by hand: a volume in use waits, unless the
//!   person chose that Ducky stops its users for the copy. They run again right after it, or at
//!   the next look when Ducky ended in between.
//! - A failure removes nothing, is tried again after an hour and at most three times a day.

#![allow(clippy::disallowed_methods)] // sync file code: the async callers wrap it in spawn_blocking

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use super::backup::{self, Backup, Consistency, Crew, Limits, Restoring, Source, VolumeIo};
use super::compose_preview::now_secs;
use super::containers;
use super::events::{self, Draft};
use super::health_watch::{self, Running};
use super::notices;
use super::panel::{arg, refusal};
use super::tab::data::{all_backups, backup_id, backups_dir, new_backup_id};
use super::vm::{EngineState, Health as _};
use super::volumes::{User, Volume, VolumeKey};
use crate::api::Api;

type Fields = Map<String, Value>;

const HOUR: u64 = 3600;
const DAY: u64 = 86_400;
/// The VM is awake for minutes at a time, so an hourly look would miss it day after day.
const LOOK_EVERY: Duration = Duration::from_secs(300);
const TRIES_A_DAY: usize = 3;
const KEEP: u64 = 7;
const MOST_KEPT: u64 = 30;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Every {
    #[default]
    Off,
    Day,
    Week,
}

impl Every {
    fn days(self) -> Option<u64> {
        match self {
            Every::Off => None,
            Every::Day => Some(1),
            Every::Week => Some(7),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rule {
    pub every: Every,
    /// How many of its own backups stay.
    pub keep: u64,
    /// Stop what uses the volume for the copy, and start it again.
    pub stop: bool,
}

impl Default for Rule {
    fn default() -> Self {
        Rule { every: Every::Off, keep: KEEP, stop: false }
    }
}

/// The last backup the clock made.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Last {
    pub at: u64,
    pub id: String,
    pub size_mb: u64,
    /// What was stopped for it; empty = nothing used the volume.
    pub stopped: Vec<String>,
    /// What didn't start again; "" = all did.
    pub note: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Failed {
    pub at: u64,
    pub why: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Entry {
    key: VolumeKey,
    engine: String,
    rule: Rule,
    /// What the next one is counted from: the last one made, or when it was turned on.
    from: u64,
    #[serde(default)]
    last: Option<Last>,
    #[serde(default)]
    failed: Option<Failed>,
    /// When it was tried in vain, a day back at most, oldest first.
    #[serde(default)]
    tries: Vec<u64>,
    /// Containers stopped for a copy that runs now, or that Ducky's end cut off.
    #[serde(default)]
    down: Vec<String>,
}

impl Entry {
    fn due_at(&self, next_day: NextDay) -> Option<u64> {
        self.rule.every.days().map(|days| next_day(self.from, days))
    }

    /// No new try before this.
    fn rests_until(&self) -> u64 {
        match self.tries.as_slice() {
            [] => 0,
            tries if tries.len() >= TRIES_A_DAY => tries[tries.len() - TRIES_A_DAY] + DAY,
            tries => tries[tries.len() - 1] + HOUR,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Saved {
    #[serde(default)]
    volumes: Vec<Entry>,
}

impl Saved {
    fn entry(&self, key: &VolumeKey) -> Option<&Entry> {
        self.volumes.iter().find(|e| e.key == *key)
    }

    fn entry_mut(&mut self, key: &VolumeKey) -> Option<&mut Entry> {
        self.volumes.iter_mut().find(|e| e.key == *key)
    }

    fn has_work(&self) -> bool {
        self.volumes.iter().any(|e| e.rule.every != Every::Off || !e.down.is_empty())
    }
}

fn path() -> PathBuf {
    crate::app_data_dir().join("sandbox-backup-schedule.json")
}

static FILE: Mutex<()> = Mutex::new(());

fn locked() -> MutexGuard<'static, ()> {
    FILE.lock().unwrap_or_else(|poison| poison.into_inner())
}

/// A missing file is "never set"; an unreadable one is an error, never a rule that is on.
fn read(path: &Path) -> Result<Saved, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => serde_json::from_str(&text).map_err(|e| format!("The backup schedule is damaged: {e}")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Saved::default()),
        Err(e) => Err(format!("The backup schedule can't be read: {e}")),
    }
}

fn load(path: &Path) -> Result<Saved, String> {
    let _held = locked();
    read(path)
}

/// Read, change, write under one lock: a backup that took an hour never overwrites a rule saved
/// meanwhile. Nothing changed, nothing written.
fn update(path: &Path, change: impl FnOnce(&mut Saved)) -> Result<Saved, String> {
    let _held = locked();
    let before = read(path)?;
    let mut saved = before.clone();
    change(&mut saved);
    if saved == before {
        return Ok(saved);
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(&saved).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, path).map_err(|e| e.to_string())?;
    Ok(saved)
}

// ---------------------------------------------------------------- the time

/// The midnight that starts the day this many days after a moment's own day.
type NextDay<'a> = &'a dyn Fn(u64, u64) -> u64;

/// By this PC's clock, summer time included.
fn next_midnight(from: u64, days: u64) -> u64 {
    let read = || -> rusqlite::Result<i64> {
        rusqlite::Connection::open_in_memory()?.query_row(
            "SELECT CAST(strftime('%s', ?1, 'unixepoch', 'localtime', 'start of day', ?2, 'utc') AS INTEGER)",
            rusqlite::params![i64::try_from(from).unwrap_or(0), format!("+{days} days")],
            |row| row.get(0),
        )
    };
    read().ok().and_then(|at| u64::try_from(at).ok()).unwrap_or(from + days * DAY)
}

// ---------------------------------------------------------------- one at a time

/// None = no scheduled backup runs; else the volume at work, once there is one.
static TURN: Mutex<Option<Option<VolumeKey>>> = Mutex::new(None);

fn turn() -> MutexGuard<'static, Option<Option<VolumeKey>>> {
    TURN.lock().unwrap_or_else(|poison| poison.into_inner())
}

/// The one place at work, until it is dropped.
struct Turn(());

impl Turn {
    fn take(key: Option<VolumeKey>) -> Option<Turn> {
        let mut now = turn();
        now.is_none().then(|| {
            *now = Some(key);
            Turn(())
        })
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        *turn() = None;
    }
}

fn running(key: &VolumeKey) -> bool {
    matches!(&*turn(), Some(Some(at)) if at == key)
}

// ---------------------------------------------------------------- one backup

/// The disk watch's place for a backup; the flag ends the copy.
type Hold<'a> = &'a dyn Fn(&str, Arc<AtomicBool>) -> Result<Option<Running>, String>;

/// What a backup needs of this PC. Production is [`work`]; tests use a false one.
struct Pc<'a> {
    io: &'a dyn VolumeIo,
    crew: &'a dyn Crew,
    /// The volume as recorded now; it follows a switch to a restored copy.
    find: &'a dyn Fn(&VolumeKey) -> Option<Volume>,
    size: &'a dyn Fn(&Volume) -> u64,
    dir_of: &'a dyn Fn(&str) -> PathBuf,
    free: &'a dyn Fn(&Path) -> u64,
    forbidden: &'a [PathBuf],
    now: &'a dyn Fn() -> u64,
    next_day: NextDay<'a>,
    hold: Hold<'a>,
    /// Says which volume is at work.
    at: &'a dyn Fn(&VolumeKey),
    /// The machine with this volume runs. One that sleeps is left asleep, its volumes for later.
    awake: &'a dyn Fn(&VolumeKey) -> bool,
}

/// How one volume's turn ended.
struct Done {
    key: VolumeKey,
    seconds: f64,
    out: Result<Last, String>,
    /// The last try of the day.
    gave_up: bool,
}

/// One look: every due volume in a machine that is awake, in turn, or only `only`, due or not.
fn run(path: &Path, pc: &Pc, only: Option<&VolumeKey>) -> Result<Vec<Done>, String> {
    let before = load(path)?;
    for e in before.volumes.iter().filter(|e| !e.down.is_empty() && (pc.awake)(&e.key)) {
        // Ducky ended while they were stopped. Tried once: one that is gone never starts.
        if let Err(why) = start_again(path, pc, &e.key, &e.down) {
            tracing::warn!(%why, "stopped for a backup and still down");
        }
        update(path, |s| s.entry_mut(&e.key).into_iter().for_each(|e| e.down.clear()))?;
    }
    // Deleted, by the index and by the engine: an index that lost its records forgets no rule.
    let gone: Vec<&VolumeKey> = before.volumes.iter().filter(|e| (pc.find)(&e.key).is_none() && pc.io.exists(&e.engine) == Ok(false)).map(|e| &e.key).collect();
    let now = (pc.now)();
    let saved = update(path, |s| {
        s.volumes.retain(|e| !gone.contains(&&e.key));
        for e in &mut s.volumes {
            // The clock was set back: counted from now, or nothing would be due until then.
            e.from = e.from.min(now);
            e.tries.retain(|at| *at <= now && now - *at < DAY);
        }
    })?;
    let due = |e: &&Entry| match only {
        Some(key) => e.key == *key,
        None => e.due_at(pc.next_day).is_some_and(|at| at <= now) && e.rests_until() <= now,
    };
    let mut all = Vec::new();
    for key in saved.volumes.iter().filter(due).map(|e| &e.key) {
        // The one before it may have taken an hour: what counts is the rule of now.
        let Some(e) = load(path)?.entry(key).filter(|e| e.rule.every != Every::Off).cloned() else { continue };
        let Some(v) = (pc.find)(key).filter(|_| (pc.awake)(key)) else { continue };
        (pc.at)(key);
        let began = Instant::now();
        let out = make(path, pc, &v, &e.rule);
        let at = (pc.now)();
        let after = update(path, |s| {
            let Some(e) = s.entry_mut(key) else { return };
            match &out {
                Ok(last) => {
                    (e.from, e.last, e.failed) = (at, Some(last.clone()), None);
                    e.tries.clear();
                }
                Err(why) => {
                    e.failed = Some(Failed { at, why: why.clone() });
                    e.tries.push(at);
                }
            }
        })?;
        let e = after.entry(key).unwrap_or(&e);
        if let Ok(last) = &out {
            remove_old(&(pc.dir_of)(&key.chat), key, &last.id, e.rule.keep);
        }
        all.push(Done { key: key.clone(), seconds: began.elapsed().as_secs_f64(), gave_up: out.is_err() && e.tries.len() == TRIES_A_DAY, out });
    }
    Ok(all)
}

fn make(path: &Path, pc: &Pc, v: &Volume, rule: &Rule) -> Result<Last, String> {
    let name = &v.key.name;
    let _mine = Restoring::begin(&v.engine).ok_or_else(|| format!("{name} is being restored."))?;
    let users: Vec<User> = pc.crew.users(&v.engine)?.into_iter().filter(|u| u.running).collect();
    let names: Vec<String> = users.iter().map(backup::user_name).collect();
    if !users.is_empty() && !rule.stop {
        return Err(format!("{} uses it. Stop that, or let Ducky stop it for the backup.", names.join(", ")));
    }
    let source = Source { chat: v.key.chat.clone(), project: v.key.project.clone(), name: name.clone(), engine: v.engine.clone() };
    let dir = (pc.dir_of)(&v.key.chat);
    let size = (pc.size)(v);
    let check = || backup::preflight(pc.io, &source, size, (pc.free)(&dir), &dir, pc.forbidden, Consistency::WritersStopped);
    // Before anything stops.
    let room = check()?;
    if room.free_bytes < room.needed_bytes {
        return Err(format!("Not enough space: it needs {}, and {} are free.", health_watch::size(room.needed_bytes), health_watch::size(room.free_bytes)));
    }
    let end = Arc::new(AtomicBool::new(false));
    let held = (pc.hold)(name, Arc::clone(&end))?;
    let down: Vec<String> = users.iter().map(|u| u.container.clone()).collect();
    if !down.is_empty() {
        update(path, |s| s.entry_mut(&v.key).into_iter().for_each(|e| e.down.clone_from(&down)))?;
    }
    let stopped = users.iter().zip(&names).try_for_each(|(user, name)| pc.crew.stop(user).map_err(|why| format!("{name} did not stop: {why}.")));
    let started = (pc.now)();
    let made = stopped.and_then(|()| check()).and_then(|mut plan| {
        plan.scheduled = true;
        backup::export_volume(pc.io, &plan, &new_backup_id(v, started), started, &Limits::default(), &mut |_| held.iter().for_each(Running::beat), &end)
    });
    // Whatever became of the copy, and before it is read back: that takes as long again.
    let note = if down.is_empty() { String::new() } else { start_again(path, pc, &v.key, &down).err().unwrap_or_default() };
    let checked = made.and_then(|made| backup::verify(&made.manifest_path, &Limits::default()).inspect_err(|_| remove(&made.manifest_path)));
    match checked {
        Ok(Backup { manifest, .. }) => Ok(Last { at: (pc.now)(), id: backup_id(&manifest), size_mb: manifest.archive_bytes / (1024 * 1024), stopped: names, note }),
        Err(why) => {
            let why = if held.as_ref().is_some_and(Running::stopped) { "The disk is nearly full, so it was stopped.".to_string() } else { why };
            Err([why, note].into_iter().filter(|part| !part.is_empty()).collect::<Vec<_>>().join(" "))
        }
    }
}

/// Starts what was stopped for a copy, by container name; what stays down is named and kept for
/// the next look.
fn start_again(path: &Path, pc: &Pc, key: &VolumeKey, down: &[String]) -> Result<(), String> {
    let mut failed: Vec<(String, String)> = Vec::new();
    for container in down {
        if let Err(why) = pc.crew.start(&User { container: container.clone(), ..User::default() }) {
            failed.push((container.clone(), why));
        }
    }
    let left: Vec<String> = failed.iter().map(|(container, _)| container.clone()).collect();
    update(path, |s| s.entry_mut(key).into_iter().for_each(|e| e.down.clone_from(&left)))?;
    if failed.is_empty() {
        return Ok(());
    }
    Err(failed.iter().map(|(container, why)| format!("{container} did not start again: {why}.")).collect::<Vec<_>>().join(" "))
}

/// Of this schedule's own backups `keep` stay, the one just made (`newest`) among them whatever
/// the clock said when the others were made. One made by hand is never touched.
fn remove_old(dir: &Path, key: &VolumeKey, newest: &str, keep: u64) {
    let mut own: Vec<(u64, PathBuf)> = all_backups(dir)
        .into_iter()
        .filter(|(_, m)| m.scheduled && !m.protected && m.source.chat == key.chat && m.source.project == key.project && m.source.name == key.name && backup_id(m) != newest)
        .map(|(path, m)| (m.created, path))
        .collect();
    own.sort_by(|a, b| b.cmp(a));
    for (_, path) in own.into_iter().skip(usize::try_from(keep.saturating_sub(1)).unwrap_or(usize::MAX)) {
        remove(&path);
    }
}

/// The manifest first: a backup is there only while its manifest is.
fn remove(manifest: &Path) {
    let archive = manifest.to_string_lossy().strip_suffix(".manifest.json").map(|stem| PathBuf::from(format!("{stem}.tar")));
    match std::fs::remove_file(manifest) {
        Ok(()) => archive.into_iter().for_each(|archive| drop(std::fs::remove_file(archive))),
        Err(why) => tracing::warn!(%why, "an old scheduled backup stays"),
    }
}

// ---------------------------------------------------------------- this PC

/// Any machine is; which volume can be copied is asked again for each ([`has_awake`]).
fn awake() -> bool {
    super::vm::every_vm().iter().any(|(_, vm)| vm.state() == EngineState::Ready)
}

/// The machine that has `chat`'s volumes is awake.
fn has_awake(chat: &str) -> bool {
    super::vm::production_for(chat).is_some_and(|engine| engine.state() == EngineState::Ready)
}

/// This thread, and what it starts, only take what the PC has left over.
fn stand_back() {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_MODE_BACKGROUND_BEGIN};
        // SAFETY: the calling thread's own pseudo handle.
        unsafe { SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_BEGIN) };
    }
    #[cfg(target_os = "linux")]
    {
        // SAFETY: no arguments, never fails. On Linux a thread's id is a priority's own target,
        // and the programs it starts take its niceness over.
        crate::proc::set_low_priority(i64::from(unsafe { libc::gettid() }));
    }
}

/// Podman at idle priority: on Windows a program doesn't take its starter's thread priority.
fn quiet_podman(podman: &super::vm::engine::EngineCmd, args: &[&str]) -> std::process::Command {
    #[allow(unused_mut)]
    let mut cmd = podman.command(args);
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(&mut cmd, 0x0800_0000 | 0x0000_0040); // CREATE_NO_WINDOW | IDLE_PRIORITY_CLASS
    cmd
}

/// [`run`] on this PC, on a thread of its own that ends with it.
fn work(turn: Turn, only: Option<VolumeKey>) {
    let Ok(store) = containers::live_volumes() else { return };
    // Every machine that is awake stays so until the last copy is made.
    let ready: Vec<_> = super::vm::every_vm().into_iter().filter(|(_, vm)| vm.state() == EngineState::Ready).collect();
    if ready.is_empty() {
        return;
    }
    let _awake: Vec<_> = ready.iter().map(|(_, vm)| vm.engine().hold()).collect();
    let io = backup::MachineIo(|machine: &super::vm::Machine| {
        let podman = ready.iter().find(|(there, _)| there == machine)?.1.podman();
        Some(backup::PodmanIo { podman: Box::new(move |args: &[&str]| quiet_podman(&podman, args)) })
    });
    let find = |key: &VolumeKey| store.list(&key.chat).into_iter().find(|v| v.key == *key);
    let pc = Pc {
        io: &io,
        crew: &backup::LiveCrew,
        find: &find,
        // One nobody has looked at yet is measured, so the room for it is known.
        size: &|v| {
            v.size.unwrap_or_else(|| {
                super::storage::measure_sizes_into(store);
                find(&v.key).and_then(|v| v.size).unwrap_or(0)
            })
        },
        dir_of: &backups_dir,
        free: &super::image_archive::disk_free,
        forbidden: &[super::paths::root()],
        now: &now_secs,
        next_day: &next_midnight,
        hold: &|name, end| {
            health_watch::big_job("backup", name, Box::new(move |_| end.store(true, Ordering::SeqCst)), Box::new(|| {}))
                .map(Some)
                .map_err(|no| no["error"].as_str().unwrap_or("The disk is nearly full.").to_string())
        },
        at: &|key| *self::turn() = Some(Some(key.clone())),
        // One that woke since this look began is the next look's: nothing holds it up here.
        awake: &|key| {
            let machine = super::vm::machine_of(&key.chat);
            ready.iter().any(|(there, vm)| *there == machine && vm.state() == EngineState::Ready)
        },
    };
    stand_back();
    match run(&path(), &pc, only.as_ref()) {
        Ok(all) => all.iter().for_each(tell),
        Err(why) => tracing::warn!(%why, "the backup schedule didn't run"),
    }
    drop(turn);
}

/// The timeline keeps every end. Said aloud: a long one, and that today's tries are used up.
fn tell(done: &Done) {
    let what = format!("Scheduled backup of {}", done.key.name);
    let error = done.out.as_ref().err();
    let text = match &done.out {
        Ok(last) if last.note.is_empty() => format!("{what} is done"),
        Ok(last) => format!("{what} is done, but {}", last.note),
        Err(why) => format!("{what} failed: {why}"),
    };
    events::store().append("sandbox-tab", "backup", Draft { service: done.key.name.clone(), kind: events::Kind::Operation, action: "backup".into(), ok: Some(error.is_none()), detail: json!({"message": text}), ..Draft::default() });
    let stayed_down = done.out.as_ref().is_ok_and(|last| !last.note.is_empty());
    if done.gave_up || stayed_down {
        notices::tell(notices::Notice { chat: done.key.chat.clone(), kind: "backup", text, error: true, ..notices::Notice::default() });
    } else if error.is_none() {
        notices::long_job(&done.key.chat, "backup", &what, done.seconds, None);
    }
    super::inventory::services_changed();
}

fn look() {
    // Nothing on (the default) costs one small file read: no engine is asked anything.
    if !load(&path()).is_ok_and(|saved| saved.has_work()) || !awake() {
        return;
    }
    // A build, a pull or a backup by hand runs: the next look.
    if health_watch::quiet_for().is_none() {
        return;
    }
    let Some(turn) = Turn::take(None) else { return };
    // Its own thread: a priority once given up is not given back on every system.
    if let Ok(thread) = std::thread::Builder::new().name("sandbox-backup-clock".into()).spawn(move || work(turn, None)) {
        let _ = thread.join();
    }
}

/// Starts the look every few minutes. Called once from the sandbox's start-up; it only sets a timer.
pub fn start() {
    let Ok(rt) = tokio::runtime::Handle::try_current() else { return };
    rt.spawn(async {
        loop {
            tokio::time::sleep(LOOK_EVERY).await;
            let _ = tokio::task::spawn_blocking(look).await;
        }
    });
}

// ---------------------------------------------------------------- the tab

/// The rule the page sent, over the present one for what it left out.
fn checked(sent: &Value, now: Rule) -> Result<Rule, String> {
    let every = serde_json::from_value(sent["every"].clone()).map_err(|_| "A volume is backed up every day, every week or not at all (off).")?;
    let keep = match &sent["keep"] {
        Value::Null => now.keep,
        keep => keep.as_u64().filter(|n| (1..=MOST_KEPT).contains(n)).ok_or_else(|| format!("Keep a whole number of backups, from 1 to {MOST_KEPT}."))?,
    };
    let stop = match &sent["stop"] {
        Value::Null => now.stop,
        stop => stop.as_bool().ok_or("Stopping what uses the volume is on or off.")?,
    };
    Ok(Rule { every, keep, stop })
}

/// One volume's schedule as the page reads it.
fn shown(v: &Volume, entry: Option<&Entry>, now: u64, next_day: NextDay, awake: bool) -> Value {
    let due = entry.and_then(|e| e.due_at(next_day));
    json!({
        "volume_id": v.engine,
        "volume": v.key.name,
        "project": v.key.project,
        "chat_id": v.key.chat,
        "rule": entry.map_or_else(Rule::default, |e| e.rule),
        "running": running(&v.key),
        "next": due.map(|at| at.max(entry.map_or(0, Entry::rests_until))),
        "due_since": due.filter(|at| *at <= now),
        "awake": awake,
        "last": entry.and_then(|e| e.last.as_ref()),
        "failed": entry.and_then(|e| e.failed.as_ref()),
    })
}

/// What [`answer`] asks of this PC.
struct Page<'a> {
    volumes: &'a [Volume],
    now: u64,
    next_day: NextDay<'a>,
    /// The machine of this chat's volumes runs.
    awake: &'a dyn Fn(&str) -> bool,
    /// Backs this volume up in the background, or says why not.
    begin: &'a dyn Fn(&VolumeKey) -> Result<(), Value>,
}

/// `sandbox_backup_schedule(action, volume_id, rule)`: `get` (one volume, or every volume that
/// ever had a schedule), `set` (saves the rule) or `try` (makes the scheduled backup now).
fn answer(path: &Path, args: &Fields, page: &Page) -> Value {
    let (action, id) = (arg(args, "action"), arg(args, "volume_id"));
    let sent = args.get("rule").filter(|rule| !rule.is_null());
    if !matches!((action.as_str(), sent), ("get" | "try", _) | ("set", Some(_))) {
        return refusal("invalid", format!("'{action}' is not a schedule action (get, set with a rule, or try); nothing changed."), None);
    }
    let saved = match load(path) {
        Ok(saved) => saved,
        Err(why) => return refusal("unavailable", why, Some("Try again.")),
    };
    let one = |v: &Volume, saved: &Saved| shown(v, saved.entry(&v.key), page.now, page.next_day, (page.awake)(&v.key.chat));
    if action == "get" && id.is_empty() {
        let all: Vec<Value> = page.volumes.iter().filter(|v| saved.entry(&v.key).is_some()).map(|v| one(v, &saved)).collect();
        return json!({"ok": true, "schedules": all});
    }
    let Some(v) = page.volumes.iter().find(|v| v.engine == id) else {
        return refusal("not_found", format!("No volume '{id}' in the Sandbox tab; nothing changed."), None);
    };
    let present = saved.entry(&v.key).map_or_else(Rule::default, |e| e.rule);
    let saved = match (action.as_str(), sent) {
        ("set", Some(sent)) => {
            let rule = match checked(sent, present) {
                Ok(rule) => rule,
                Err(why) => return refusal("invalid", why, None),
            };
            let done = update(path, |s| {
                if s.entry(&v.key).is_none() {
                    s.volumes.push(Entry { key: v.key.clone(), engine: v.engine.clone(), rule: Rule::default(), from: page.now, last: None, failed: None, tries: Vec::new(), down: Vec::new() });
                }
                let Some(e) = s.entry_mut(&v.key) else { return };
                if e.rule.every == Every::Off {
                    e.from = page.now;
                }
                // The person changed something: what failed before is tried afresh.
                (e.rule, e.engine, e.failed) = (rule, v.engine.clone(), None);
                e.tries.clear();
            });
            match done {
                Ok(saved) => saved,
                Err(why) => return refusal("unavailable", why, Some("Try again.")),
            }
        }
        ("try", _) => {
            if present.every == Every::Off {
                return refusal("invalid", format!("{} has no schedule; nothing ran.", v.key.name), Some("Choose every day or every week first."));
            }
            if let Err(no) = (page.begin)(&v.key) {
                return no;
            }
            saved
        }
        _ => saved,
    };
    json!({"ok": true, "schedule": one(v, &saved)})
}

fn begin(key: &VolumeKey) -> Result<(), Value> {
    if !has_awake(&key.chat) {
        return Err(refusal("disconnected", "The Linux machine is asleep; nothing ran.".into(), Some("The backup is made when it runs next, or start it in the Sandbox tab.")));
    }
    let turn = Turn::take(Some(key.clone())).ok_or_else(|| refusal("busy", "Another scheduled backup runs now.".into(), Some("Try again when it is done.")))?;
    let only = Some(key.clone());
    std::thread::Builder::new().name("sandbox-backup-clock".into()).spawn(move || work(turn, only)).map(|_| ()).map_err(|error| refusal("unknown", error.to_string(), None))
}

/// The tab's calls; `name` is the panel method.
pub async fn tab(_api: Arc<Api>, _name: &'static str, args: Fields) -> Value {
    tokio::task::spawn_blocking(move || {
        let volumes: Vec<Volume> = match containers::live_volumes() {
            Ok(store) => store.chats().iter().flat_map(|chat| store.list(chat)).collect(),
            Err(why) => return refusal("unavailable", why, Some("Try again.")),
        };
        answer(&path(), &args, &Page { volumes: &volumes, now: now_secs(), next_day: &next_midnight, awake: &has_awake, begin: &begin })
    })
    .await
    .unwrap_or_else(|error| refusal("unknown", error.to_string(), None))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::volumes::{Kind, Volumes};
    use std::cell::{Cell, RefCell};
    use std::collections::BTreeMap;
    use std::io::{Read, Write};

    /// Midnight, so a day's count is easy to read.
    const T0: u64 = 20_000 * DAY;
    const NOON: u64 = 12 * HOUR;

    fn utc(from: u64, days: u64) -> u64 {
        (from / DAY + days) * DAY
    }

    /// A PC with a false disk, engine and clock; `db` of the project shop runs or not.
    struct Fake {
        dir: PathBuf,
        store: Volumes,
        now: Cell<u64>,
        free: Cell<u64>,
        /// The export ends half way.
        broken: Cell<bool>,
        data: RefCell<BTreeMap<String, Vec<u8>>>,
        up: RefCell<Vec<User>>,
        said: RefCell<Vec<String>>,
        bad_start: Cell<bool>,
        awake: Cell<bool>,
    }

    impl VolumeIo for Fake {
        fn writers(&self, _: &str) -> Result<Vec<String>, String> {
            Ok(self.up.borrow().iter().filter(|u| u.running).map(|u| u.container.clone()).collect())
        }
        fn exists(&self, engine: &str) -> Result<bool, String> {
            Ok(self.data.borrow().contains_key(engine))
        }
        fn export(&self, engine: &str, out: &mut dyn Write) -> Result<(), String> {
            self.said.borrow_mut().push("copy".into());
            let bytes = self.data.borrow().get(engine).cloned().ok_or("no such volume")?;
            if self.broken.get() {
                return Err("the connection to the machine was lost".into());
            }
            out.write_all(&bytes).map_err(|e| e.to_string())
        }
        fn create(&self, _: &str) -> Result<(), String> {
            unreachable!("a backup makes no volume")
        }
        fn import(&self, _: &str, _: &mut dyn Read) -> Result<(), String> {
            unreachable!("a backup writes no volume")
        }
        fn remove(&self, _: &str) -> Result<(), String> {
            unreachable!("a backup removes no volume")
        }
    }

    impl Crew for Fake {
        fn users(&self, _: &str) -> Result<Vec<User>, String> {
            Ok(self.up.borrow().clone())
        }
        fn stop(&self, user: &User) -> Result<(), String> {
            self.said.borrow_mut().push(format!("stop {}", user.container));
            self.up.borrow_mut().iter_mut().filter(|u| u.container == user.container).for_each(|u| u.running = false);
            Ok(())
        }
        fn start(&self, user: &User) -> Result<(), String> {
            self.said.borrow_mut().push(format!("start {}", user.container));
            if self.bad_start.get() {
                return Err("exited at once".into());
            }
            self.up.borrow_mut().iter_mut().filter(|u| u.container == user.container).for_each(|u| u.running = true);
            Ok(())
        }
    }

    impl Fake {
        fn new(tag: &str) -> Fake {
            let dir = std::env::temp_dir().join(format!("ducky-backup-clock-{tag}-{}", crate::api::uuid4()));
            std::fs::create_dir_all(&dir).unwrap();
            let store = Volumes::in_memory();
            // The engine name is what `Restoring` holds, for the whole process: one per test.
            store.declare(&format!("chat-{tag}"), "shop", Kind::Volume, &json!({"shop_db": null}), 1).unwrap();
            let engine = store.list(&format!("chat-{tag}"))[0].engine.clone();
            Fake {
                dir,
                store,
                now: Cell::new(T0 + NOON),
                free: Cell::new(1 << 40),
                broken: Cell::new(false),
                data: RefCell::new(BTreeMap::from([(engine, vec![0u8; 1024])])),
                up: RefCell::default(),
                said: RefCell::default(),
                bad_start: Cell::new(false),
                awake: Cell::new(true),
            }
        }

        fn file(&self) -> PathBuf {
            self.dir.join("schedule.json")
        }

        fn volumes(&self) -> Vec<Volume> {
            self.store.chats().iter().flat_map(|chat| self.store.list(chat)).collect()
        }

        fn key(&self) -> VolumeKey {
            self.volumes()[0].key.clone()
        }

        fn ask(&self, args: Value) -> Value {
            let volumes = self.volumes();
            answer(&self.file(), args.as_object().unwrap(), &Page { volumes: &volumes, now: self.now.get(), next_day: &utc, awake: &|_| true, begin: &|_| Ok(()) })
        }

        fn set(&self, rule: Value) -> Value {
            let out = self.ask(json!({"action": "set", "volume_id": self.volumes()[0].engine, "rule": rule}));
            assert_eq!(out["ok"], true, "{out}");
            out["schedule"].clone()
        }

        fn state(&self) -> Value {
            self.ask(json!({"action": "get", "volume_id": self.volumes()[0].engine}))["schedule"].clone()
        }

        fn look_only(&self, only: Option<&VolumeKey>) -> Vec<Done> {
            let pc = Pc {
                io: self,
                crew: self,
                find: &|key| self.store.list(&key.chat).into_iter().find(|v| v.key == *key),
                size: &|_| 5 << 20,
                dir_of: &|chat| self.dir.join(chat),
                free: &|_| self.free.get(),
                forbidden: &[],
                now: &|| self.now.get(),
                next_day: &utc,
                hold: &|_, _| Ok(None),
                at: &|_| {},
                awake: &|_| self.awake.get(),
            };
            run(&self.file(), &pc, only).unwrap()
        }

        /// One look at `at`; how many backups it made.
        fn look(&self, at: u64) -> usize {
            self.now.set(at);
            self.look_only(None).iter().filter(|done| done.out.is_ok()).count()
        }

        /// When the backups on disk were made, oldest first, with whether the clock made them.
        fn kept(&self) -> Vec<(u64, bool)> {
            let mut all: Vec<(u64, bool)> = all_backups(&self.dir.join(self.key().chat)).iter().map(|(_, m)| (m.created, m.scheduled)).collect();
            all.sort_unstable();
            all
        }

        fn by_hand(&self, at: u64) {
            let v = &self.volumes()[0];
            let source = Source { chat: v.key.chat.clone(), project: v.key.project.clone(), name: v.key.name.clone(), engine: v.engine.clone() };
            let plan = backup::preflight(self, &source, 0, 1 << 40, &self.dir.join(&v.key.chat), &[], Consistency::WritersStopped).unwrap();
            backup::export_volume(self, &plan, &new_backup_id(v, at), at, &Limits::default(), &mut |_| {}, &AtomicBool::new(false)).unwrap();
        }

        fn db_runs(&self) {
            *self.up.borrow_mut() = vec![User { stack: "shop".into(), service: "db".into(), container: "shop-db-1".into(), writes: true, running: true }];
        }
    }

    impl Drop for Fake {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn off_by_default_and_a_damaged_file_turns_nothing_on() {
        let pc = Fake::new("off");
        assert_eq!(pc.look(T0 + 400 * DAY), 0);
        assert!(pc.said.borrow().is_empty(), "the engine is asked nothing");
        let state = pc.state();
        assert_eq!((&state["rule"], &state["next"], &state["last"]), (&json!({"every": "off", "keep": 7, "stop": false}), &Value::Null, &Value::Null));
        assert_eq!(pc.ask(json!({"action": "get"}))["schedules"], json!([]));
        assert!(!load(&pc.file()).unwrap().has_work());
        std::fs::write(pc.file(), "{").unwrap();
        assert!(load(&pc.file()).is_err());
        assert_eq!(pc.ask(json!({"action": "get"}))["code"], "unavailable");
    }

    #[test]
    fn due_from_the_next_midnight_or_the_seventh() {
        let pc = Fake::new("due");
        assert_eq!(pc.set(json!({"every": "day"}))["next"], T0 + DAY, "tonight");
        assert_eq!(pc.look(T0 + DAY - 1), 0);
        assert_eq!(pc.look(T0 + DAY), 1);
        assert_eq!(pc.look(T0 + DAY + 23 * HOUR), 0, "one a day");
        assert_eq!(pc.look(T0 + 2 * DAY), 1);
        let state = pc.set(json!({"every": "week"}));
        assert_eq!((&state["next"], &state["due_since"]), (&json!(T0 + 9 * DAY), &Value::Null), "counted from the last one");
        assert_eq!((pc.look(T0 + 9 * DAY - 1), pc.look(T0 + 9 * DAY)), (0, 1));
        assert_eq!(pc.state()["last"]["stopped"], json!([]), "nothing used it");
        pc.set(json!({"every": "off"}));
        assert_eq!(pc.look(T0 + 90 * DAY), 0);
    }

    #[test]
    fn the_first_scheduled_one_goes_on_day_eight_and_the_one_by_hand_stays() {
        let pc = Fake::new("keep");
        pc.set(json!({"every": "day", "keep": 7}));
        for day in 1..=7 {
            assert_eq!(pc.look(T0 + day * DAY), 1);
            if day == 2 {
                pc.by_hand(T0 + 2 * DAY + NOON);
            }
        }
        assert_eq!(pc.kept().len(), 8);
        assert_eq!(pc.look(T0 + 8 * DAY), 1);
        let kept = pc.kept();
        assert_eq!(kept.iter().filter(|(_, scheduled)| *scheduled).map(|(at, _)| (at - T0) / DAY).collect::<Vec<_>>(), [2, 3, 4, 5, 6, 7, 8]);
        assert!(kept.contains(&(T0 + 2 * DAY + NOON, false)));
        // No archive stays behind without its manifest.
        let files = std::fs::read_dir(pc.dir.join(pc.key().chat)).unwrap().count();
        assert_eq!(files, 2 * kept.len());
        // Fewer kept from the next one on.
        pc.set(json!({"every": "day", "keep": 1}));
        assert_eq!(pc.look(T0 + 9 * DAY), 1);
        assert_eq!(pc.kept(), [(T0 + 2 * DAY + NOON, false), (T0 + 9 * DAY, true)]);
    }

    #[test]
    fn a_failure_removes_nothing_and_is_tried_three_times_a_day() {
        let pc = Fake::new("failed");
        pc.set(json!({"every": "day", "keep": 1}));
        assert_eq!(pc.look(T0 + DAY), 1);
        pc.broken.set(true);
        let day = T0 + 2 * DAY;
        pc.said.borrow_mut().clear();
        let ends: Vec<bool> = [0, HOUR - 1, HOUR, 2 * HOUR, 3 * HOUR, 23 * HOUR]
            .into_iter()
            .flat_map(|after| {
                pc.now.set(day + after);
                pc.look_only(None)
            })
            .map(|done| done.gave_up)
            .collect();
        assert_eq!(ends, [false, false, true], "said once, when the day's tries are used up");
        assert_eq!(pc.said.borrow().iter().filter(|s| *s == "copy").count(), 3);
        assert_eq!(pc.kept(), [(T0 + DAY, true)], "the old one stays, and nothing half-made");
        let state = pc.state();
        assert!(state["failed"]["why"].as_str().unwrap().contains("was lost"), "{state}");
        assert_eq!((&state["due_since"], &state["next"]), (&json!(day), &json!(day + DAY)), "{state}");
        assert_eq!(state["last"]["at"], T0 + DAY);
        pc.broken.set(false);
        assert_eq!(pc.look(day + DAY), 1);
        assert_eq!(pc.state()["failed"], Value::Null);
        assert_eq!(pc.kept(), [(day + DAY, true)]);
    }

    #[test]
    fn too_little_space_is_said_before_anything_stops() {
        let pc = Fake::new("space");
        pc.db_runs();
        pc.set(json!({"every": "day", "stop": true}));
        pc.free.set(1 << 20);
        assert_eq!(pc.look(T0 + DAY), 0);
        assert!(pc.said.borrow().is_empty(), "{:?}", pc.said.borrow());
        assert!(pc.state()["failed"]["why"].as_str().unwrap().starts_with("Not enough space"), "{}", pc.state());
    }

    #[test]
    fn a_volume_in_use_waits_unless_the_person_let_its_users_be_stopped() {
        let pc = Fake::new("use");
        pc.db_runs();
        pc.set(json!({"every": "day"}));
        assert_eq!(pc.look(T0 + DAY), 0);
        assert!(pc.said.borrow().is_empty(), "nobody's container is stopped unasked");
        assert!(pc.state()["failed"]["why"].as_str().unwrap().starts_with("shop/db uses it."), "{}", pc.state());
        // The choice made, the next look doesn't rest an hour.
        pc.set(json!({"every": "day", "stop": true}));
        assert_eq!(pc.look(T0 + DAY + 60), 1);
        assert_eq!(*pc.said.borrow(), ["stop shop-db-1", "copy", "start shop-db-1"]);
        assert_eq!(pc.state()["last"]["stopped"], json!(["shop/db"]));
        // A copy that fails starts them too.
        pc.broken.set(true);
        pc.said.borrow_mut().clear();
        assert_eq!(pc.look(T0 + 2 * DAY), 0);
        assert_eq!(*pc.said.borrow(), ["stop shop-db-1", "copy", "start shop-db-1"]);
        assert!(pc.up.borrow()[0].running);
        // One that doesn't come up is named, and tried once more at the next look.
        pc.broken.set(false);
        pc.bad_start.set(true);
        assert_eq!(pc.look(T0 + 3 * DAY), 1);
        assert!(pc.state()["last"]["note"].as_str().unwrap().contains("shop-db-1 did not start again"), "{}", pc.state());
        pc.bad_start.set(false);
        assert_eq!(pc.look(T0 + 3 * DAY + 300), 0);
        assert!(pc.up.borrow()[0].running);
        assert!(load(&pc.file()).unwrap().volumes[0].down.is_empty());
    }

    #[test]
    fn what_ducky_stopped_before_it_ended_starts_at_the_next_look() {
        let pc = Fake::new("cut-off");
        pc.db_runs();
        pc.set(json!({"every": "off"}));
        pc.up.borrow_mut()[0].running = false;
        update(&pc.file(), |s| s.volumes[0].down = vec!["shop-db-1".into()]).unwrap();
        assert!(load(&pc.file()).unwrap().has_work(), "also when the schedule was turned off since");
        assert_eq!(pc.look(T0 + NOON), 0);
        assert!(pc.up.borrow()[0].running);
        assert_eq!(*pc.said.borrow(), ["start shop-db-1"]);
    }

    #[test]
    fn missed_days_make_one_and_a_clock_set_back_stops_nothing() {
        let pc = Fake::new("clock");
        pc.set(json!({"every": "day", "keep": 2}));
        assert_eq!(pc.look(T0 + 20 * DAY + NOON), 1, "the PC was off for weeks");
        assert_eq!(pc.look(T0 + 20 * DAY + NOON + 300), 0);
        // Set back ten days: the next midnight there is due again, and the new one is not the
        // one that goes though the older one says it is from later.
        assert_eq!(pc.look(T0 + 10 * DAY + NOON), 0);
        assert_eq!(pc.look(T0 + 11 * DAY), 1);
        assert_eq!(pc.look(T0 + 12 * DAY), 1);
        assert!(pc.kept().contains(&(T0 + 12 * DAY, true)), "{:?}", pc.kept());
        assert_eq!(pc.kept().len(), 2);
    }

    #[test]
    fn a_deleted_volumes_rule_goes_and_a_lost_record_keeps_it() {
        let pc = Fake::new("gone");
        pc.set(json!({"every": "day"}));
        let engine = pc.volumes()[0].engine.clone();
        pc.store.forget(std::slice::from_ref(&engine)).unwrap();
        assert_eq!(pc.look(T0 + DAY), 0);
        assert_eq!(load(&pc.file()).unwrap().volumes.len(), 1, "the engine still has it");
        pc.data.borrow_mut().clear();
        assert_eq!(pc.look(T0 + DAY), 0);
        assert_eq!(load(&pc.file()).unwrap(), Saved::default());
    }

    #[test]
    fn a_restore_and_a_scheduled_backup_never_run_on_one_volume() {
        let pc = Fake::new("restoring");
        pc.set(json!({"every": "day"}));
        let restore = Restoring::begin(&pc.volumes()[0].engine).unwrap();
        assert_eq!(pc.look(T0 + DAY), 0);
        assert!(pc.said.borrow().is_empty());
        drop(restore);
        assert_eq!(pc.look(T0 + DAY + HOUR), 1);
    }

    #[test]
    fn a_sleeping_vm_is_not_woken_and_the_page_says_since_when_it_is_due() {
        let pc = Fake::new("asleep");
        pc.set(json!({"every": "day"}));
        let volumes = pc.volumes();
        let page = Page { volumes: &volumes, now: T0 + 3 * DAY, next_day: &utc, awake: &|_| false, begin: &|_| Err(refusal("disconnected", "asleep".into(), None)) };
        let ask = |action: &str| answer(&pc.file(), json!({"action": action, "volume_id": volumes[0].engine}).as_object().unwrap(), &page);
        let state = ask("get")["schedule"].clone();
        assert_eq!((&state["awake"], &state["due_since"]), (&json!(false), &json!(T0 + DAY)));
        assert_eq!(ask("try")["code"], "disconnected");
        let source = include_str!("backup_schedule.rs").split("mod tests").next().unwrap();
        let look = &source[source.find("fn look()").unwrap()..];
        assert!(look.find("!awake()").unwrap() < look.find("work(turn, None)").unwrap());
        for wakes in ["ensure_ready", "ensure_started", "vm_start"] {
            assert!(!source.contains(wakes), "{wakes}");
        }
    }

    /// Another machine is awake, this volume's sleeps: no copy, and no try is used up.
    #[test]
    fn a_volume_in_a_machine_that_sleeps_waits_for_it() {
        let pc = Fake::new("other-asleep");
        pc.set(json!({"every": "day"}));
        pc.awake.set(false);
        assert_eq!(pc.look(T0 + DAY), 0);
        assert!(pc.said.borrow().is_empty() && pc.state()["failed"].is_null());
        pc.awake.set(true);
        assert_eq!(pc.look(T0 + DAY + HOUR), 1);
    }

    #[test]
    fn the_page_sets_a_rule_and_a_wrong_call_changes_nothing() {
        let pc = Fake::new("tab");
        let id = pc.volumes()[0].engine.clone();
        assert_eq!(pc.set(json!({"every": "week", "keep": 3}))["rule"], json!({"every": "week", "keep": 3, "stop": false}));
        for (args, code) in [
            (json!({"action": "nope"}), "invalid"),
            (json!({"action": "set", "volume_id": id}), "invalid"),
            (json!({"action": "set", "volume_id": "other", "rule": {"every": "day"}}), "not_found"),
            (json!({"action": "set", "volume_id": id, "rule": {"every": "hour"}}), "invalid"),
            (json!({"action": "set", "volume_id": id, "rule": {"every": "day", "keep": 0}}), "invalid"),
            (json!({"action": "set", "volume_id": id, "rule": {"every": "day", "keep": 31}}), "invalid"),
            (json!({"action": "set", "volume_id": id, "rule": {"every": "day", "stop": "yes"}}), "invalid"),
        ] {
            assert_eq!(pc.ask(args.clone())["code"], code, "{args}");
        }
        assert_eq!(pc.state()["rule"]["keep"], 3);
        assert_eq!(pc.ask(json!({"action": "get"}))["schedules"].as_array().unwrap().len(), 1);
        assert_eq!(pc.ask(json!({"action": "try", "volume_id": id}))["ok"], true);
        pc.set(json!({"every": "off"}));
        assert_eq!(pc.ask(json!({"action": "try", "volume_id": id}))["code"], "invalid");
    }

    #[test]
    fn try_makes_it_now_due_or_not() {
        let pc = Fake::new("try");
        pc.set(json!({"every": "week"}));
        let key = pc.key();
        assert_eq!(pc.look_only(Some(&key)).len(), 1);
        assert_eq!(pc.kept(), [(T0 + NOON, true)]);
    }

    #[test]
    fn one_runs_at_a_time() {
        let key = VolumeKey { chat: "a".into(), project: "shop".into(), name: "one_at_a_time".into() };
        let first = Turn::take(Some(key.clone())).unwrap();
        assert!(running(&key) && Turn::take(None).is_none());
        drop(first);
        assert!(!running(&key));
    }

    #[test]
    fn midnight_is_this_pcs_own() {
        let from = 1_798_500_000;
        let (one, seven) = (next_midnight(from, 1), next_midnight(from, 7));
        // An hour either way for a change to or from summer time.
        assert!(one > from && one <= from + DAY + HOUR, "{one}");
        assert!((6 * DAY - HOUR..=6 * DAY + HOUR).contains(&(seven - one)), "{seven}");
        assert!(next_midnight(one, 1).abs_diff(one + DAY) <= HOUR, "midnight itself belongs to its own day");
    }
}
