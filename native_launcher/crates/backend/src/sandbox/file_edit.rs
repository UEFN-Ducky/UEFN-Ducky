//! Writes, deletes and creates files in a container, and lists what changed since its start.
//!
//! The person's own clicks in the tab, never an agent's. Every path is walked one component at
//! a time as `inspect` does, so a link is resolved here and one that leads out of the
//! container, into a system folder or into a denied mount is refused. The row's owner, its
//! engine and its mounts are checked by `inspect::summary` before anything else runs.
//!
//! Files travel as one archive over `podman cp` (reads and writes work on a stopped container
//! and on an image with no shell). Only a delete (`rm`) and the look at an owner (`stat`) run a
//! program inside the container, so they can never reach anything outside it. A delete and a folder copy answer their count
//! first; the same call with that answer's `confirm` does the work.
#![allow(clippy::disallowed_methods)] // sync: every call here runs inside spawn_blocking or its own thread

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use super::inspect::{self, Engine, Node, NodeKind, RawProcess, Ticket};
use super::panel::{refusal, unsupported};
use super::project_services::{self, PodmanInspect};
use super::resources::{Index, Owner};
use super::vm::engine::{self, EngineCmd, Os};
use super::vm::{EngineState, VmResult};
use crate::api::Api;

type Fields = Map<String, Value>;

/// Largest text file the editor opens and saves.
pub const TEXT_MAX: u64 = 1024 * 1024;
/// Most files and bytes one delete or folder copy takes.
pub const MAX_FILES: u64 = 50_000;
pub const MAX_BYTES: u64 = 1024 * 1024 * 1024;
/// Most changed files listed.
pub const MAX_CHANGES: usize = 2_000;
/// How long a count may take: the tab's own call ends at 30 s.
const COUNT_LIMIT: Duration = Duration::from_secs(20);
/// How long a counted folder copy may wait for its confirmation.
const PLAN_LIFE: Duration = Duration::from_secs(600);
const KEPT: usize = 32;
const MAX_LINKS: usize = 16;
const MAX_PATH: usize = 4096;
/// `inspect::summary` lists at most this many mounts; past it nobody knows what is denied.
const MOUNTS_KNOWN: usize = 64;
const BLOCK: usize = 512;
const META_MAX: u64 = 1024 * 1024;
const SPECIAL: [&str; 3] = ["/proc", "/sys", "/dev"];
/// Files the engine mounts into every container and writes itself.
const ENGINE_FILES: [&str; 4] = ["/etc/hosts", "/etc/hostname", "/etc/resolv.conf", "/run/.containerenv"];
const CANCELLED: &str = "The copy was cancelled.";

// ---------------------------------------------------------------- the tab's calls

/// The tab's calls; `name` is the panel method.
pub async fn tab(_api: Arc<Api>, name: &'static str, args: Fields) -> Value {
    if let Some(later) = super::platform_notice::later_here("file_edit") {
        return later;
    }
    tokio::task::spawn_blocking(move || answer(name, &args)).await.unwrap_or_else(|error| refusal("unknown", error.to_string(), None))
}

/// No agent tool reaches this: changing a container's files from the tab is the person's click.
pub async fn agent(_args: Value, _who: Value) -> Value {
    unsupported(module_path!())
}

fn text(args: &Fields, key: &str) -> String {
    args.get(key).and_then(Value::as_str).unwrap_or_default().to_string()
}

fn answer(name: &str, args: &Fields) -> Value {
    let (path, confirm, direction) = (text(args, "path"), text(args, "confirm"), text(args, "direction"));
    if name == "sandbox_folder_copy" && matches!(direction.as_str(), "status" | "cancel") {
        return job_answer(&confirm, &text(args, "chat_id"), direction == "cancel");
    }
    if !matches!(name, "sandbox_file_open" | "sandbox_file_write" | "sandbox_file_delete" | "sandbox_file_mkdir" | "sandbox_file_changes" | "sandbox_folder_copy") {
        return unsupported(name);
    }
    let (files, place, chat) = match live(args) {
        Ok(live) => live,
        Err(refused) => return refused,
    };
    let done = match name {
        "sandbox_file_open" => open(&files, &place, &path),
        "sandbox_file_write" => match args.get("text").and_then(Value::as_str) {
            Some(new) => write(&files, &place, &path, new, &text(args, "seen")),
            None => Err(invalid("The save carried no text; nothing was written.")),
        },
        "sandbox_file_delete" => delete(&files, &place, &path, &confirm),
        "sandbox_file_mkdir" => make_folder(&files, &place, &path),
        "sandbox_file_changes" => changes(&files, &place),
        _ => folder_copy(files, place, &chat, &text(args, "row_id"), &direction, &text(args, "host_path"), &text(args, "guest_path"), &confirm),
    };
    done.unwrap_or_else(|refused| refused)
}

/// The row's container on the shared engine, resolved and checked as the Inspect pane does.
fn live(args: &Fields) -> Result<(PodmanFiles, Place, String), Value> {
    use super::{inventory, paths, resources};
    let row = text(args, "row_id");
    if row.starts_with("app:") {
        return Err(refusal("unsupported", "An app's files are its sandbox's: open the sandbox folder.".into(), None));
    }
    if let Some(paused) = super::container_life::refuse_paused_now(&row) {
        return Err(paused);
    }
    let of_row = || inventory::shared()?.snapshots().into_iter().flat_map(|s| s.rows).find(|r| r.id == row).map(|r| r.owner_chat);
    let chat = Some(text(args, "chat_id")).filter(|c| !c.is_empty()).or_else(of_row).unwrap_or_default();
    if chat.is_empty() {
        return Err(refusal("not_found", format!("No container row '{row}'."), None));
    }
    let project = Some(text(args, "project")).filter(|p| !p.is_empty()).unwrap_or_else(|| chat.clone());
    let files = PodmanFiles::live();
    let index = Index::load(&resources::index_path()).map_err(|e| refusal("unknown", e, None))?;
    let caller = index.owner(&files.engine_id(), &chat, &project, 0).map_err(|e| refusal("forbidden", e, None))?;
    let work = paths::sandbox_dir(&chat, false).map_err(|e| refusal("invalid", e, None))?.join("work");
    let place = Place::of(&files, &index, &caller, &work, &row)?;
    Ok((files, place, chat))
}

fn invalid(why: impl Into<String>) -> Value {
    refusal("invalid", why.into(), None)
}

fn engine_says(what: &str, why: impl ToString) -> Value {
    refusal("unknown", format!("{what}: {}", why.to_string()), None)
}

// ---------------------------------------------------------------- the engine

/// What this module needs beyond reading: one archive each way, a delete and the change list.
trait Files: Engine {
    /// The archive of a link-free path, streamed. Its owners are not the files' own: Podman
    /// writes the container's user over all of them ([`Files::owner`]).
    fn pull(&self, id: &str, path: &str) -> Result<Box<dyn Read>, String>;
    /// Who owns a link-free path, as the container counts users.
    fn owner(&self, id: &str, path: &str, running: bool) -> Result<(u64, u64), String>;
    /// Unpacks `tar` into the folder `dir`, keeping each entry's owner and mode.
    fn push(&self, id: &str, dir: &str, tar: &mut dyn Read) -> Result<(), String>;
    /// Deletes a path from inside the running container.
    fn remove(&self, id: &str, path: &str) -> Result<(), String>;
    /// The engine's change list as JSON: `{added, changed, deleted}`.
    fn diff(&self, id: &str) -> Result<String, String>;
}

struct PodmanFiles {
    inspect: PodmanInspect,
    os: Os,
    machine: String,
    cmd: EngineCmd,
}

/// The write's argv. `--archive=false` keeps the archive's owners; without it every file gets
/// the container's own user. Windows' podman.exe has no `/dev/stdin`, so there the machine's
/// own Podman reads it (as `project_services::route` does for reads).
fn push_args(os: Os, machine: &str, id: &str, dir: &str) -> Vec<String> {
    let dest = format!("{id}:{dir}");
    let args = ["podman", "cp", "--archive=false", "-", dest.as_str()];
    if matches!(os, Os::Windows) {
        vec!["machine".into(), "ssh".into(), machine.into(), args.map(super::vm::names::sh_quote).join(" ")]
    } else {
        args[1..].iter().map(|a| a.to_string()).collect()
    }
}

impl PodmanFiles {
    fn live() -> Self {
        let vm = engine::global();
        let (os, machine) = (vm.os(), vm.machine().to_string());
        let cmd = engine::podman(os, &engine::Paths::this_ducky(), &machine);
        PodmanFiles { inspect: project_services::inspect_engine(), os, machine, cmd }
    }

    fn ready(&self) -> Result<(), String> {
        if self.inspect.state() == EngineState::Ready { Ok(()) } else { Err("the container engine is not running".into()) }
    }

    fn run(&self, args: &[&str], limit: Duration) -> Result<String, String> {
        self.ready()?;
        let ran = engine::run_limited(self.cmd.command(args), limit).map_err(|e| e.to_string())?;
        if ran.ok { Ok(ran.stdout) } else { Err(ran.stderr.trim().to_string()) }
    }
}

impl Engine for PodmanFiles {
    fn engine_id(&self) -> String {
        self.inspect.engine_id()
    }
    fn state(&self) -> EngineState {
        self.inspect.state()
    }
    fn inspect(&self, id: &str) -> VmResult<Option<Value>> {
        self.inspect.inspect(id)
    }
    fn processes(&self, id: &str, limit: usize) -> VmResult<Vec<RawProcess>> {
        self.inspect.processes(id, limit)
    }
    fn stat(&self, id: &str, path: &str) -> VmResult<Option<Node>> {
        self.inspect.stat(id, path)
    }
    fn list(&self, id: &str, path: &str, limit: usize) -> VmResult<Vec<Node>> {
        self.inspect.list(id, path, limit)
    }
    fn read(&self, id: &str, path: &str, max: usize, ticket: &Ticket) -> VmResult<Vec<u8>> {
        self.inspect.read(id, path, max, ticket)
    }
    fn confined_reads(&self) -> bool {
        self.inspect.confined_reads()
    }
}

impl Files for PodmanFiles {
    fn pull(&self, id: &str, path: &str) -> Result<Box<dyn Read>, String> {
        self.ready()?;
        self.inspect.podman.stream(&["cp", &format!("{id}:{path}"), "-"])
    }

    fn owner(&self, id: &str, path: &str, running: bool) -> Result<(u64, u64), String> {
        if running {
            // An image without `stat` is read as a stopped container is.
            let said = self.run(&["exec", "--user", "0", id, "stat", "-c", "%u:%g", "--", path], COUNT_LIMIT);
            if let Some(owner) = said.ok().and_then(|text| owner_in(&text)) {
                return Ok(owner);
            }
        }
        self.ready()?;
        let mut all = self.inspect.podman.stream(&["export", id])?;
        let watch = Watch::limited(COUNT_LIMIT);
        owner_from(&mut Watched { inner: &mut *all, watch: &watch }, path)
            .map_err(|e| if watch.check().is_err() { format!("looking through the container took more than {} seconds", COUNT_LIMIT.as_secs()) } else { e })
    }

    fn push(&self, id: &str, dir: &str, tar: &mut dyn Read) -> Result<(), String> {
        self.ready()?;
        let mut child = self
            .cmd
            .command(&push_args(self.os, &self.machine, id, dir))
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("podman did not start: {e}"))?;
        let mut stdin = child.stdin.take().ok_or("podman took no input")?;
        let copied = io::copy(tar, &mut stdin);
        drop(stdin);
        if let Err(e) = &copied {
            // A broken pipe is Podman giving up: its own words below say why.
            if e.kind() != io::ErrorKind::BrokenPipe {
                let _ = child.kill();
                let _ = child.wait();
                return Err(e.to_string());
            }
        }
        let out = child.wait_with_output().map_err(|e| e.to_string())?;
        if out.status.success() && copied.is_ok() {
            Ok(())
        } else {
            Err(format!("podman cp failed: {}", String::from_utf8_lossy(&out.stderr).trim()))
        }
    }

    fn remove(&self, id: &str, path: &str) -> Result<(), String> {
        self.run(&["exec", "--user", "0", id, "rm", "-rf", "--", path], Duration::from_secs(25)).map(drop)
    }

    fn diff(&self, id: &str) -> Result<String, String> {
        self.run(&["diff", "--format", "json", id], Duration::from_secs(25))
    }
}

/// `stat -c %u:%g`'s line.
fn owner_in(text: &str) -> Option<(u64, u64)> {
    let (uid, gid) = text.trim().split_once(':')?;
    Some((uid.parse().ok()?, gid.parse().ok()?))
}

/// The owner of `path` in the archive of a whole container, which keeps every file's own.
/// Volumes are not in it.
fn owner_from(all: &mut dyn Read, path: &str) -> Result<(u64, u64), String> {
    while let Some(head) = next_head(all)? {
        if head.path.trim_start_matches("./").trim_matches('/') == path.trim_matches('/') {
            return Ok((head.uid, head.gid));
        }
        skip(all, head.size.next_multiple_of(BLOCK as u64))?;
    }
    Err("it is not in the container's own files".into())
}

// ---------------------------------------------------------------- where a path leads

#[derive(Clone, Debug)]
struct Mount {
    guest: String,
    read_only: bool,
    denied: bool,
}

/// The checked container: its exact id and what may be touched in it.
#[derive(Clone, Debug)]
struct Place {
    id: String,
    running: bool,
    sealed: bool,
    mounts: Vec<Mount>,
}

fn under(path: &str, dir: &str) -> bool {
    path == dir || path.strip_prefix(dir.trim_end_matches('/')).is_some_and(|rest| rest.starts_with('/'))
}

/// The parts of a plain absolute path. `..` is refused, not followed.
fn parts(path: &str) -> Result<Vec<String>, String> {
    let bad = !path.starts_with('/') || path.len() > MAX_PATH || path.chars().any(char::is_control);
    let parts: Vec<String> = path.split('/').filter(|p| !p.is_empty() && *p != ".").map(String::from).collect();
    if bad || parts.iter().any(|p| p == ".." || p.len() > 255) {
        return Err(format!("{path:?} is not a plain absolute path"));
    }
    Ok(parts)
}

fn join(dir: &str, name: &str) -> String {
    format!("{}/{name}", dir.trim_end_matches('/'))
}

fn base(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

impl Place {
    /// `row` as the caller's own container: `inspect::summary` checks the owner, the engine
    /// and the exact id, and says which mounts are denied.
    fn of<F: Files>(files: &F, index: &Index, caller: &Owner, work: &Path, row: &str) -> Result<Place, Value> {
        let about = inspect::summary(&inspect::Ctx { index, caller, engine: files, work_dir: work }, row);
        if let Some(why) = about["unavailable"].as_str() {
            return Err(refusal("unavailable", format!("This container's files can't be reached: {why}."), None));
        }
        if !files.confined_reads() {
            return Err(refusal("unavailable", "This engine cannot keep file access inside the container.".into(), None));
        }
        let id = index.get(row).and_then(|r| r.id.clone()).unwrap_or_else(|| row.to_string());
        let info = files.inspect(&id).map_err(|e| engine_says("The container could not be read", e))?.ok_or_else(|| refusal("not_found", "The container is gone.".into(), None))?;
        let id = info["Id"].as_str().unwrap_or(&id).to_string();
        let mounts: Vec<Mount> = about["mounts"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|m| Mount { guest: m["guest"].as_str().unwrap_or("/").to_string(), read_only: m["read_only"] != false, denied: m["denied"] == true })
            .collect();
        if mounts.len() >= MOUNTS_KNOWN {
            return Err(refusal("unsupported", format!("This container has {MOUNTS_KNOWN} mounts or more; its files are not changed from here."), None));
        }
        Ok(Place { id, running: about["running"] == true, sealed: info.pointer("/HostConfig/ReadonlyRootfs") == Some(&json!(true)), mounts })
    }

    /// Why nothing at `path` is read or written.
    fn closed(&self, path: &str) -> Option<String> {
        if let Some(dir) = SPECIAL.iter().find(|d| under(path, d)) {
            return Some(format!("{dir} is a system folder; it is never opened or changed"));
        }
        self.mounts.iter().find(|m| m.denied && under(path, &m.guest)).map(|m| format!("{} is outside the mounted folders you may open", m.guest))
    }

    /// Why `path` can be read but not changed.
    fn read_only(&self, path: &str) -> Option<String> {
        if let Some(why) = self.closed(path) {
            return Some(why);
        }
        if ENGINE_FILES.contains(&path) {
            return Some(format!("{path} is written by the container engine itself"));
        }
        match self.mounts.iter().filter(|m| under(path, &m.guest)).max_by_key(|m| m.guest.len()) {
            Some(m) if m.read_only => Some(format!("{} is mounted read-only", m.guest)),
            Some(m) if m.guest == path => Some(format!("{path} is a mount of its own; change it where it comes from")),
            Some(_) => None,
            None => self.sealed.then(|| "this container was started with a read-only file system".to_string()),
        }
    }

    fn may_change(&self, path: &str) -> Result<(), Value> {
        self.read_only(path).map_or(Ok(()), |why| Err(refusal("forbidden", format!("{path} was not changed: {why}."), None)))
    }

    /// The link-free path and its entry. Every link is resolved here, one part at a time.
    fn walk<F: Files>(&self, files: &F, path: &str) -> Result<(String, Node), Value> {
        let no = |why: String| refusal("forbidden", format!("{path}: {why}."), None);
        let mut todo: Vec<String> = parts(path).map_err(invalid)?.into_iter().rev().collect();
        let mut cur: Vec<String> = Vec::new();
        let mut node = Node { name: "/".into(), kind: NodeKind::Dir, size: 0, link: None };
        let mut hops = 0;
        while let Some(part) = todo.pop() {
            match part.as_str() {
                "" | "." => continue,
                ".." => {
                    cur.pop().ok_or_else(|| no("a link points outside the container".into()))?;
                    node = Node { name: "/".into(), kind: NodeKind::Dir, size: 0, link: None };
                    continue;
                }
                _ => {}
            }
            let missing = || refusal("not_found", format!("{path} is not in the container."), None);
            if node.kind != NodeKind::Dir {
                return Err(missing());
            }
            cur.push(part);
            let here = format!("/{}", cur.join("/"));
            if let Some(why) = self.closed(&here) {
                return Err(no(why));
            }
            let found = files.stat(&self.id, &here).map_err(|e| engine_says("The path could not be read", e))?.ok_or_else(missing)?;
            if found.kind != NodeKind::Link {
                node = found;
                continue;
            }
            hops += 1;
            let target = found.link.unwrap_or_default();
            if hops > MAX_LINKS || target.is_empty() || target.len() > MAX_PATH || target.chars().any(char::is_control) {
                return Err(no("a broken link, or too many links".into()));
            }
            cur.pop();
            if target.starts_with('/') {
                cur.clear();
            }
            todo.extend(target.split('/').rev().map(String::from));
            node = Node { name: "/".into(), kind: NodeKind::Dir, size: 0, link: None };
        }
        Ok((format!("/{}", cur.join("/")), node))
    }

    /// A path's folder with its links resolved, and its own last name, not followed.
    fn beside<F: Files>(&self, files: &F, path: &str) -> Result<(String, String), Value> {
        let mut all = parts(path).map_err(invalid)?;
        let name = all.pop().ok_or_else(|| refusal("forbidden", "The container's whole file system is never changed as one.".into(), None))?;
        let (dir, node) = self.walk(files, &format!("/{}", all.join("/")))?;
        if node.kind != NodeKind::Dir {
            return Err(invalid(format!("{dir} is not a folder.")));
        }
        Ok((dir, name))
    }
}

// ---------------------------------------------------------------- one text file

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// What a save compares: the file's content as it was read.
fn print_of(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
}

/// The file's header and its bytes; no bytes when it is bigger than the editor opens.
fn read_whole<F: Files>(files: &F, place: &Place, path: &str) -> Result<(Head, Option<Vec<u8>>), Value> {
    let failed = |e: String| engine_says(&format!("{path} could not be read"), e);
    let mut stream = files.pull(&place.id, path).map_err(failed)?;
    let head = next_head(&mut *stream).map_err(failed)?.ok_or_else(|| failed("the engine sent nothing".into()))?;
    if head.kind != NodeKind::File {
        return Err(invalid(format!("{path} is not a regular file.")));
    }
    if head.size > TEXT_MAX {
        return Ok((head, None));
    }
    let mut bytes = Vec::new();
    Read::take(&mut *stream, head.size).read_to_end(&mut bytes).map_err(|e| failed(e.to_string()))?;
    if bytes.len() as u64 != head.size {
        return Err(failed("it ended early".into()));
    }
    Ok((head, Some(bytes)))
}

fn plain_text(bytes: Vec<u8>) -> Option<String> {
    if bytes.contains(&0) { None } else { String::from_utf8(bytes).ok() }
}

/// `sandbox_file_open(row_id, path)`: the whole text with `seen`, the print a save sends
/// back, and `read_only`, the reason it can't be saved (null when it can).
fn open<F: Files>(files: &F, place: &Place, path: &str) -> Result<Value, Value> {
    let (real, node) = place.walk(files, path)?;
    if node.kind != NodeKind::File {
        return Err(invalid(format!("{path} is not a regular file.")));
    }
    let (head, bytes) = read_whole(files, place, &real)?;
    let size = head.size;
    let Some(bytes) = bytes else {
        return Ok(json!({"ok": true, "kind": "large", "path": path, "size": size, "read_only": format!("The editor opens files up to {}; this one is {}.", size_text(TEXT_MAX), size_text(size))}));
    };
    let seen = print_of(&bytes);
    let Some(text) = plain_text(bytes) else {
        return Ok(json!({"ok": true, "kind": "binary", "path": path, "size": size, "read_only": "This is a binary file, not text."}));
    };
    Ok(json!({"ok": true, "kind": "text", "path": path, "text": text, "size": size, "seen": seen, "read_only": place.read_only(&real)}))
}

/// `sandbox_file_write(row_id, path, text, seen)`: over the file as it was read, with its
/// owner and mode, then read back. A file that changed meanwhile is left alone (`conflict`).
fn write<F: Files>(files: &F, place: &Place, path: &str, new: &str, seen: &str) -> Result<Value, Value> {
    if new.len() as u64 > TEXT_MAX {
        return Err(invalid(format!("The text is {}; files up to {} are saved here. Nothing was written.", size_text(new.len() as u64), size_text(TEXT_MAX))));
    }
    if seen.is_empty() {
        return Err(invalid("Open the file before saving it; nothing was written."));
    }
    let (real, node) = place.walk(files, path)?;
    if node.kind != NodeKind::File {
        return Err(invalid(format!("{path} is not a regular file; nothing was written.")));
    }
    place.may_change(&real)?;
    let (was, bytes) = read_whole(files, place, &real)?;
    let changed = || refusal("conflict", format!("{} changed in the container since you opened it; nothing was written.", base(&real)), Some("Reload it, then make your change again."));
    let bytes = bytes.ok_or_else(changed)?;
    if print_of(&bytes) != seen {
        return Err(changed());
    }
    if plain_text(bytes).is_none() {
        return Err(invalid("This is a binary file; it is read only here."));
    }
    let owner = owner_of(files, place, &real)?;
    let dir = real.rsplit_once('/').map(|(dir, _)| if dir.is_empty() { "/" } else { dir }).unwrap_or("/");
    let mut tar = entry(&Head { path: base(&real).into(), hard: false, size: new.len() as u64, link: None, uid: owner.0, gid: owner.1, ..was.clone() });
    tar.extend_from_slice(new.as_bytes());
    tar.resize(tar.len().next_multiple_of(BLOCK) + 2 * BLOCK, 0);
    files.push(&place.id, dir, &mut tar.as_slice()).map_err(|e| engine_says(&format!("{path} was not saved"), e))?;
    let (now, bytes) = read_whole(files, place, &real)?;
    if bytes.as_deref() != Some(new.as_bytes()) {
        return Err(refusal("unknown", format!("{path} was written, but reads back different."), Some("Reload the file and look at it.")));
    }
    // A stopped container is looked through as a whole: not twice for one save.
    let after = if place.running { files.owner(&place.id, &real, true) } else { Ok(owner) };
    let (uid, gid) = after.map_err(|e| engine_says(&format!("{path} was written, but its owner could not be read again"), e))?;
    if ((uid, gid), now.mode) != (owner, was.mode) {
        return Err(refusal("unknown", format!("{path} was written, but its owner or mode changed from {}:{} {:04o} to {uid}:{gid} {:04o}.", owner.0, owner.1, was.mode, now.mode), None));
    }
    Ok(json!({"ok": true, "path": path, "size": new.len(), "seen": print_of(new.as_bytes()), "mode": format!("{:04o}", now.mode), "uid": uid, "gid": gid}))
}

// ---------------------------------------------------------------- delete and new folder

/// What a folder holds, and a print of its names and sizes: a changed folder has another one.
#[derive(Clone, Debug, Default, PartialEq)]
struct Tally {
    files: u64,
    folders: u64,
    bytes: u64,
    print: String,
}

fn size_text(bytes: u64) -> String {
    const MB: u64 = 1024 * 1024;
    match bytes {
        b if b < 1024 => format!("{b} B"),
        b if b < MB => format!("{} KB", b.div_ceil(1024)),
        b if b < 10 * MB => format!("{:.1} MB", b as f64 / MB as f64),
        b => format!("{} MB", b / MB),
    }
}

fn files_text(n: u64) -> String {
    format!("{n} {}", if n == 1 { "file" } else { "files" })
}

/// `sandbox_file_delete(row_id, path, confirm)`: the count first; with that count's
/// `confirm`, the delete. A link is deleted itself, never what it points to.
fn delete<F: Files>(files: &F, place: &Place, path: &str, confirm: &str) -> Result<Value, Value> {
    let (dir, name) = place.beside(files, path)?;
    let real = join(&dir, &name);
    place.may_change(&real)?;
    if let Some(m) = place.mounts.iter().find(|m| under(&m.guest, &real)) {
        return Err(refusal("forbidden", format!("{real} holds the mount {}, whose files live outside this container; nothing was deleted.", m.guest), None));
    }
    if let Some(own) = ENGINE_FILES.iter().find(|f| under(f, &real)) {
        return Err(refusal("forbidden", format!("{real} holds {own}, which the container engine writes itself; nothing was deleted."), None));
    }
    let gone = || refusal("not_found", format!("{path} is not in the container."), None);
    let node = files.stat(&place.id, &real).map_err(|e| engine_says("The path could not be read", e))?.ok_or_else(gone)?;
    let tally = if node.kind == NodeKind::Dir {
        let watch = Watch::limited(COUNT_LIMIT);
        let mut stream = files.pull(&place.id, &real).map_err(|e| engine_says("The folder could not be counted", e))?;
        each_entry(&mut Watched { inner: &mut *stream, watch: &watch }, &mut |_, _, _| Ok(())).map_err(|e| invalid(format!("{real} was not deleted: {e}.")))?
    } else {
        Tally { files: 1, folders: 0, bytes: node.size, print: print_of(format!("{:?} {} {:?}", node.kind, node.size, node.link).as_bytes()) }
    };
    let count = format!("{real}: {}, {}", files_text(tally.files), size_text(tally.bytes));
    if !place.running {
        return Err(refusal("conflict", "Start the container first: files are deleted from inside it. Nothing was deleted.".into(), None));
    }
    if confirm.is_empty() {
        return Ok(json!({"ok": true, "preview": true, "text": format!("Delete {count}"), "path": path, "files": tally.files, "folders": tally.folders, "bytes": tally.bytes, "confirm": tally.print}));
    }
    if confirm != tally.print {
        return Err(refusal("conflict", format!("{real} changed since you looked; nothing was deleted."), Some("Look at the new count, then delete it.")));
    }
    files.remove(&place.id, &real).map_err(|e| {
        if e.contains("executable file") {
            refusal("unsupported", "This image has no `rm` program, so its files can't be deleted from here.".into(), None)
        } else {
            engine_says(&format!("{real} was not fully deleted"), e)
        }
    })?;
    match files.stat(&place.id, &real) {
        Ok(None) => Ok(json!({"ok": true, "text": format!("Deleted {count}"), "path": path, "files": tally.files, "folders": tally.folders, "bytes": tally.bytes})),
        Ok(Some(_)) => Err(refusal("unknown", format!("{real} is still there after the delete."), None)),
        Err(e) => Err(engine_says(&format!("{real} was deleted, but could not be looked at again"), e)),
    }
}

/// Who owns `path`: a saved file keeps its owner, and what is made in a folder belongs to the
/// folder's. Unknown is a refusal: a guess could lock a program out of its own file.
fn owner_of<F: Files>(files: &F, place: &Place, path: &str) -> Result<(u64, u64), Value> {
    if path == "/" {
        return Ok((0, 0));
    }
    files.owner(&place.id, path, place.running).map_err(|e| {
        let fix = (!place.running).then_some("Start the container, then try again.");
        refusal("unknown", format!("Nothing was changed: who owns {path} could not be read: {e}."), fix)
    })
}

/// The still free path `name` in `dir`, which may be written.
fn free_spot<F: Files>(files: &F, place: &Place, dir: &str, name: &str) -> Result<String, Value> {
    let real = join(dir, name);
    place.may_change(&real)?;
    match files.stat(&place.id, &real) {
        Ok(None) => Ok(real),
        Ok(Some(_)) => Err(refusal("exists", format!("{real} is already there; nothing was changed."), None)),
        Err(e) => Err(engine_says("The path could not be read", e)),
    }
}

/// `sandbox_file_mkdir(row_id, path)`: one new folder, owned as the folder it is in.
fn make_folder<F: Files>(files: &F, place: &Place, path: &str) -> Result<Value, Value> {
    let (dir, name) = place.beside(files, path)?;
    let real = free_spot(files, place, &dir, &name)?;
    let (uid, gid) = owner_of(files, place, &dir)?;
    let mut tar = entry(&Head { path: name, kind: NodeKind::Dir, hard: false, size: 0, mode: 0o755, uid, gid, link: None });
    tar.resize(tar.len() + 2 * BLOCK, 0);
    files.push(&place.id, &dir, &mut tar.as_slice()).map_err(|e| engine_says(&format!("{real} was not made"), e))?;
    Ok(json!({"ok": true, "path": real}))
}

// ---------------------------------------------------------------- folders both ways

/// A copy's progress, its cancel, and for a count its time limit.
#[derive(Default)]
struct Watch {
    done: AtomicU64,
    cancel: AtomicBool,
    until: Option<Instant>,
}

impl Watch {
    fn limited(limit: Duration) -> Watch {
        Watch { until: Some(Instant::now() + limit), ..Watch::default() }
    }

    fn check(&self) -> Result<(), String> {
        if self.cancel.load(Ordering::Relaxed) {
            return Err(CANCELLED.into());
        }
        if self.until.is_some_and(|t| Instant::now() > t) {
            return Err(format!("counting it took more than {} seconds; pick a smaller folder", COUNT_LIMIT.as_secs()));
        }
        Ok(())
    }
}

struct Watched<'a> {
    inner: &'a mut dyn Read,
    watch: &'a Watch,
}

impl Read for Watched<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.watch.check().map_err(io::Error::other)?;
        let n = self.inner.read(buf)?;
        self.watch.done.fetch_add(n as u64, Ordering::Relaxed);
        Ok(n)
    }
}

fn within_limits(files: u64, bytes: u64) -> Result<(), String> {
    if files > MAX_FILES || bytes > MAX_BYTES {
        return Err(format!("it holds more than one go takes ({MAX_FILES} files, {})", size_text(MAX_BYTES)));
    }
    Ok(())
}

/// A link's target, read from its own folder, stays inside the copied folder.
fn link_stays(rel: &str, target: &str) -> Result<(), String> {
    let out = || format!("the link {rel} points outside the folder");
    // `C:/x` is a whole path too.
    if target.is_empty() || target.starts_with('/') || target.as_bytes().get(1) == Some(&b':') {
        return Err(out());
    }
    let mut at: Vec<&str> = rel.split('/').collect();
    at.pop();
    for part in target.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                at.pop().ok_or_else(out)?;
            }
            p => at.push(p),
        }
    }
    Ok(())
}

/// A name Windows can hold as it is; anywhere else every plain name does.
fn host_name(rel: &str, windows: bool) -> Result<(), String> {
    let ok = |part: &str| {
        let stem = part.split('.').next().unwrap_or(part).to_ascii_uppercase();
        let device = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL") || (stem.len() == 4 && (stem.starts_with("COM") || stem.starts_with("LPT")) && stem.ends_with(|c: char| c.is_ascii_digit()));
        !device && !part.ends_with(['.', ' ']) && !part.chars().any(|c| c.is_control() || r#"<>:"|?*\"#.contains(c))
    };
    if windows && !rel.split('/').all(ok) { Err(format!("Windows can't hold a file named {rel}")) } else { Ok(()) }
}

/// One entry of a PC folder on its way in.
struct HostEntry {
    rel: String,
    from: PathBuf,
    kind: NodeKind,
    size: u64,
    mode: u32,
    link: Option<String>,
}

#[cfg(unix)]
fn host_mode(meta: &std::fs::Metadata) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode() & 0o777
}

/// Windows keeps no Unix mode: the usual ones.
#[cfg(not(unix))]
fn host_mode(meta: &std::fs::Metadata) -> u32 {
    if meta.is_dir() { 0o755 } else { 0o644 }
}

/// Everything in the PC folder `root`, parents first. A link that leads out is refused.
fn measure_host(root: &Path, watch: &Watch) -> Result<(Vec<HostEntry>, Tally), String> {
    let (mut all, mut tally, mut todo) = (Vec::new(), Tally::default(), vec![(root.to_path_buf(), String::new())]);
    while let Some((from, rel)) = todo.pop() {
        watch.check()?;
        let shown = from.display().to_string();
        let meta = std::fs::symlink_metadata(&from).map_err(|e| format!("{shown}: {e}"))?;
        let kind = meta.file_type();
        let (kind, size, link) = if kind.is_symlink() {
            let target = std::fs::read_link(&from).map_err(|e| format!("{shown}: {e}"))?;
            let target = target.to_str().ok_or_else(|| format!("the link {shown} has an unreadable target"))?;
            let target = if cfg!(windows) { target.replace('\\', "/") } else { target.to_string() };
            link_stays(&rel, &target)?;
            (NodeKind::Link, 0, Some(target))
        } else if kind.is_dir() {
            for item in std::fs::read_dir(&from).map_err(|e| format!("{shown}: {e}"))? {
                let item = item.map_err(|e| format!("{shown}: {e}"))?;
                let name = item.file_name().into_string().map_err(|_| format!("{shown} holds a name that is not text"))?;
                todo.push((item.path(), if rel.is_empty() { name } else { format!("{rel}/{name}") }));
            }
            (NodeKind::Dir, 0, None)
        } else if kind.is_file() {
            (NodeKind::File, meta.len(), None)
        } else {
            return Err(format!("{shown} is not a file or a folder"));
        };
        if kind == NodeKind::Dir { tally.folders += 1 } else { tally.files += 1 }
        tally.bytes += size;
        within_limits(tally.files + tally.folders, tally.bytes)?;
        all.push(HostEntry { rel, from, kind, size, mode: if kind == NodeKind::Link { 0o777 } else { host_mode(&meta) }, link });
    }
    Ok((all, tally))
}

/// The archive of a measured PC folder, made as it is read.
struct HostTar<'a> {
    name: &'a str,
    owner: (u64, u64),
    todo: std::vec::IntoIter<HostEntry>,
    /// The open file, its bytes left, the padding after it, and its name for an error.
    file: Option<(File, u64, usize, String)>,
    ready: io::Cursor<Vec<u8>>,
    ended: bool,
    watch: &'a Watch,
}

impl<'a> HostTar<'a> {
    fn new(name: &'a str, owner: (u64, u64), all: Vec<HostEntry>, watch: &'a Watch) -> Self {
        HostTar { name, owner, todo: all.into_iter(), file: None, ready: io::Cursor::new(Vec::new()), ended: false, watch }
    }
}

impl Read for HostTar<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.watch.check().map_err(io::Error::other)?;
        loop {
            let n = self.ready.read(buf)?;
            if n > 0 || buf.is_empty() {
                return Ok(n);
            }
            if let Some((file, left, pad, shown)) = &mut self.file {
                if *left > 0 {
                    let want = (*left).min(buf.len() as u64) as usize;
                    let n = file.read(&mut buf[..want])?;
                    if n == 0 {
                        return Err(io::Error::other(format!("{shown} got shorter while it was copied")));
                    }
                    *left -= n as u64;
                    self.watch.done.fetch_add(n as u64, Ordering::Relaxed);
                    return Ok(n);
                }
                self.ready = io::Cursor::new(vec![0; *pad]);
                self.file = None;
                continue;
            }
            let Some(next) = self.todo.next() else {
                if self.ended {
                    return Ok(0);
                }
                self.ended = true;
                self.ready = io::Cursor::new(vec![0; 2 * BLOCK]);
                continue;
            };
            let path = if next.rel.is_empty() { self.name.to_string() } else { format!("{}/{}", self.name, next.rel) };
            let head = entry(&Head { path, kind: next.kind, hard: false, size: next.size, mode: next.mode, uid: self.owner.0, gid: self.owner.1, link: next.link });
            self.ready = io::Cursor::new(head);
            if next.kind == NodeKind::File && next.size > 0 {
                let shown = next.from.display().to_string();
                let file = File::open(&next.from).map_err(|e| io::Error::other(format!("{shown}: {e}")))?;
                let pad = (next.size.next_multiple_of(BLOCK as u64) - next.size) as usize;
                self.file = Some((file, next.size, pad, shown));
            }
        }
    }
}

/// `{name}` of the PC folder into the container folder `dir`, as one archive.
fn copy_folder_in<F: Files>(files: &F, place: &Place, host: &Path, guest: &str, watch: &Watch) -> Result<(String, Tally, Vec<String>), Value> {
    let (name, dir) = plan_in(files, place, host, guest)?;
    let real = free_spot(files, place, &dir, &name)?;
    let owner = owner_of(files, place, &dir)?;
    let (all, tally) = measure_host(host, watch).map_err(|e| stopped(watch, &format!("{name} was not copied: {e}."), " Nothing of it was kept."))?;
    let mut tar = HostTar::new(&name, owner, all, watch);
    if let Err(e) = files.push(&place.id, &dir, &mut tar) {
        // Part of it may be there: taken back when the container can do it, else said.
        let left = !matches!(files.stat(&place.id, &real), Ok(None)) && (!place.running || files.remove(&place.id, &real).is_err());
        let rest = if left { format!(" Part of it is still in {real}.") } else { " Nothing of it was kept.".into() };
        return Err(stopped(watch, &format!("{name} was not copied: {e}."), &rest));
    }
    Ok((real, tally, Vec::new()))
}

/// A copy that did not finish: cancelled, or failed with `why`; `rest` says what is left of it.
fn stopped(watch: &Watch, why: &str, rest: &str) -> Value {
    if watch.cancel.load(Ordering::Relaxed) {
        return refusal("cancelled", format!("{CANCELLED}{rest}"), None);
    }
    refusal("unknown", format!("{why}{rest}"), None)
}

fn plan_in<F: Files>(files: &F, place: &Place, host: &Path, guest: &str) -> Result<(String, String), Value> {
    let meta = std::fs::symlink_metadata(host).map_err(|e| invalid(format!("{}: {e}.", host.display())))?;
    if !host.is_absolute() || !meta.is_dir() {
        return Err(invalid(format!("{} is not a folder on this PC.", host.display())));
    }
    let name = host.file_name().and_then(|n| n.to_str()).ok_or_else(|| invalid("Pick a folder, not a whole drive."))?.to_string();
    let (dir, node) = place.walk(files, guest)?;
    if node.kind != NodeKind::Dir {
        return Err(invalid(format!("{guest} is not a folder in the container.")));
    }
    Ok((name, dir))
}

/// The container folder a copy out reads, and the new PC folder it makes.
fn plan_out<F: Files>(files: &F, place: &Place, host: &Path, guest: &str) -> Result<(String, PathBuf), Value> {
    let (real, node) = place.walk(files, guest)?;
    if real == "/" {
        return Err(refusal("forbidden", "Pick a folder in the container, not its whole file system.".into(), None));
    }
    if node.kind != NodeKind::Dir {
        return Err(invalid(format!("{guest} is not a folder in the container.")));
    }
    if let Some(m) = place.mounts.iter().find(|m| m.denied && under(&m.guest, &real)) {
        return Err(refusal("forbidden", format!("{real} holds {}, which is not opened from here; nothing was copied.", m.guest), None));
    }
    if !host.is_absolute() || !host.is_dir() {
        return Err(invalid(format!("{} is not a folder on this PC.", host.display())));
    }
    host_name(base(&real), cfg!(windows)).map_err(|e| invalid(format!("{e}.")))?;
    let dest = host.join(base(&real));
    if std::fs::symlink_metadata(&dest).is_ok() {
        return Err(refusal("exists", format!("{} is already there; nothing was copied.", dest.display()), None));
    }
    Ok((real, dest))
}

/// What an entry of a copied-out folder must pass before anything is written.
fn may_leave(head: &Head, rel: &str) -> Result<(), String> {
    host_name(rel, cfg!(windows))?;
    match head.kind {
        NodeKind::Special => Err(format!("{rel} is a device or a pipe")),
        NodeKind::Link => link_stays(rel, head.link.as_deref().unwrap_or_default()),
        _ => Ok(()),
    }
}

/// Unpacks a folder's archive into `stage`, a new folder of ours. Links are made last, so no
/// file is ever written through one; Windows makes none and says which it left out.
fn unpack(stream: &mut dyn Read, stage: &Path) -> Result<(Tally, Vec<String>), String> {
    let mut links: Vec<(String, String)> = Vec::new();
    let tally = each_entry(stream, &mut |head, rel, data| {
        may_leave(head, rel)?;
        let to = stage.join(rel);
        let failed = |e: io::Error| format!("{rel}: {e}");
        if head.kind == NodeKind::Dir {
            return std::fs::create_dir_all(&to).map_err(failed);
        }
        if let Some(dir) = to.parent() {
            std::fs::create_dir_all(dir).map_err(failed)?;
        }
        match (&head.link, head.hard) {
            (Some(first), true) => {
                let first = stage.join(first);
                if !std::fs::symlink_metadata(&first).is_ok_and(|m| m.is_file()) || std::fs::symlink_metadata(&to).is_ok() {
                    return Err(format!("the hard link {rel} points outside the folder"));
                }
                std::fs::copy(&first, &to).map(drop).map_err(failed)
            }
            (Some(target), false) => {
                links.push((rel.to_string(), target.clone()));
                Ok(())
            }
            (None, _) => {
                let mut file = OpenOptions::new().write(true).create_new(true).open(&to).map_err(failed)?;
                io::copy(data, &mut file).map_err(failed)?;
                file.flush().map_err(failed)?;
                set_mode(&to, head.mode).map_err(failed)
            }
        }
    })?;
    let mut left_out = Vec::new();
    for (rel, target) in links {
        if !make_link(&target, &stage.join(&rel)).map_err(|e| format!("{rel}: {e}"))? {
            left_out.push(rel);
        }
    }
    Ok((tally, left_out))
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    // Never setuid or setgid on the PC, and the person can always read their copy.
    std::fs::set_permissions(path, std::fs::Permissions::from_mode((mode & 0o777) | 0o600))
}

#[cfg(not(unix))]
fn set_mode(_: &Path, _: u32) -> io::Result<()> {
    Ok(())
}

#[cfg(unix)]
fn make_link(target: &str, at: &Path) -> io::Result<bool> {
    std::os::unix::fs::symlink(target, at).map(|()| true)
}

/// Links need admin rights on Windows.
#[cfg(not(unix))]
fn make_link(_: &str, _: &Path) -> io::Result<bool> {
    Ok(false)
}

/// The container folder into a new folder on the PC: filled beside its place under another
/// name, then renamed, so a cancelled or refused copy leaves nothing.
fn copy_folder_out<F: Files>(files: &F, place: &Place, host: &Path, guest: &str, watch: &Watch) -> Result<(String, Tally, Vec<String>), Value> {
    let (real, dest) = plan_out(files, place, host, guest)?;
    let stage = host.join(format!(".ducky-copy-{}", crate::api::uuid4()));
    let copied = files
        .pull(&place.id, &real)
        .and_then(|mut stream| {
            std::fs::create_dir(&stage).map_err(|e| e.to_string())?;
            unpack(&mut Watched { inner: &mut *stream, watch }, &stage)
        })
        .and_then(|done| std::fs::rename(&stage, &dest).map(|()| done).map_err(|e| e.to_string()));
    match copied {
        Ok((tally, left_out)) => Ok((dest.display().to_string(), tally, left_out)),
        Err(e) => {
            let _ = std::fs::remove_dir_all(&stage);
            Err(stopped(watch, &format!("{real} was not copied: {e}."), " Nothing of it was kept."))
        }
    }
}

/// A counted copy waiting for its confirmation.
#[derive(Clone, Debug, PartialEq)]
struct Plan {
    row: String,
    into: bool,
    host: String,
    guest: String,
}

/// Token, plan, when it was counted, its bytes.
static PLANS: Mutex<Vec<(String, Plan, Instant, u64)>> = Mutex::new(Vec::new());

struct CopyJob {
    id: String,
    chat: String,
    text: String,
    bytes: u64,
    watch: Watch,
    /// None while it runs, then its answer.
    end: Mutex<Option<Value>>,
}

static JOBS: Mutex<Vec<Arc<CopyJob>>> = Mutex::new(Vec::new());

fn locked<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

impl CopyJob {
    fn answer(&self) -> Value {
        let end = locked(&self.end).clone();
        let state = match &end {
            None if self.watch.cancel.load(Ordering::Relaxed) => "cancelling",
            None => "running",
            Some(v) if v["ok"] == true => "done",
            Some(v) if v["code"] == "cancelled" => "cancelled",
            Some(_) => "failed",
        };
        json!({"ok": true, "job": {"id": self.id, "state": state, "text": self.text, "bytes": self.bytes, "done_bytes": self.watch.done.load(Ordering::Relaxed), "result": end}})
    }
}

/// `sandbox_folder_copy(…, direction="status"|"cancel", confirm=<job id>)`.
fn job_answer(id: &str, chat: &str, cancel: bool) -> Value {
    let job = locked(&JOBS).iter().find(|j| j.id == id && (chat.is_empty() || j.chat == chat)).cloned();
    let Some(job) = job else { return refusal("not_found", "That copy is not known any more.".into(), None) };
    if cancel {
        job.watch.cancel.store(true, Ordering::Relaxed);
    }
    job.answer()
}

/// `sandbox_folder_copy(row_id, direction, host_path, guest_path, confirm)`. `in` puts the PC
/// folder `host_path` into the container folder `guest_path`; `out` puts the container folder
/// `guest_path` into the PC folder `host_path`. Nothing that is already there is replaced.
#[allow(clippy::too_many_arguments)]
fn folder_copy<F: Files + Send + 'static>(files: F, place: Place, chat: &str, row: &str, direction: &str, host: &str, guest: &str, confirm: &str) -> Result<Value, Value> {
    let into = match direction {
        "in" => true,
        "out" => false,
        _ => return Err(invalid("`direction` is in or out.")),
    };
    let plan = Plan { row: row.into(), into, host: host.into(), guest: guest.into() };
    if confirm.is_empty() {
        let (what, tally) = count(&files, &place, into, Path::new(host), guest)?;
        let token = crate::api::uuid4();
        let mut plans = locked(&PLANS);
        plans.retain(|(_, _, at, _)| at.elapsed() < PLAN_LIFE);
        if plans.len() >= KEPT {
            plans.remove(0);
        }
        plans.push((token.clone(), plan, Instant::now(), tally.bytes));
        return Ok(json!({"ok": true, "preview": true, "text": format!("Copy {what}: {}, {}", files_text(tally.files), size_text(tally.bytes)), "files": tally.files, "folders": tally.folders, "bytes": tally.bytes, "confirm": token}));
    }
    let bytes = {
        let mut plans = locked(&PLANS);
        let at = plans.iter().position(|(token, kept, at, _)| token == confirm && *kept == plan && at.elapsed() < PLAN_LIFE);
        let at = at.ok_or_else(|| refusal("conflict", "That copy was not counted, or too long ago; nothing was copied.".into(), Some("Look at its size again.")))?;
        plans.remove(at).3
    };
    let what = if into { format!("{host} to {guest}") } else { format!("{guest} to {host}") };
    let job = Arc::new(CopyJob { id: crate::api::uuid4(), chat: chat.into(), text: what, bytes, watch: Watch::default(), end: Mutex::new(None) });
    {
        let mut jobs = locked(&JOBS);
        while jobs.len() >= KEPT {
            let Some(old) = jobs.iter().position(|j| locked(&j.end).is_some()) else {
                return Err(refusal("busy", "Too many copies run at once; nothing was copied.".into(), None));
            };
            jobs.remove(old);
        }
        jobs.push(Arc::clone(&job));
    }
    let (mine, host, guest) = (Arc::clone(&job), PathBuf::from(host), guest.to_string());
    std::thread::spawn(move || {
        let run = || {
            let copy = if into { copy_folder_in(&files, &place, &host, &guest, &mine.watch) } else { copy_folder_out(&files, &place, &host, &guest, &mine.watch) };
            copy.map_or_else(|refused| refused, |(at, tally, left_out)| json!({"ok": true, "path": at, "files": tally.files, "folders": tally.folders, "bytes": tally.bytes, "left_out": left_out}))
        };
        let end = std::panic::catch_unwind(std::panic::AssertUnwindSafe(run)).unwrap_or_else(|_| refusal("unknown", "The copy stopped unexpectedly.".into(), None));
        *locked(&mine.end) = Some(end);
    });
    Ok(job.answer())
}

/// What a copy would move; every refusal it would meet comes now.
fn count<F: Files>(files: &F, place: &Place, into: bool, host: &Path, guest: &str) -> Result<(String, Tally), Value> {
    let watch = Watch::limited(COUNT_LIMIT);
    let no = |e: String| invalid(format!("Nothing was copied: {e}."));
    if into {
        let (name, dir) = plan_in(files, place, host, guest)?;
        let real = free_spot(files, place, &dir, &name)?;
        return Ok((format!("{name} to {real}"), measure_host(host, &watch).map_err(no)?.1));
    }
    let (real, dest) = plan_out(files, place, host, guest)?;
    let mut stream = files.pull(&place.id, &real).map_err(no)?;
    let tally = each_entry(&mut Watched { inner: &mut *stream, watch: &watch }, &mut |head, rel, _| may_leave(head, rel)).map_err(no)?;
    Ok((format!("{real} to {}", dest.display()), tally))
}

// ---------------------------------------------------------------- what changed since the start

/// `sandbox_file_changes(row_id)`: the engine's change list by folder. The counts are of
/// every change; at most [`MAX_CHANGES`] files are named (`truncated`). Mounts are not in the
/// container's own files, so they are left out and listed in `left_out`.
fn changes<F: Files>(files: &F, place: &Place) -> Result<Value, Value> {
    let said = files.diff(&place.id).map_err(|e| engine_says("The engine has no change list for this container", e))?;
    let list: Value = serde_json::from_str(said.trim()).map_err(|e| engine_says("The engine's change list could not be read", e))?;
    let mut rows: BTreeMap<String, &'static str> = BTreeMap::new();
    for word in ["changed", "added", "deleted"] {
        rows.extend(list[word].as_array().into_iter().flatten().filter_map(Value::as_str).map(|p| (p.to_string(), word)));
    }
    let outside = |p: &str| SPECIAL.iter().any(|d| under(p, d)) || ENGINE_FILES.contains(&p) || place.mounts.iter().any(|m| under(p, &m.guest));
    let all: BTreeSet<String> = rows.keys().cloned().collect();
    // A folder counts as changed when anything in it did; the file itself says it better.
    let holds_one = |p: &str| {
        let inside = format!("{}/", p.trim_end_matches('/'));
        all.range(inside.clone()..).next().is_some_and(|next| next.starts_with(&inside))
    };
    rows.retain(|p, word| !outside(p) && !(*word == "changed" && holds_one(p)));

    let total = rows.len();
    let mut groups: BTreeMap<&str, (BTreeMap<&str, usize>, Vec<Value>)> = BTreeMap::new();
    for (i, (path, word)) in rows.iter().enumerate() {
        let folder = path.rsplit_once('/').map(|(dir, _)| dir).filter(|d| !d.is_empty()).unwrap_or("/");
        let group = groups.entry(folder).or_default();
        *group.0.entry(*word).or_default() += 1;
        if i < MAX_CHANGES {
            group.1.push(json!({"path": path, "change": word}));
        }
    }
    let groups: Vec<Value> = groups
        .into_iter()
        .map(|(folder, (counts, files))| {
            let n = |word: &str| counts.get(word).copied().unwrap_or(0);
            let words: Vec<String> = ["added", "changed", "deleted"].iter().filter(|w| n(w) > 0).map(|w| format!("{} {w}", n(w))).collect();
            json!({"folder": folder, "text": format!("{folder}: {}", words.join(", ")), "added": n("added"), "changed": n("changed"), "deleted": n("deleted"), "files": files})
        })
        .collect();
    let left_out: Vec<&str> = place.mounts.iter().map(|m| m.guest.as_str()).collect();
    let mut notes = Vec::new();
    if total > MAX_CHANGES {
        notes.push(format!("Only the first {MAX_CHANGES} of {total} changed files are named; the counts are of all."));
    }
    if !left_out.is_empty() {
        notes.push(format!("Volumes and mounts are not looked at: {}.", left_out.join(", ")));
    }
    Ok(json!({"ok": true, "groups": groups, "total": total, "truncated": total > MAX_CHANGES, "left_out": left_out, "note": notes.join(" ")}))
}

// ---------------------------------------------------------------- the archive

/// One archive entry. For a hard link (`hard`) `link` names the entry it repeats.
#[derive(Clone, Debug)]
struct Head {
    path: String,
    kind: NodeKind,
    hard: bool,
    size: u64,
    mode: u32,
    uid: u64,
    gid: u64,
    link: Option<String>,
}

/// A number field: octal, or base-256 for one too big for it.
fn put_num(out: &mut [u8], mut v: u64) {
    let digits = out.len() - 1;
    if digits * 3 >= 64 || v >> (digits * 3) == 0 {
        out.copy_from_slice(format!("{v:0digits$o}\0").as_bytes());
        return;
    }
    for b in out.iter_mut().rev() {
        *b = (v & 0xff) as u8;
        v >>= 8;
    }
    out[0] |= 0x80;
}

fn raw_header(name: &[u8], flag: u8, link: &[u8], h: &Head, size: u64) -> [u8; BLOCK] {
    let mut b = [0u8; BLOCK];
    let (n, l) = (name.len().min(100), link.len().min(100));
    b[..n].copy_from_slice(&name[..n]);
    put_num(&mut b[100..108], u64::from(h.mode));
    put_num(&mut b[108..116], h.uid);
    put_num(&mut b[116..124], h.gid);
    put_num(&mut b[124..136], size);
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    put_num(&mut b[136..148], now);
    b[156] = flag;
    b[157..157 + l].copy_from_slice(&link[..l]);
    b[257..265].copy_from_slice(b"ustar\x0000");
    b[148..156].copy_from_slice(b"        ");
    let sum: u64 = b.iter().map(|x| u64::from(*x)).sum();
    b[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
    b
}

/// An entry's header blocks: a long or non-ASCII name or link goes in a pax record before it.
fn entry(h: &Head) -> Vec<u8> {
    let link = h.link.as_deref().unwrap_or_default();
    let mut pax = String::new();
    for (key, value) in [("path", h.path.as_str()), ("linkpath", link)] {
        if value.len() > 100 || !value.is_ascii() {
            let body = format!(" {key}={value}\n");
            // The length counts its own digits.
            let mut len = body.len() + 1;
            while len.to_string().len() + body.len() != len {
                len += 1;
            }
            pax.push_str(&format!("{len}{body}"));
        }
    }
    let mut out = Vec::new();
    if !pax.is_empty() {
        out.extend_from_slice(&raw_header(b"PaxHeaders.0/entry", b'x', b"", h, pax.len() as u64));
        out.extend_from_slice(pax.as_bytes());
        out.resize(out.len().next_multiple_of(BLOCK), 0);
    }
    let flag = match h.kind {
        NodeKind::Dir => b'5',
        NodeKind::Link => b'2',
        _ if h.hard => b'1',
        _ => b'0',
    };
    out.extend_from_slice(&raw_header(h.path.as_bytes(), flag, link.as_bytes(), h, h.size));
    out
}

fn field(bytes: &[u8]) -> &[u8] {
    &bytes[..bytes.iter().position(|b| *b == 0).unwrap_or(bytes.len())]
}

fn num(bytes: &[u8]) -> Result<u64, String> {
    if bytes[0] & 0x80 != 0 {
        let first = u64::from(bytes[0] & 0x7f);
        return bytes[1..].iter().try_fold(first, |v, b| v.checked_mul(256)?.checked_add(u64::from(*b))).ok_or_else(|| "a number in the archive is too big".into());
    }
    let text = std::str::from_utf8(field(bytes)).unwrap_or("?").trim();
    if text.is_empty() { Ok(0) } else { u64::from_str_radix(text, 8).map_err(|_| "a number in the archive is damaged".into()) }
}

fn skip(r: &mut dyn Read, n: u64) -> Result<(), String> {
    let done = io::copy(&mut Read::take(r, n), &mut io::sink()).map_err(|e| e.to_string())?;
    if done == n { Ok(()) } else { Err("the archive ended early".into()) }
}

fn name_of(bytes: &[u8]) -> Result<String, String> {
    String::from_utf8(bytes.to_vec()).map_err(|_| "a name in the archive is not text".into())
}

/// The next entry's header (its data follows in `r`); None at the end marker.
fn next_head(r: &mut dyn Read) -> Result<Option<Head>, String> {
    let (mut path, mut link, mut sizes): (Option<String>, Option<String>, BTreeMap<String, u64>) = (None, None, BTreeMap::new());
    loop {
        let mut b = [0u8; BLOCK];
        r.read_exact(&mut b).map_err(|e| if e.kind() == io::ErrorKind::UnexpectedEof { "the archive ended early".to_string() } else { e.to_string() })?;
        if b.iter().all(|x| *x == 0) {
            return Ok(None);
        }
        let sum: u64 = b.iter().enumerate().map(|(i, x)| if (148..156).contains(&i) { 32 } else { u64::from(*x) }).sum();
        if num(&b[148..156])? != sum {
            return Err("the archive is damaged".into());
        }
        let (flag, size) = (b[156], num(&b[124..136])?);
        if matches!(flag, b'x' | b'g' | b'L' | b'K') {
            if size > META_MAX {
                return Err("a name in the archive is too long".into());
            }
            let mut body = vec![0; size as usize];
            r.read_exact(&mut body).map_err(|e| e.to_string())?;
            skip(r, size.next_multiple_of(BLOCK as u64) - size)?;
            match flag {
                b'L' => path = Some(name_of(field(&body))?),
                b'K' => link = Some(name_of(field(&body))?),
                b'x' => {
                    let mut rest = body.as_slice();
                    while !rest.is_empty() {
                        let bad = || "a record in the archive is damaged".to_string();
                        let gap = rest.iter().position(|c| *c == b' ').ok_or_else(bad)?;
                        let len: usize = std::str::from_utf8(&rest[..gap]).ok().and_then(|s| s.parse().ok()).filter(|n| *n > gap + 1 && *n <= rest.len()).ok_or_else(bad)?;
                        let record = &rest[gap + 1..len - 1];
                        let eq = record.iter().position(|c| *c == b'=').ok_or_else(bad)?;
                        let value = &record[eq + 1..];
                        match &record[..eq] {
                            b"path" => path = Some(name_of(value)?),
                            b"linkpath" => link = Some(name_of(value)?),
                            key @ (b"size" | b"uid" | b"gid") => {
                                sizes.insert(name_of(key)?, name_of(value)?.parse().map_err(|_| bad())?);
                            }
                            _ => {}
                        }
                        rest = &rest[len..];
                    }
                }
                _ => {}
            }
            continue;
        }
        let kind = match flag {
            b'0' | 0 | b'7' | b'1' => NodeKind::File,
            b'5' => NodeKind::Dir,
            b'2' => NodeKind::Link,
            _ => NodeKind::Special,
        };
        let short = || {
            let (prefix, name) = (field(&b[345..500]), field(&b[..100]));
            if &b[257..262] == b"ustar" && !prefix.is_empty() { name_of(&[prefix, b"/", name].concat()) } else { name_of(name) }
        };
        let path = path.map_or_else(short, Ok)?;
        let link = if matches!(flag, b'1' | b'2') { Some(link.map_or_else(|| name_of(field(&b[157..257])), Ok)?) } else { None };
        let or = |key: &str, at: std::ops::Range<usize>| sizes.get(key).map_or_else(|| num(&b[at]), |v| Ok(*v));
        return Ok(Some(Head { path, kind, hard: flag == b'1', size: or("size", 124..136)?, mode: (num(&b[100..108])? & 0o7777) as u32, uid: or("uid", 108..116)?, gid: or("gid", 116..124)?, link }));
    }
}

/// An entry's name without `./` and doubled slashes; one that climbs or starts at the root is
/// refused.
fn safe_path(raw: &str) -> Result<String, String> {
    let parts: Vec<&str> = raw.split('/').filter(|p| !p.is_empty() && *p != ".").collect();
    if raw.starts_with('/') || raw.contains('\0') || parts.contains(&"..") {
        return Err(format!("the archive holds the unsafe path {raw:?}"));
    }
    Ok(parts.join("/"))
}

/// What to do with one entry: its header, its path inside the folder ("" = the folder) and its data.
type Each<'a> = dyn FnMut(&Head, &str, &mut dyn Read) -> Result<(), String> + 'a;

/// Every entry of one folder's archive, within the limits. An entry outside the folder is refused.
fn each_entry(r: &mut dyn Read, each: &mut Each<'_>) -> Result<Tally, String> {
    let mut root: Option<String> = None;
    let mut tally = Tally::default();
    let mut print = Sha256::new();
    while let Some(mut head) = next_head(r)? {
        let path = safe_path(&head.path)?;
        let root = root.get_or_insert_with(|| path.clone());
        let inside = |p: String| -> Result<String, String> {
            if root.is_empty() {
                return Ok(p);
            }
            if p == *root {
                return Ok(String::new());
            }
            p.strip_prefix(root.as_str()).and_then(|rest| rest.strip_prefix('/')).map(String::from).ok_or_else(|| format!("the archive holds {p:?}, outside the folder"))
        };
        let rel = inside(path)?;
        if rel.is_empty() && head.kind != NodeKind::Dir {
            return Err("it is not a folder".into());
        }
        if head.hard {
            head.link = Some(inside(safe_path(head.link.as_deref().unwrap_or_default())?)?);
        }
        if head.kind == NodeKind::Dir { tally.folders += 1 } else { tally.files += 1 }
        tally.bytes = tally.bytes.saturating_add(head.size);
        within_limits(tally.files + tally.folders, tally.bytes)?;
        print.update(format!("{rel}\0{:?}\0{}\n", head.kind, head.size));
        let mut data = Read::take(&mut *r, head.size);
        each(&head, &rel, &mut data)?;
        io::copy(&mut data, &mut io::sink()).map_err(|e| e.to_string())?;
        if data.limit() > 0 {
            return Err("the archive ended early".into());
        }
        skip(r, head.size.next_multiple_of(BLOCK as u64) - head.size)?;
    }
    if root.is_none() {
        return Err("the engine sent nothing".into());
    }
    // The rest is padding; reading it to its end is what tells a failed Podman.
    io::copy(r, &mut io::sink()).map_err(|e| e.to_string())?;
    tally.print = hex(&print.finalize());
    Ok(tally)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::resources::{Kind, State};

    const ID: &str = "c0ffee";

    /// A container in memory: it packs and unpacks real archives, as Podman does.
    struct Fake {
        info: Value,
        nodes: Mutex<BTreeMap<String, (Head, Vec<u8>)>>,
        diff: Result<String, String>,
        calls: Mutex<Vec<String>>,
        no_owner: bool,
    }

    impl Fake {
        fn new() -> Self {
            let fake = Fake {
                info: json!({"Id": ID, "State": {"Status": "running", "Running": true}, "Config": {}, "HostConfig": {}, "Mounts": []}),
                nodes: Mutex::default(),
                diff: Ok("{}".into()),
                calls: Mutex::default(),
                no_owner: false,
            };
            for dir in ["/app", "/etc", "/etc/nginx", "/proc", "/data", "/host"] {
                fake.put(dir, NodeKind::Dir, b"", None);
            }
            fake.put("/etc/nginx/nginx.conf", NodeKind::File, b"worker_processes 1;\n", None);
            fake
        }
        fn put(&self, path: &str, kind: NodeKind, data: &[u8], link: Option<&str>) {
            let mode = if kind == NodeKind::Dir { 0o755 } else { 0o644 };
            let head = Head { path: path.into(), kind, hard: false, size: data.len() as u64, mode, uid: 0, gid: 0, link: link.map(String::from) };
            locked(&self.nodes).insert(path.into(), (head, data.to_vec()));
        }
        fn mount(&mut self, mount: Value) {
            self.info["Mounts"].as_array_mut().unwrap().push(mount);
        }
        fn data(&self, path: &str) -> Vec<u8> {
            locked(&self.nodes)[path].1.clone()
        }
        fn head(&self, path: &str) -> Head {
            locked(&self.nodes)[path].0.clone()
        }
        fn has(&self, path: &str) -> bool {
            locked(&self.nodes).contains_key(path)
        }
        fn called(&self, what: &str) -> usize {
            locked(&self.calls).iter().filter(|c| c.starts_with(what)).count()
        }
        fn place(&mut self) -> Place {
            let mut index = Index::new();
            let owner = index.owner("eng", "chat-1", "proj", 1).unwrap();
            let name = index.reserve(&owner, Kind::Box, "web", &[], &BTreeMap::new()).unwrap().name;
            let rec = index.records.iter_mut().find(|r| r.name == name).unwrap();
            (rec.id, rec.state) = (Some(ID.into()), State::Ready);
            self.info["Name"] = json!(format!("/{name}"));
            Place::of(self, &index, &owner, Path::new("/ducky/work"), &name).unwrap()
        }
    }

    impl Engine for Fake {
        fn engine_id(&self) -> String {
            "eng".into()
        }
        fn state(&self) -> EngineState {
            EngineState::Ready
        }
        fn inspect(&self, id: &str) -> VmResult<Option<Value>> {
            Ok((id == ID).then(|| self.info.clone()))
        }
        fn processes(&self, _: &str, _: usize) -> VmResult<Vec<RawProcess>> {
            Ok(Vec::new())
        }
        fn stat(&self, _: &str, path: &str) -> VmResult<Option<Node>> {
            Ok(locked(&self.nodes).get(path).map(|(h, _)| Node { name: base(path).into(), kind: h.kind, size: h.size, link: h.link.clone() }))
        }
        fn list(&self, _: &str, _: &str, _: usize) -> VmResult<Vec<Node>> {
            Ok(Vec::new())
        }
        fn read(&self, _: &str, _: &str, _: usize, _: &Ticket) -> VmResult<Vec<u8>> {
            Ok(Vec::new())
        }
        fn confined_reads(&self) -> bool {
            true
        }
    }

    fn pack(entries: &[(Head, Vec<u8>)]) -> Vec<u8> {
        let mut tar = Vec::new();
        for (head, data) in entries {
            tar.extend(entry(head));
            tar.extend_from_slice(data);
            tar.resize(tar.len().next_multiple_of(BLOCK), 0);
        }
        tar.resize(tar.len() + 2 * BLOCK, 0);
        tar
    }

    impl Files for Fake {
        fn pull(&self, _: &str, path: &str) -> Result<Box<dyn Read>, String> {
            let nodes = locked(&self.nodes);
            let picked: Vec<(Head, Vec<u8>)> = nodes
                .iter()
                .filter(|(p, _)| under(p, path))
                // Podman writes the container's user over every owner.
                .map(|(p, (head, data))| (Head { path: format!("{}{}", base(path), &p[path.len()..]), uid: 0, gid: 0, ..head.clone() }, data.clone()))
                .collect();
            Ok(Box::new(io::Cursor::new(pack(&picked))))
        }
        fn owner(&self, _: &str, path: &str, _: bool) -> Result<(u64, u64), String> {
            if self.no_owner {
                return Err("no answer".into());
            }
            locked(&self.nodes).get(path).map(|(head, _)| (head.uid, head.gid)).ok_or_else(|| "gone".into())
        }
        fn push(&self, _: &str, dir: &str, tar: &mut dyn Read) -> Result<(), String> {
            locked(&self.calls).push(format!("push {dir}"));
            while let Some(head) = next_head(tar)? {
                let mut data = vec![0; head.size as usize];
                tar.read_exact(&mut data).map_err(|e| e.to_string())?;
                skip(tar, head.size.next_multiple_of(BLOCK as u64) - head.size)?;
                locked(&self.nodes).insert(join(dir, &head.path), (head, data));
            }
            Ok(())
        }
        fn remove(&self, _: &str, path: &str) -> Result<(), String> {
            locked(&self.calls).push(format!("remove {path}"));
            locked(&self.nodes).retain(|p, _| !under(p, path));
            Ok(())
        }
        fn diff(&self, _: &str) -> Result<String, String> {
            self.diff.clone()
        }
    }

    struct Temp(PathBuf);

    impl Temp {
        fn new() -> Temp {
            let dir = std::env::temp_dir().join(format!("dfe-{}", crate::api::uuid4()));
            std::fs::create_dir_all(&dir).unwrap();
            Temp(dir)
        }
        fn names(&self) -> Vec<String> {
            std::fs::read_dir(&self.0).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect()
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    const CONF: &str = "/etc/nginx/nginx.conf";

    #[test]
    fn a_changed_file_is_not_overwritten() {
        let mut fake = Fake::new();
        let place = fake.place();
        let opened = open(&fake, &place, CONF).unwrap();
        assert_eq!((opened["text"].as_str(), &opened["read_only"]), (Some("worker_processes 1;\n"), &Value::Null));
        fake.put(CONF, NodeKind::File, b"worker_processes 9;\n", None);
        let refused = write(&fake, &place, CONF, "mine", opened["seen"].as_str().unwrap()).unwrap_err();
        assert_eq!(refused["code"], "conflict");
        assert!(refused["error"].as_str().unwrap().starts_with("nginx.conf changed in the container"), "{refused}");
        assert_eq!(write(&fake, &place, CONF, "mine", "").unwrap_err()["code"], "invalid", "never opened");
        assert_eq!((fake.data(CONF), fake.called("push")), (b"worker_processes 9;\n".to_vec(), 0));
    }

    #[test]
    fn owner_and_mode_stay() {
        let mut fake = Fake::new();
        // A name too long for the plain header, and an owner too big for its octal field.
        let path = format!("/etc/nginx/{}-ü.conf", "x".repeat(120));
        fake.put(&path, NodeKind::File, b"a", None);
        {
            let mut nodes = locked(&fake.nodes);
            let head = &mut nodes.get_mut(&path).unwrap().0;
            (head.uid, head.gid, head.mode) = (3_000_000, 102, 0o640);
        }
        let place = fake.place();
        let seen = open(&fake, &place, &path).unwrap()["seen"].as_str().unwrap().to_string();
        let saved = write(&fake, &place, &path, "b\r\nc", &seen).unwrap();
        let head = fake.head(&path);
        assert_eq!((head.uid, head.gid, head.mode, saved["mode"].as_str()), (3_000_000, 102, 0o640, Some("0640")));
        assert_eq!(fake.data(&path), b"b\r\nc");
        // The answer's `seen` is good for the next save.
        write(&fake, &place, &path, "d", saved["seen"].as_str().unwrap()).unwrap();
        // An owner nobody can tell is never replaced by a guess.
        fake.no_owner = true;
        let refused = write(&fake, &place, &path, "e", &print_of(b"d")).unwrap_err();
        assert!(refused["error"].as_str().unwrap().starts_with("Nothing was changed: who owns"), "{refused}");
        assert_eq!(fake.data(&path), b"d");
    }

    #[test]
    fn an_owner_is_read_from_stat_or_the_whole_archive() {
        assert_eq!(owner_in("1000:102\n"), Some((1000, 102)));
        assert_eq!(owner_in("stat: not found"), None);
        let head = |path: &str, kind, size, uid| Head { path: path.into(), kind, hard: false, size, mode: 0o640, uid, gid: 7, link: None };
        let tar = pack(&[(head("etc/", NodeKind::Dir, 0, 0), Vec::new()), (head("etc/big", NodeKind::File, 700, 1), vec![1; 700]), (head("etc/app.conf", NodeKind::File, 1, 1000), vec![1])]);
        assert_eq!(owner_from(&mut tar.as_slice(), "/etc/app.conf"), Ok((1000, 7)));
        assert_eq!(owner_from(&mut tar.as_slice(), "/etc"), Ok((0, 7)));
        assert!(owner_from(&mut tar.as_slice(), "/data/in-a-volume").is_err());
    }

    #[test]
    fn a_link_out_is_refused() {
        let mut fake = Fake::new();
        fake.mount(json!({"Type": "bind", "Source": "/home/me", "Destination": "/host", "RW": true}));
        fake.put("/host/key", NodeKind::File, b"secret", None);
        fake.put("/app/up", NodeKind::Link, b"", Some("../../etc/passwd"));
        fake.put("/app/proc", NodeKind::Link, b"", Some("/proc/self/environ"));
        fake.put("/app/key", NodeKind::Link, b"", Some("/host/key"));
        fake.put("/app/conf", NodeKind::Link, b"", Some("../etc/nginx/nginx.conf"));
        let place = fake.place();
        for path in ["/app/up", "/app/proc", "/app/key", "/host/key"] {
            assert_eq!(open(&fake, &place, path).unwrap_err()["code"], "forbidden", "{path}");
            assert_eq!(write(&fake, &place, path, "x", "seen").unwrap_err()["code"], "forbidden", "{path}");
        }
        assert_eq!(open(&fake, &place, "/app/../etc/passwd").unwrap_err()["code"], "invalid");
        // A link that stays inside is followed, and stays a link.
        let seen = open(&fake, &place, "/app/conf").unwrap()["seen"].as_str().unwrap().to_string();
        write(&fake, &place, "/app/conf", "new", &seen).unwrap();
        assert_eq!((fake.data(CONF), fake.head("/app/conf").kind), (b"new".to_vec(), NodeKind::Link));
    }

    #[test]
    fn what_cannot_be_saved_says_why() {
        let mut fake = Fake::new();
        fake.mount(json!({"Type": "volume", "Name": "conf", "Source": "", "Destination": "/etc/nginx", "RW": false}));
        fake.put("/app/logo", NodeKind::File, b"\0\x01", None);
        fake.put("/app/big", NodeKind::File, &vec![b'a'; TEXT_MAX as usize + 1], None);
        fake.put("/app/ok", NodeKind::File, b"ok", None);
        fake.put("/etc/hosts", NodeKind::File, b"127.0.0.1", None);
        let mut place = fake.place();
        let why = |place: &Place, path: &str| open(&fake, place, path).unwrap()["read_only"].as_str().unwrap_or_default().to_string();
        assert_eq!(why(&place, CONF), "/etc/nginx is mounted read-only");
        assert!(write(&fake, &place, CONF, "x", "seen").unwrap_err()["error"].as_str().unwrap().contains("/etc/nginx is mounted read-only"));
        assert!(why(&place, "/app/logo").contains("binary"));
        assert!(why(&place, "/app/big").contains("up to 1.0 MB"));
        assert!(why(&place, "/etc/hosts").contains("engine"));
        assert_eq!(why(&place, "/app/ok"), "");
        place.sealed = true;
        assert!(why(&place, "/app/ok").contains("read-only file system"));
        assert_eq!(fake.called("push"), 0);
    }

    #[test]
    fn a_delete_counts_first_and_a_changed_folder_is_counted_again() {
        let mut fake = Fake::new();
        fake.put("/app/cache", NodeKind::Dir, b"", None);
        fake.put("/app/cache/a", NodeKind::File, &[1; 2048], None);
        fake.put("/app/cache/b", NodeKind::Link, b"", Some("/etc"));
        let mut place = fake.place();
        let count = delete(&fake, &place, "/app/cache", "").unwrap();
        assert_eq!(count["text"], "Delete /app/cache: 2 files, 2 KB");
        let confirm = count["confirm"].as_str().unwrap();
        fake.put("/app/cache/new", NodeKind::File, b"x", None);
        assert_eq!(delete(&fake, &place, "/app/cache", confirm).unwrap_err()["code"], "conflict");
        assert_eq!(fake.called("remove"), 0);
        let confirm = delete(&fake, &place, "/app/cache", "").unwrap()["confirm"].as_str().unwrap().to_string();
        place.running = false;
        assert_eq!(delete(&fake, &place, "/app/cache", &confirm).unwrap_err()["code"], "conflict", "stopped");
        place.running = true;
        delete(&fake, &place, "/app/cache", &confirm).unwrap();
        assert!(!fake.has("/app/cache/a") && fake.has(CONF), "the link's target stays");
    }

    #[test]
    fn the_root_is_never_deleted() {
        let mut fake = Fake::new();
        fake.mount(json!({"Type": "volume", "Name": "db", "Source": "", "Destination": "/data/db", "RW": true}));
        let place = fake.place();
        for path in ["/", "//", "/./", "/etc", "/proc", "/data", "/data/db"] {
            assert_eq!(delete(&fake, &place, path, "").unwrap_err()["code"], "forbidden", "{path}");
        }
        assert_eq!(delete(&fake, &place, "/app/..", "").unwrap_err()["code"], "invalid");
        assert_eq!(fake.called("remove"), 0);
    }

    #[test]
    fn a_new_folder_belongs_to_its_parents_owner() {
        let mut fake = Fake::new();
        locked(&fake.nodes).get_mut("/app").unwrap().0.uid = 101;
        let place = fake.place();
        assert_eq!(make_folder(&fake, &place, "/app/logs").unwrap()["path"], "/app/logs");
        let head = fake.head("/app/logs");
        assert_eq!((head.kind, head.uid, head.mode), (NodeKind::Dir, 101, 0o755));
        assert_eq!(make_folder(&fake, &place, "/app/logs").unwrap_err()["code"], "exists");
        assert_eq!(make_folder(&fake, &place, "/proc/x").unwrap_err()["code"], "forbidden");
    }

    #[test]
    fn a_folder_goes_in_and_out_the_same() {
        let (from, to) = (Temp::new(), Temp::new());
        let site = from.0.join("site");
        let long = format!("{}-ü.txt", "n".repeat(96));
        std::fs::create_dir_all(site.join("sub/empty")).unwrap();
        let files: [(&str, Vec<u8>); 4] = [("a.txt", b"hello".to_vec()), ("sub/b.bin", vec![7; 700]), ("sub/block", vec![1; BLOCK]), ("none", Vec::new())];
        for (name, data) in &files {
            std::fs::write(site.join(name), data).unwrap();
        }
        std::fs::write(site.join(&long), b"long").unwrap();
        let mut fake = Fake::new();
        let place = fake.place();

        let (what, counted) = count(&fake, &place, true, &site, "/app").unwrap();
        assert_eq!((what.as_str(), counted.files, counted.bytes), ("site to /app/site", 5, 5 + 700 + 512 + 4));
        assert_eq!(fake.called("push"), 0, "a count copies nothing");
        copy_folder_in(&fake, &place, &site, "/app", &Watch::default()).unwrap();
        assert_eq!(fake.data("/app/site/sub/b.bin"), vec![7; 700]);
        assert_eq!(copy_folder_in(&fake, &place, &site, "/app", &Watch::default()).unwrap_err()["code"], "exists");

        let (_, tally, left_out) = copy_folder_out(&fake, &place, &to.0, "/app/site", &Watch::default()).unwrap();
        assert_eq!((tally.files, tally.bytes, left_out.len()), (counted.files, counted.bytes, 0));
        for (name, data) in &files {
            assert_eq!(&std::fs::read(to.0.join("site").join(name)).unwrap(), data, "{name}");
        }
        assert_eq!(std::fs::read(to.0.join("site").join(&long)).unwrap(), b"long");
        assert!(to.0.join("site/sub/empty").is_dir());
        assert_eq!(copy_folder_out(&fake, &place, &to.0, "/app/site", &Watch::default()).unwrap_err()["code"], "exists");
        assert_eq!(to.names(), ["site"], "no half copy beside it");
    }

    #[test]
    fn an_escaping_entry_is_refused() {
        let head = |path: &str, kind, link: Option<&str>| Head { path: path.into(), kind, hard: false, size: 0, mode: 0o644, uid: 0, gid: 0, link: link.map(String::from) };
        let hard = Head { hard: true, ..head("d/h", NodeKind::File, Some("../../etc/passwd")) };
        let bad = [
            head("../evil", NodeKind::File, None),
            head("d/../../evil", NodeKind::File, None),
            head("/evil", NodeKind::File, None),
            head("other/evil", NodeKind::File, None),
            head("d/l", NodeKind::Link, Some("../out")),
            head("d/l", NodeKind::Link, Some("/etc/passwd")),
            head("d/l", NodeKind::Link, Some("C:/Windows")),
            hard,
        ];
        for entry in bad {
            let temp = Temp::new();
            let said = format!("{entry:?}");
            let tar = pack(&[(head("d", NodeKind::Dir, None), Vec::new()), (entry, Vec::new())]);
            assert!(unpack(&mut tar.as_slice(), &temp.0.join("stage")).is_err(), "{said}");
            assert!(!temp.names().iter().any(|n| n == "evil"), "{said}");
        }
        for name in ["a:b", "sub/nul.txt", "COM1", "dot.", "a\\b"] {
            assert!(host_name(name, true).is_err() && host_name(name, false).is_ok(), "{name}");
        }
        assert!(host_name("sub/common.txt", true).is_ok());
    }

    #[test]
    fn a_cancelled_copy_leaves_nothing_and_a_big_one_says_the_limit() {
        let temp = Temp::new();
        let mut fake = Fake::new();
        fake.put("/app/f", NodeKind::File, b"x", None);
        let place = fake.place();
        let watch = Watch::default();
        watch.cancel.store(true, Ordering::Relaxed);
        assert_eq!(copy_folder_out(&fake, &place, &temp.0, "/app", &watch).unwrap_err()["code"], "cancelled");
        assert!(temp.names().is_empty());
        assert_eq!(copy_folder_in(&fake, &place, &temp.0, "/app", &watch).unwrap_err()["code"], "cancelled");
        assert_eq!(fake.called("push"), 0);
        assert!(within_limits(MAX_FILES + 1, 0).unwrap_err().contains("50000 files, 1024 MB"));
    }

    #[test]
    fn a_copy_starts_only_with_its_own_count() {
        let temp = Temp::new();
        let mut first = Fake::new();
        let place = first.place();
        let host = temp.0.to_str().unwrap().to_string();
        let counted = folder_copy(first, place.clone(), "chat-1", "row", "out", &host, "/etc/nginx", "").unwrap();
        assert!(counted["text"].as_str().unwrap().ends_with(": 1 file, 20 B"), "{counted}");
        let token = counted["confirm"].as_str().unwrap();
        assert_eq!(folder_copy(Fake::new(), place.clone(), "chat-1", "row", "out", &host, "/app", token).unwrap_err()["code"], "conflict");
        let started = folder_copy(Fake::new(), place, "chat-1", "row", "out", &host, "/etc/nginx", token).unwrap();
        let id = started["job"]["id"].as_str().unwrap();
        assert_eq!(job_answer(id, "chat-2", true)["code"], "not_found", "another chat's copy");
        let until = Instant::now() + Duration::from_secs(20);
        while job_answer(id, "chat-1", false)["job"]["state"] == "running" && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(5));
        }
        let job = job_answer(id, "", false);
        assert_eq!((job["job"]["state"].as_str(), job["job"]["bytes"].as_u64()), (Some("done"), Some(20)), "{job}");
        assert!(temp.0.join("nginx/nginx.conf").is_file());
    }

    #[test]
    fn added_changed_and_deleted_are_told_apart() {
        let mut fake = Fake::new();
        fake.mount(json!({"Type": "volume", "Name": "db", "Source": "", "Destination": "/data", "RW": true}));
        fake.diff = Ok(json!({
            "changed": ["/var", "/var/log", "/var/log/old", "/etc", "/etc/hosts", "/data"],
            "added": ["/var/log/a", "/var/log/b", "/var/log/c", "/data/x", "/top"],
            "deleted": ["/etc/motd"],
        })
        .to_string());
        let place = fake.place();
        let out = changes(&fake, &place).unwrap();
        let said: Vec<&str> = out["groups"].as_array().unwrap().iter().map(|g| g["text"].as_str().unwrap()).collect();
        assert_eq!(said, ["/: 1 added", "/etc: 1 deleted", "/var/log: 3 added, 1 changed"]);
        assert_eq!(out["groups"][1]["files"], json!([{"path": "/etc/motd", "change": "deleted"}]));
        assert_eq!((out["left_out"].clone(), out["truncated"].as_bool()), (json!(["/data"]), Some(false)));
        assert!(out["note"].as_str().unwrap().contains("/data"));
        fake.diff = Err("layer not known".into());
        assert!(changes(&fake, &place).unwrap_err()["error"].as_str().unwrap().contains("layer not known"));
    }

    #[test]
    fn a_long_list_is_cut_and_says_so() {
        let mut fake = Fake::new();
        let added: Vec<String> = (0..MAX_CHANGES + 5).map(|i| format!("/app/{i:05}")).collect();
        fake.diff = Ok(json!({ "added": added }).to_string());
        let place = fake.place();
        let out = changes(&fake, &place).unwrap();
        assert_eq!((out["total"].as_u64(), out["truncated"].as_bool()), (Some(2005), Some(true)));
        assert_eq!(out["groups"][0]["files"].as_array().unwrap().len(), MAX_CHANGES);
        assert_eq!(out["groups"][0]["added"], 2005);
        assert!(out["note"].as_str().unwrap().contains("first 2000 of 2005"));
    }

    #[test]
    fn a_write_keeps_the_archives_owners_and_on_windows_goes_through_the_machine() {
        assert_eq!(push_args(Os::Linux, "m", "id", "/app"), ["cp", "--archive=false", "-", "id:/app"]);
        let windows = push_args(Os::Windows, "m", "id", "/my app");
        assert_eq!(windows[..3], ["machine", "ssh", "m"]);
        assert!(windows.len() == 4 && windows[3].contains("--archive=false") && windows[3].contains("'id:/my app'"), "{windows:?}");
    }
}
