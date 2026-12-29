//! Saves and restores the whole sandbox VM.
//!
//! A snapshot is a folder in Ducky's private data (`sandbox-snapshots/<id>`): the VM's disk
//! files and `snapshot.json` with a checksum of each. It holds everything in the VM, saved
//! sign-ins and the keys in volumes too, so it never leaves that folder. Nothing here runs on
//! a clock.
//!
//! Save stops the VM, copies its disk with the step a move of the data uses
//! (`place::copy_disk`: the copy is started once) and starts the VM again.
//!
//! Restore copies the snapshot beside the disk of now and checks it while the VM still runs;
//! then the VM stops for two renames. The disk of now waits as `<disk>.before-restore` until
//! the restored VM answered. [`settle`] ends a restore that was cut off, by the same rule.
//!
//! Only the machine Ducky made is ever touched, never another WSL distro or Lima VM.
#![allow(clippy::disallowed_methods)] // sync code only: a tab job or `blocking` runs it

use std::any::Any;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, TryLockError};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use super::contracts::{EngineState, Health};
use super::engine::{self, Os};
use super::upgrade;
use crate::api::Api;
use crate::sandbox::image_archive::{disk_free, SPACE_MARGIN};
use crate::sandbox::panel::refusal;
use crate::sandbox::{paths, place, vm_disk, wsl};

const KEPT: &str = "before-restore";
const COMING: &str = "restoring";
const DONE: &str = "after-restore";
/// What a Lima VM's folder names its disks.
pub const LIMA_DISKS: [&str; 3] = ["disk", "diffdisk", "basedisk"];
/// How long the restored VM has to answer.
const ANSWER: Duration = Duration::from_secs(10 * 60);
/// WSL lets go of a stopped machine's disk when its own VM ends, a minute after the last distro.
const LET_GO: Duration = Duration::from_secs(if cfg!(test) { 0 } else { 90 });
pub const HOLDS_KEYS: &str = "A snapshot holds saved sign-ins and keys. It stays in Ducky's private folder on this PC.";

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Part {
    pub name: String,
    pub bytes: u64,
    pub sha256: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Snapshot {
    pub id: String,
    pub label: String,
    /// Unix seconds.
    pub at: u64,
    /// The engine's version it was made with; "" = unknown.
    pub engine: String,
    /// The machine it was taken from: it goes back to that one only.
    pub machine: String,
    pub parts: Vec<Part>,
}

impl Snapshot {
    pub fn bytes(&self) -> u64 {
        self.parts.iter().map(|p| p.bytes).sum()
    }
}

/// Ducky's VM on this PC, as saving and restoring need it.
trait Machine {
    fn name(&self) -> String;
    fn engine(&self) -> String;
    /// The disk files in use now. Never anything outside Ducky's own folders.
    fn disks(&self) -> Result<Vec<PathBuf>, String>;
    /// What a copy may take.
    fn size(&self) -> u64;
    fn free(&self, at: &Path) -> u64;
    /// Is it up, and answering?
    fn up(&self) -> bool;
    /// The containers that run in it.
    fn running(&self) -> Vec<String>;
    /// A proven copy of the disk files, straight in the folder `to`. The machine is stopped after.
    fn copy_out(&self, to: &Path) -> Result<(), String>;
    /// Stop it; it stays stopped while the answer lives.
    fn stop(&self) -> Result<Box<dyn Any>, String>;
    /// Start it and wait until it answers.
    fn start(&self) -> Result<(), String>;
    /// The person's distros that run now: WSL keeps a stopped machine's disk open beside them.
    fn others(&self) -> Vec<String> {
        Vec::new()
    }
    /// Ducky's own cluster machine off, for the same reason. Err: a cluster runs in it.
    fn make_way(&self) -> Result<(), String> {
        Ok(())
    }
}

fn failed(error: impl Into<String>) -> Value {
    refusal("failed", error.into(), None)
}

fn gb(bytes: u64) -> String {
    format!("{:.1} GB", bytes as f64 / (1u64 << 30) as f64)
}

fn beside(disk: &Path, end: &str) -> PathBuf {
    let mut name = disk.as_os_str().to_owned();
    name.push(format!(".{end}"));
    PathBuf::from(name)
}

fn file_name(path: &Path) -> String {
    path.file_name().unwrap_or_default().to_string_lossy().into_owned()
}

/// A rename that waits for whoever still holds the file.
fn rename(from: &Path, to: &Path) -> Result<(), String> {
    let began = Instant::now();
    loop {
        match fs::rename(from, to) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound || began.elapsed() >= LET_GO => return Err(format!("{}: {e}", from.display())),
            Err(_) => std::thread::sleep(Duration::from_secs(1)),
        }
    }
}

/// Takes a file out of a folder that goes next. One that WSL still holds can't be renamed, but
/// it can get a second name: the first one goes with its folder.
fn take_out(from: &Path, to: &Path) -> Result<(), String> {
    if fs::rename(from, to).is_ok() || fs::hard_link(from, to).is_ok() {
        return Ok(());
    }
    rename(from, to)
}

/// Copy `from` into `to` (or only read it) and answer its checksum. An empty block stays a hole:
/// a Mac's disk is a raw file of the VM's whole size, most of it never written.
fn copy_hashed(from: &Path, to: Option<&Path>) -> Result<Part, String> {
    let io = |e: std::io::Error| format!("{}: {e}", from.display());
    let mut input = File::open(from).map_err(io)?;
    let mut out = to.map(File::create).transpose().map_err(io)?;
    let (mut hash, mut block, mut bytes) = (Sha256::new(), vec![0u8; 4 << 20], 0u64);
    loop {
        let n = input.read(&mut block).map_err(io)?;
        if n == 0 {
            break;
        }
        hash.update(&block[..n]);
        if let Some(out) = &mut out {
            if block[..n].iter().all(|byte| *byte == 0) {
                out.seek(SeekFrom::Current(n as i64)).map_err(io)?;
            } else {
                out.write_all(&block[..n]).map_err(io)?;
            }
        }
        bytes += n as u64;
    }
    if let Some(out) = out {
        // A hole at the end was only skipped so far.
        out.set_len(bytes).and_then(|()| out.sync_all()).map_err(io)?;
    }
    Ok(Part { name: file_name(from), bytes, sha256: hash.finalize().iter().map(|b| format!("{b:02x}")).collect() })
}

fn valid_id(id: &str) -> bool {
    id.len() == 12 && id.bytes().all(|b| b.is_ascii_hexdigit())
}

/// `6.2.1` is older than `6.10.0`. An unknown one never is.
fn older(one: &str, now: &str) -> bool {
    let read = |v: &str| v.split(['.', '-']).map_while(|p| p.parse::<u64>().ok()).collect::<Vec<_>>();
    let (one, now) = (read(one), read(now));
    !one.is_empty() && !now.is_empty() && one < now
}

/// Bound to what a save would stop: something started since is a new question.
fn token(running: &[String]) -> String {
    let mut names = running.to_vec();
    names.sort();
    Sha256::digest(names.join("\n").as_bytes()).iter().take(8).map(|b| format!("{b:02x}")).collect()
}

pub struct Store {
    pub dir: PathBuf,
}

impl Store {
    pub fn this_ducky() -> Store {
        Store { dir: crate::app_data_dir().join("sandbox-snapshots") }
    }

    /// Newest first. A folder without its record is a save that never ended.
    pub fn all(&self) -> Vec<Snapshot> {
        let mut out: Vec<Snapshot> = fs::read_dir(&self.dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.file_name().to_str().is_some_and(valid_id))
            .filter_map(|e| serde_json::from_slice(&fs::read(e.path().join("snapshot.json")).ok()?).ok())
            .collect();
        out.sort_by_key(|s| std::cmp::Reverse(s.at));
        out
    }

    fn find(&self, id: &str) -> Result<Snapshot, Value> {
        let missing = || refusal("not_found", "This snapshot is gone.".into(), None);
        if !valid_id(id) {
            return Err(missing());
        }
        self.all().into_iter().find(|s| s.id == id).ok_or_else(missing)
    }

    pub fn delete(&self, id: &str) -> Result<(), Value> {
        let s = self.find(id)?;
        fs::remove_dir_all(self.dir.join(&s.id)).map_err(|e| failed(format!("Could not delete the snapshot: {e}")))
    }
}

/// The snapshots' folder, for this user alone.
fn private_dir(dir: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// What the card shows before Save.
fn overview(store: &Store, pc: &dyn Machine) -> Value {
    let (running, now) = (pc.running(), pc.engine());
    let rows: Vec<Value> = store
        .all()
        .iter()
        .map(|s| json!({"id": s.id, "label": s.label, "at": s.at, "size_bytes": s.bytes(), "engine": s.engine, "older": older(&s.engine, &now)}))
        .collect();
    json!({
        "ok": true, "snapshots": rows, "engine": now, "vm": pc.disks().is_ok(), "stops": running, "stops_token": token(&running),
        "needs_bytes": pc.size(), "free_bytes": pc.free(&store.dir), "holds_keys": HOLDS_KEYS,
    })
}

/// Save the VM. `seen` is the [`token`] of what the person was told would stop.
fn save(store: &Store, pc: &dyn Machine, label: &str, seen: &str) -> Result<Snapshot, Value> {
    pc.disks().map_err(failed)?;
    settle(pc).map_err(failed)?;
    let label = label.trim();
    if label.is_empty() || label.chars().count() > 60 || label.chars().any(char::is_control) {
        return Err(refusal("invalid", "A snapshot's name has 1 to 60 characters.".into(), None));
    }
    let running = pc.running();
    if seen != token(&running) {
        let mut out = refusal("stale", format!("Saving stops the VM, and these run in it: {}.", if running.is_empty() { "nothing now".into() } else { running.join(", ") }), Some("Look at the list and save again."));
        (out["stops"], out["stops_token"]) = (json!(running), json!(token(&running)));
        return Err(out);
    }
    let (size, free) = (pc.size(), pc.free(&store.dir));
    if free < size.saturating_add(size / 10).saturating_add(SPACE_MARGIN) {
        return Err(refusal("refused", format!("The snapshot needs about {}; this disk has {} free. Nothing was stopped or saved.", gb(size), gb(free)), Some("Free some space, or delete an older snapshot.")));
    }
    let id: String = crate::api::uuid4().chars().filter(char::is_ascii_hexdigit).take(12).collect::<String>().to_ascii_lowercase();
    let part = store.dir.join(format!("{id}.part"));
    private_dir(&store.dir).and_then(|()| private_dir(&part)).map_err(|e| failed(format!("Could not make the snapshot's folder: {e}")))?;
    let was_up = pc.up();
    let copied = pc.copy_out(&part).and_then(|()| {
        let mut parts = Vec::new();
        for entry in fs::read_dir(&part).map_err(|e| e.to_string())?.flatten() {
            parts.push(copy_hashed(&entry.path(), None)?);
        }
        parts.sort_by(|a, b| a.name.cmp(&b.name));
        if parts.is_empty() { Err("the copy holds no disk".to_string()) } else { Ok(parts) }
    });
    // Whatever became of the copy, what ran before runs again.
    let started = if was_up { pc.start() } else { Ok(()) };
    let done = copied.and_then(|parts| {
        let s = Snapshot { id: id.clone(), label: label.into(), at: paths::now() as u64, engine: pc.engine(), machine: pc.name(), parts };
        let text = serde_json::to_vec_pretty(&s).map_err(|e| e.to_string())?;
        fs::write(part.join("snapshot.json"), text).map_err(|e| e.to_string())?;
        fs::rename(&part, store.dir.join(&id)).map_err(|e| e.to_string())?;
        Ok(s)
    });
    let again = started.err().map(|why| format!(" The VM did not start again: {why}")).unwrap_or_default();
    match done {
        Ok(s) if again.is_empty() => Ok(s),
        Ok(s) => Err(failed(format!("The snapshot \"{}\" is saved.{again}", s.label))),
        Err(why) => {
            let _ = fs::remove_dir_all(&part);
            Err(failed(format!("The snapshot was not saved: {why}.{again}")))
        }
    }
}

/// The disks of before a restore back in their place. The machine is stopped.
fn put_back(disks: &[PathBuf]) -> Result<(), String> {
    for disk in disks {
        let kept = beside(disk, KEPT);
        if kept.is_file() {
            if disk.is_file() {
                rename(disk, &beside(disk, DONE))?;
            }
            rename(&kept, disk)?;
        }
        for end in [DONE, COMING] {
            let _ = fs::remove_file(beside(disk, end));
        }
    }
    Ok(())
}

/// The restored VM answered: the disks of before may go.
fn let_go(disks: &[PathBuf]) {
    for disk in disks {
        // Renamed first: a delete that is cut off must never read as an unfinished restore.
        let _ = rename(&beside(disk, KEPT), &beside(disk, DONE));
        let _ = fs::remove_file(beside(disk, DONE));
    }
}

/// End a restore that was cut off (a crash, a power cut). A VM that answers on the restored
/// disk keeps it; else the disk of before goes back.
fn settle(pc: &dyn Machine) -> Result<(), String> {
    let disks = pc.disks()?;
    if !disks.iter().any(|disk| beside(disk, KEPT).is_file()) {
        for disk in &disks {
            for end in [DONE, COMING] {
                let _ = fs::remove_file(beside(disk, end));
            }
        }
        return Ok(());
    }
    if disks.iter().all(|disk| disk.is_file()) && pc.up() {
        let_go(&disks);
        return Ok(());
    }
    let _held = pc.stop()?;
    put_back(&disks)
}

/// Once when Ducky starts: a restore that was cut off is ended before anything needs the VM. A
/// crash between the two renames leaves no disk under its own name, and a start would then make
/// a new, empty VM. One look at the files when there is nothing to do. Blocks.
pub fn settle_at_start() {
    if place::moving() {
        return;
    }
    // A save or restore that runs already settles by itself.
    let Ok(_one) = BUSY.try_lock() else { return };
    if let Err(error) = settle_left(&Real::this()) {
        tracing::warn!(target: "sandbox_vm", %error, "a restore that was cut off could not be ended");
    }
}

/// [`settle`] only when a disk of before is still kept: a VM that isn't set up has none.
fn settle_left(pc: &dyn Machine) -> Result<(), String> {
    match pc.disks() {
        Ok(disks) if disks.iter().any(|disk| beside(disk, KEPT).is_file()) => settle(pc),
        _ => Ok(()),
    }
}

/// Put the VM back to the snapshot `id`.
fn restore(store: &Store, pc: &dyn Machine, id: &str) -> Result<Snapshot, Value> {
    let s = store.find(id)?;
    if s.machine != pc.name() {
        return Err(refusal("invalid", "This snapshot is of another Ducky's VM, so it can't go into this one.".into(), None));
    }
    settle(pc).map_err(|why| failed(format!("An earlier restore could not be ended: {why}")))?;
    let disks = pc.disks().map_err(failed)?;
    let mut have: Vec<String> = disks.iter().map(|d| file_name(d)).collect();
    have.sort();
    if have != s.parts.iter().map(|p| p.name.clone()).collect::<Vec<_>>() {
        return Err(refusal("invalid", "This snapshot is of another kind of VM than the one here now.".into(), None));
    }
    let free = disks.first().map_or(0, |disk| pc.free(disk));
    if free < s.bytes().saturating_add(SPACE_MARGIN) {
        return Err(refusal("refused", format!("Restoring needs {} beside the VM's disk of now, which stays until the restored one answers; {} are free. Nothing was changed.", gb(s.bytes()), gb(free)), Some("Free some space first.")));
    }
    pc.make_way().map_err(|why| refusal("refused", format!("Not restored, and nothing was changed: {why}"), None))?;
    // Copied and checked while the VM still runs.
    for (disk, part) in disks.iter().filter_map(|disk| s.parts.iter().find(|p| p.name == file_name(disk)).map(|p| (disk, p))) {
        let copy = copy_hashed(&store.dir.join(&s.id).join(&part.name), Some(&beside(disk, COMING)));
        if copy.as_ref().ok() != Some(part) {
            disks.iter().for_each(|disk| drop(fs::remove_file(beside(disk, COMING))));
            return Err(match copy {
                Ok(_) => refusal("refused", format!("The snapshot \"{}\" changed since it was saved, or is damaged. The VM was not touched.", s.label), Some("Use another snapshot.")),
                Err(why) => failed(format!("The snapshot could not be read: {why}. The VM was not touched.")),
            });
        }
    }
    let was_up = pc.up();
    let held = pc.stop().map_err(|why| {
        disks.iter().for_each(|disk| drop(fs::remove_file(beside(disk, COMING))));
        failed(format!("The VM did not stop: {why}. It was not changed."))
    })?;
    let swapped = disks.iter().try_for_each(|disk| rename(disk, &beside(disk, KEPT)).and_then(|()| rename(&beside(disk, COMING), disk)));
    if let Err(why) = swapped {
        let why = vm_disk::in_use(why, &pc.others());
        let back = put_back(&disks);
        drop(held);
        return Err(failed(undone(&why, back.and_then(|()| if was_up { pc.start() } else { Ok(()) }))));
    }
    drop(held);
    if let Err(why) = pc.start() {
        let back = pc.stop().and_then(|_held| put_back(&disks));
        return Err(failed(undone(&format!("the restored VM did not answer: {why}"), back.and_then(|()| if was_up { pc.start() } else { Ok(()) }))));
    }
    let_go(&disks);
    Ok(s)
}

fn undone(why: &str, back: Result<(), String>) -> String {
    match back {
        Ok(()) => format!("Not restored: {why}. The VM is as it was before."),
        // The kept file stays and `settle` tries again.
        Err(also) => format!("Not restored: {why}. The disk of before is kept, but putting it back failed too: {also}. Open this card again to try once more."),
    }
}

// ── this PC ─────────────────────────────────────────────────────────────────

struct Real {
    os: Os,
    at: engine::Paths,
    machine: String,
}

/// The machine's disk files: under Ducky's own folders only.
fn disks_in(lima: bool, home: &Path, chosen: Option<&Path>, machine: &str) -> Vec<PathBuf> {
    // While a restore swaps them, a disk can stand under its kept name alone.
    let there = |file: &PathBuf| file.is_file() || beside(file, KEPT).is_file();
    if lima {
        return LIMA_DISKS.iter().map(|name| home.join(machine).join(name)).filter(|f| there(f)).collect();
    }
    let moved = chosen.map(|dir| dir.join("vm").join("ext4.vhdx")).filter(|f| there(f));
    moved.or_else(|| find_vhdx(home, 8)).into_iter().collect()
}

fn find_vhdx(dir: &Path, depth: u8) -> Option<PathBuf> {
    let file = dir.join("ext4.vhdx");
    if file.is_file() || beside(&file, KEPT).is_file() {
        return Some(file);
    }
    let folders = fs::read_dir(dir).ok()?.flatten().filter(|e| e.file_type().is_ok_and(|t| t.is_dir()));
    if depth == 0 { None } else { folders.map(|e| e.path()).find_map(|d| find_vhdx(&d, depth - 1)) }
}

/// The one distro a save takes off WSL's list again: the proven copy `place::copy_disk` made.
fn copy_distro(machine: &str) -> Option<String> {
    machine.starts_with("uefn-ducky-").then(|| format!("podman-{machine}-copy"))
}

impl Real {
    fn this() -> Real {
        let (os, at) = (Os::current(), engine::Paths::this_ducky());
        Real { os, machine: engine::machine_for(os, &at), at }
    }

    fn home(&self) -> PathBuf {
        if self.os.lima() { self.at.lima_home.clone() } else { engine::windows_data(&self.at) }
    }

    fn wsl(&self, args: &[&str]) -> Result<(), String> {
        let mut command = std::process::Command::new(crate::sandbox::wsl::wsl_exe());
        engine::no_window(&mut command).args(args).env("WSL_UTF8", "1");
        let ran = engine::run_limited(command, Duration::from_secs(300)).map_err(|e| e.to_string())?;
        if ran.ok { Ok(()) } else { Err(format!("wsl {} failed", args.first().unwrap_or(&""))) }
    }

    /// The machine's start lock, as `place` holds it while it copies.
    fn hold(&self) -> Result<File, String> {
        let dir = self.at.app_data.join("vm").join(format!("bring-up-{}", self.machine));
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let file = File::options().create(true).append(true).read(true).open(dir.join("start.lock")).map_err(|e| e.to_string())?;
        for _ in 0..50 {
            match file.try_lock() {
                Ok(()) => return Ok(file),
                Err(_) => std::thread::sleep(Duration::from_millis(200)),
            }
        }
        Err("the VM is starting; try again in a minute".into())
    }
}

impl Machine for Real {
    fn name(&self) -> String {
        self.machine.clone()
    }

    fn engine(&self) -> String {
        upgrade::read_record(&upgrade::record_path(&self.at.app_data)).map(|r| r.current.version).unwrap_or_default()
    }

    fn disks(&self) -> Result<Vec<PathBuf>, String> {
        let found = disks_in(self.os.lima(), &self.home(), place::folder().as_deref(), &self.machine);
        if found.is_empty() { Err("The sandbox VM is not set up yet, so there is nothing to save.".into()) } else { Ok(found) }
    }

    fn size(&self) -> u64 {
        // Lima's copy step takes its whole home; what isn't needed goes again after.
        if self.os.lima() {
            return paths::dir_size(&paths::resolved(&self.home()), 200_000);
        }
        self.disks().unwrap_or_default().iter().filter_map(|d| fs::metadata(d).ok()).map(|m| m.len()).sum()
    }

    fn free(&self, at: &Path) -> u64 {
        disk_free(at)
    }

    fn up(&self) -> bool {
        engine::global().state() == EngineState::Ready
    }

    fn running(&self) -> Vec<String> {
        // Only a VM that is up is asked; nothing is woken.
        let said = super::podman_quiet_output(&super::Machine::Shared, &["ps", "--format", "{{.Names}}"].map(String::from)).unwrap_or_default();
        String::from_utf8_lossy(&said).lines().map(str::trim).filter(|l| !l.is_empty()).map(String::from).collect()
    }

    fn copy_out(&self, to: &Path) -> Result<(), String> {
        // A failed copy has already taken itself away.
        place::copy_disk(to, &|_| {})?;
        let from = to.join(if self.os.lima() { "lima" } else { "vm" });
        let files = if self.os.lima() { disks_in(true, &from, None, &self.machine) } else { vec![from.join("ext4.vhdx")] };
        let out = files.iter().try_for_each(|file| take_out(file, &to.join(file_name(file))));
        // Only now: WSL deletes the disk of a distro it forgets, so the file has left first.
        // Kept on the list, the copy would block the next save and be taken for a move's.
        if let (false, Some(copy)) = (self.os.lima(), copy_distro(&self.machine)) {
            if let Err(error) = self.wsl(&["--unregister", &copy]) {
                tracing::warn!(target: "sandbox_vm", %error, "the snapshot's copy stays on WSL's list");
            }
        }
        for rest in ["lima", "vm"] {
            if to.join(rest).exists() {
                paths::remove_tree(&to.join(rest));
            }
        }
        out
    }

    fn stop(&self) -> Result<Box<dyn Any>, String> {
        if let Err(why) = engine::global().stop_for_person() {
            // One that was stopped already may answer its stop with an error.
            if engine::global().machine_state() != engine::MachineState::Stopped {
                return Err(why.to_string());
            }
        }
        Ok(Box::new(self.hold()?))
    }

    fn start(&self) -> Result<(), String> {
        let until = Instant::now() + ANSWER;
        loop {
            match super::vm().ready_blocking() {
                Ok(()) => return Ok(()),
                // Still starting past one call's patience.
                Err(super::VmError::Refused { fix, .. }) if fix == engine::TRY_AGAIN && Instant::now() < until => std::thread::sleep(Duration::from_secs(2)),
                Err(why) => return Err(why.to_string()),
            }
        }
    }

    fn others(&self) -> Vec<String> {
        if self.os.lima() {
            return Vec::new();
        }
        let mut command = std::process::Command::new(wsl::wsl_exe());
        command.args(["--list", "--running", "--quiet"]).env("WSL_UTF8", "1");
        let said = engine::run_limited(command, Duration::from_secs(60)).map(|ran| ran.stdout).unwrap_or_default();
        let own = format!("podman-{}", self.machine);
        wsl::distro_names(&said).into_iter().filter(|name| !name.eq_ignore_ascii_case(&own)).collect()
    }

    fn make_way(&self) -> Result<(), String> {
        super::cluster::make_way(&self.others())
    }
}

/// One save or restore at a time.
static BUSY: Mutex<()> = Mutex::new(());

/// Run `work` alone; while another one runs, answer so.
fn alone(work: impl FnOnce(&Store, &Real) -> Result<Value, Value>) -> Value {
    let _one = match BUSY.try_lock() {
        Ok(one) => one,
        Err(TryLockError::Poisoned(p)) => p.into_inner(),
        Err(TryLockError::WouldBlock) => return refusal("busy", "Another snapshot is being saved or restored.".into(), Some("Wait until it is done.")),
    };
    if place::moving() {
        return refusal("busy", "The sandbox data is being moved to another folder.".into(), Some("Wait until the move is done."));
    }
    work(&Store::this_ducky(), &Real::this()).unwrap_or_else(|refused| refused)
}

/// The tab's calls; `name` is the panel method. Actions: `list` (with what a save would stop),
/// `save` (`id` = the list's `stops_token`), `restore` and `delete` (`id` = the snapshot).
pub async fn tab(_api: Arc<Api>, _name: &'static str, args: Map<String, Value>) -> Value {
    let text = |key: &str| args.get(key).and_then(Value::as_str).unwrap_or_default().to_string();
    let (id, label) = (text("id"), text("label"));
    match text("action").as_str() {
        "list" => crate::sandbox::blocking(|| {
            // A restore cut off by a crash is ended here, unless one runs now.
            let mut trouble = String::new();
            if let (Ok(_one), false) = (BUSY.try_lock(), place::moving()) {
                let pc = Real::this();
                trouble = pc.disks().ok().and_then(|_| settle(&pc).err()).unwrap_or_default();
            }
            let mut out = overview(&Store::this_ducky(), &Real::this());
            out["trouble"] = json!(trouble);
            out
        })
        .await
        .unwrap_or_else(failed),
        "save" => crate::sandbox::tab_job("tab-snapshot-save".into(), Box::new(move || alone(|store, pc| save(store, pc, &label, &id).map(|s| json!({"ok": true, "id": s.id, "size_bytes": s.bytes()}))))),
        "restore" => crate::sandbox::tab_job(format!("tab-snapshot-restore:{id}"), Box::new(move || alone(|store, pc| restore(store, pc, &id).map(|s| json!({"ok": true, "id": s.id}))))),
        "delete" => crate::sandbox::blocking(move || alone(|store, _| store.delete(&id).map(|()| json!({"ok": true})))).await.unwrap_or_else(failed),
        other => refusal("invalid", format!("unknown snapshots action '{other}'"), None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    struct Temp(PathBuf);
    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// A machine whose disk is one small file.
    struct Fake {
        dir: Temp,
        disk: PathBuf,
        free: Cell<u64>,
        up: Cell<bool>,
        /// It starts only on a disk that holds this.
        starts_on: RefCell<Option<&'static str>>,
        did: RefCell<Vec<&'static str>>,
        others: RefCell<Vec<String>>,
        cluster_runs: Cell<bool>,
    }

    impl Fake {
        fn new() -> (Fake, Store) {
            let dir = Temp(std::env::temp_dir().join(format!("ducky-snapshot-{}", crate::api::uuid4())));
            fs::create_dir_all(dir.0.join("vm")).unwrap();
            let disk = dir.0.join("vm/ext4.vhdx");
            fs::write(&disk, "monday").unwrap();
            let store = Store { dir: dir.0.join("snapshots") };
            (Fake { dir, disk, free: Cell::new(1 << 40), up: Cell::new(true), starts_on: RefCell::new(None), did: RefCell::default(), others: RefCell::default(), cluster_runs: Cell::new(false) }, store)
        }
        fn holds(&self) -> String {
            fs::read_to_string(&self.disk).unwrap()
        }
        fn beside_it(&self) -> usize {
            fs::read_dir(self.disk.parent().unwrap()).unwrap().count() - 1
        }
        fn took(&self) -> Vec<&'static str> {
            self.did.take()
        }
        fn saved(&self, store: &Store) -> Snapshot {
            save(store, self, "before-6.3", &token(&self.running())).unwrap()
        }
    }

    impl Machine for Fake {
        fn name(&self) -> String {
            "uefn-ducky-1".into()
        }
        fn engine(&self) -> String {
            "6.2.1".into()
        }
        fn disks(&self) -> Result<Vec<PathBuf>, String> {
            Ok(vec![self.disk.clone()])
        }
        fn size(&self) -> u64 {
            1 << 30
        }
        fn free(&self, _: &Path) -> u64 {
            self.free.get()
        }
        fn up(&self) -> bool {
            self.up.get()
        }
        fn running(&self) -> Vec<String> {
            if self.up.get() { vec!["shop-db".into(), "web".into()] } else { Vec::new() }
        }
        fn copy_out(&self, to: &Path) -> Result<(), String> {
            self.stop()?;
            fs::copy(&self.disk, to.join("ext4.vhdx")).map(drop).map_err(|e| e.to_string())
        }
        fn stop(&self) -> Result<Box<dyn Any>, String> {
            self.did.borrow_mut().push("stop");
            self.up.set(false);
            Ok(Box::new(()))
        }
        fn start(&self) -> Result<(), String> {
            self.did.borrow_mut().push("start");
            if self.starts_on.borrow().is_some_and(|wanted| wanted != self.holds()) {
                return Err("no answer".into());
            }
            self.up.set(true);
            Ok(())
        }
        fn others(&self) -> Vec<String> {
            self.others.borrow().clone()
        }
        fn make_way(&self) -> Result<(), String> {
            self.did.borrow_mut().push("make way");
            if self.cluster_runs.get() { Err("a cluster runs".into()) } else { Ok(()) }
        }
    }

    #[test]
    fn a_snapshot_goes_back_and_the_old_disk_goes_after_the_answer() {
        let (pc, store) = Fake::new();
        // Not what the person saw: nothing stops, and the names come back.
        let asked = save(&store, &pc, "before-6.3", "").unwrap_err();
        assert_eq!((&asked["code"], &asked["stops"]), (&json!("stale"), &json!(["shop-db", "web"])));
        assert!(pc.took().is_empty());
        let s = pc.saved(&store);
        assert_eq!((s.engine.as_str(), s.bytes(), pc.took()), ("6.2.1", 6, vec!["stop", "start"]));
        fs::write(&pc.disk, "tuesday").unwrap();
        restore(&store, &pc, &s.id).unwrap();
        assert_eq!((pc.holds().as_str(), pc.beside_it(), pc.took()), ("monday", 0, vec!["make way", "stop", "start"]));
        // Beside a running cluster nothing is stopped or swapped.
        fs::write(&pc.disk, "tuesday").unwrap();
        pc.cluster_runs.set(true);
        let refused = restore(&store, &pc, &s.id).unwrap_err();
        assert!(refused["code"] == "refused" && refused["error"].as_str().unwrap().contains("nothing was changed: a cluster runs"), "{refused}");
        assert_eq!((pc.holds().as_str(), pc.beside_it(), pc.took()), ("tuesday", 0, vec!["make way"]));
        store.delete(&s.id).unwrap();
        assert!(store.all().is_empty() && store.delete("../../vm").is_err());
        // A VM that was asleep stays asleep.
        pc.up.set(false);
        pc.saved(&store);
        assert_eq!(pc.took(), ["stop"]);
    }

    #[test]
    fn a_failed_restore_keeps_the_current_disk() {
        let (pc, store) = Fake::new();
        let s = pc.saved(&store);
        fs::write(&pc.disk, "tuesday").unwrap();
        *pc.starts_on.borrow_mut() = Some("tuesday");
        let why = restore(&store, &pc, &s.id).unwrap_err();
        assert!(why["error"].as_str().unwrap().contains("as it was before"), "{why}");
        assert_eq!((pc.holds().as_str(), pc.up.get(), pc.beside_it()), ("tuesday", true, 0));

        // Cut off after the first rename, after the second one, and after the answer.
        let kept = beside(&pc.disk, KEPT);
        fs::rename(&pc.disk, &kept).unwrap();
        settle_left(&pc).unwrap();
        assert_eq!((pc.holds().as_str(), pc.beside_it()), ("tuesday", 0));
        fs::rename(&pc.disk, &kept).unwrap();
        fs::write(&pc.disk, "monday").unwrap();
        pc.up.set(false);
        settle(&pc).unwrap();
        assert_eq!((pc.holds().as_str(), pc.beside_it()), ("tuesday", 0));
        fs::rename(&pc.disk, &kept).unwrap();
        fs::write(&pc.disk, "monday").unwrap();
        pc.up.set(true);
        settle(&pc).unwrap();
        assert_eq!((pc.holds().as_str(), pc.beside_it()), ("monday", 0), "it answered: the restored one stays");
    }

    /// WSL holds a stopped distro's disk while another one runs: read yes, rename no.
    #[cfg(windows)]
    #[test]
    fn a_disk_wsl_still_holds_is_saved_and_a_restore_names_who_runs() {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_SHARE_READ: u32 = 1;
        let hold = |file: &Path| File::options().read(true).share_mode(FILE_SHARE_READ).open(file).unwrap();
        let (pc, store) = Fake::new();
        let s = pc.saved(&store);

        let (copy, out) = (pc.dir.0.join("vm/copy.vhdx"), pc.dir.0.join("out.vhdx"));
        fs::write(&copy, "monday").unwrap();
        let held = hold(&copy);
        assert!(fs::rename(&copy, &out).is_err(), "held as WSL holds it");
        take_out(&copy, &out).unwrap();
        // WSL deletes the disk of a distro it forgets.
        drop(held);
        fs::remove_file(&copy).unwrap();
        assert_eq!(fs::read_to_string(&out).unwrap(), "monday");

        fs::write(&pc.disk, "tuesday").unwrap();
        *pc.others.borrow_mut() = vec!["Ubuntu".into()];
        let held = hold(&pc.disk);
        let why = restore(&store, &pc, &s.id).unwrap_err();
        let said = why["error"].as_str().unwrap();
        assert!(said.contains("Ubuntu") && said.contains("as it was before"), "{why}");
        drop(held);
        assert_eq!((pc.holds().as_str(), pc.up.get(), pc.beside_it()), ("tuesday", true, 0));
    }

    #[test]
    fn a_start_without_a_cut_off_restore_stops_nothing() {
        let (pc, _store) = Fake::new();
        settle_left(&pc).unwrap();
        assert!(pc.took().is_empty() && pc.up.get());
        assert_eq!(pc.holds(), "monday");
    }

    #[test]
    fn too_little_space_is_said_first() {
        let (pc, store) = Fake::new();
        let s = pc.saved(&store);
        pc.took();
        pc.free.set(1 << 20);
        let refused = save(&store, &pc, "second", &token(&pc.running())).unwrap_err();
        assert_eq!(refused["code"], "refused");
        assert!(refused["error"].as_str().unwrap().contains("1.0 GB"), "{refused}");
        assert_eq!(restore(&store, &pc, &s.id).unwrap_err()["code"], "refused");
        assert!(pc.took().is_empty() && store.all().len() == 1, "nothing was stopped");
    }

    #[test]
    fn a_changed_copy_is_refused() {
        let (pc, store) = Fake::new();
        let s = pc.saved(&store);
        pc.took();
        fs::write(&pc.disk, "tuesday").unwrap();
        fs::write(store.dir.join(&s.id).join("ext4.vhdx"), "mondax").unwrap();
        let why = restore(&store, &pc, &s.id).unwrap_err();
        assert!(why["error"].as_str().unwrap().contains("changed since it was saved"), "{why}");
        assert_eq!((pc.holds().as_str(), pc.beside_it()), ("tuesday", 0));
        assert_eq!(pc.took(), ["make way"], "the VM was never stopped for it");
    }

    #[test]
    fn another_distro_is_never_touched() {
        // The copy's name is made from Ducky's own machine only.
        assert_eq!(copy_distro("uefn-ducky-1").as_deref(), Some("podman-uefn-ducky-1-copy"));
        assert_eq!((copy_distro("Ubuntu"), copy_distro("")), (None, None));
        // Only the machine's own files are its disks.
        let (pc, store) = Fake::new();
        let home = pc.dir.0.join("lima");
        for name in ["ducky/diffdisk", "ducky/basedisk", "ducky/lima.yaml", "other/diffdisk"] {
            fs::create_dir_all(home.join(name).parent().unwrap()).unwrap();
            fs::write(home.join(name), "x").unwrap();
        }
        assert_eq!(disks_in(true, &home, None, "ducky"), [home.join("ducky/diffdisk"), home.join("ducky/basedisk")]);
        assert_eq!(disks_in(false, &pc.dir.0, None, ""), std::slice::from_ref(&pc.disk));
        assert!(disks_in(false, &home, None, "").is_empty());
        // A snapshot of another machine never goes into this one.
        let mut s = pc.saved(&store);
        pc.took();
        s.machine = "uefn-ducky-2".into();
        fs::write(store.dir.join(&s.id).join("snapshot.json"), serde_json::to_vec(&s).unwrap()).unwrap();
        assert_eq!(restore(&store, &pc, &s.id).unwrap_err()["code"], "invalid");
        assert!(pc.took().is_empty());
    }

    #[test]
    fn a_disk_with_holes_comes_back_byte_for_byte() {
        let (pc, _store) = Fake::new();
        let (from, to) = (pc.dir.0.join("raw"), pc.dir.0.join("copy"));
        // Written, empty, written, and an empty end that isn't a whole block.
        let block = 4usize << 20;
        let mut bytes = vec![0u8; 3 * block + 5];
        (bytes[7], bytes[2 * block + 1]) = (1, 2);
        fs::write(&from, &bytes).unwrap();
        let read = copy_hashed(&from, None).unwrap();
        let copied = copy_hashed(&from, Some(&to)).unwrap();
        assert_eq!((copied.bytes, copied.sha256 == read.sha256), (bytes.len() as u64, true));
        assert!(fs::read(&to).unwrap() == bytes);
        assert_eq!(copy_hashed(&to, None).unwrap().sha256, read.sha256);
    }

    #[test]
    fn an_older_engine_is_known() {
        assert!(older("6.2.1", "6.10.0") && older("5.8", "6.0"));
        assert!(!older("6.3.0", "6.3.0") && !older("6.4", "6.3.9") && !older("", "6.3") && !older("6.3", ""));
    }
}
