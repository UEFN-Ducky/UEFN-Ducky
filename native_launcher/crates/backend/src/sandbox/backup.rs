//! Volume backup and verified restore (S7.16). A named volume is exported (`podman volume
//! export`) into a private archive with a manifest (format version, source identity, byte
//! count, SHA-256 and path/size/mode/owner/hash per entry), checked entry by entry and only
//! then published. A restore always goes into a NEW volume, is read back and compared with
//! the manifest, and the new volume is removed on any failure: a truncated archive makes
//! `import` exit 125 but leaves a partial volume that still answers, so an exit code is never
//! proof. The source volume and earlier backups are never written.
//!
//! Flow: [`preflight`] (writers, space needed, destination) → [`export_volume`] →
//! [`verify`] → [`restore_copy`] → [`cut_over`] (keeps the prior mapping for [`undo`]).
//! [`guard_engine_removal`] blocks an engine removal or rebuild while data is unresolved.
//! Archive contents never leave this module: [`Backup::summary`] carries counts only, for
//! telemetry, chats and MCP.

#![allow(clippy::disallowed_methods)] // sync code only (no async fn here): async callers wrap it in spawn_blocking

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

pub const FORMAT_VERSION: u32 = 1;
const BLOCK: usize = 512;
/// The largest pax / GNU long-name record accepted.
const META_MAX: u64 = 1 << 20;

/// The engine side. Production is [`PodmanIo`]; tests use a fake.
pub trait VolumeIo {
    /// Running containers that mount `engine` (they could write while it is read).
    fn writers(&self, engine: &str) -> Result<Vec<String>, String>;
    fn exists(&self, engine: &str) -> Result<bool, String>;
    fn export(&self, engine: &str, out: &mut dyn Write) -> Result<(), String>;
    fn create(&self, engine: &str) -> Result<(), String>;
    fn import(&self, engine: &str, input: &mut dyn Read) -> Result<(), String>;
    fn remove(&self, engine: &str) -> Result<(), String>;
}

/// Which volume a backup came from.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Source {
    pub chat: String,
    pub project: String,
    pub name: String,
    pub engine: String,
}

#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub max_archive_bytes: u64,
    pub max_entries: u64,
    /// Sum of file sizes the archive may declare (bounds expansion).
    pub max_content_bytes: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self { max_archive_bytes: 64 << 30, max_entries: 1_000_000, max_content_bytes: 64 << 30 }
    }
}

/// How the caller made sure nothing writes while the volume is read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Consistency {
    /// Every writer is stopped; rechecked right before the export.
    WritersStopped,
    /// The caller made and verified an app-consistent snapshot; live writers are allowed.
    VerifiedSnapshot,
}

/// What a backup will do, shown before it starts. `blockers` empty = it may start.
#[derive(Clone, Debug)]
pub struct Preflight {
    pub source: Source,
    pub writers: Vec<String>,
    pub needed_bytes: u64,
    pub free_bytes: u64,
    pub destination: PathBuf,
    pub consistency: Consistency,
    pub blockers: Vec<String>,
    /// The person asked for a protected backup: its manifest says so ([`Manifest::protected`]).
    pub protected: bool,
}

impl Preflight {
    pub fn summary(&self) -> Value {
        json!({"source": self.source, "writers": self.writers, "needed_bytes": self.needed_bytes,
               "free_bytes": self.free_bytes, "destination": self.destination, "blockers": self.blockers})
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntryKind {
    File,
    Dir,
    Symlink,
    Hardlink,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub path: String,
    pub kind: EntryKind,
    pub size: u64,
    pub mode: u32,
    pub uid: u64,
    pub gid: u64,
    /// Content hash (files, and hard links: their target's).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    /// Symlink target, or the hard link's target path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub format: u32,
    pub source: Source,
    pub created: u64,
    /// The archive's file name, next to the manifest.
    pub archive: String,
    pub archive_bytes: u64,
    pub sha256: String,
    pub entries: Vec<Entry>,
    /// A protected backup: kept as the volume's recovery copy (`cli::read_backups`). Manifests
    /// written before this field read false.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub protected: bool,
}

#[derive(Clone, Debug)]
pub struct Backup {
    pub archive: PathBuf,
    pub manifest_path: PathBuf,
    pub manifest: Manifest,
}

impl Backup {
    /// Counts and identity only: safe for telemetry, chats and MCP (no names, no data).
    pub fn summary(&self) -> Value {
        let m = &self.manifest;
        json!({"format": m.format, "source": m.source, "created": m.created, "archive_bytes": m.archive_bytes,
               "sha256": m.sha256, "entries": m.entries.len(), "manifest": self.manifest_path})
    }
}

/// A restored, read-back-verified copy. Only [`restore_copy`] makes one.
#[derive(Clone, Debug)]
#[allow(clippy::manual_non_exhaustive)] // the private field keeps other modules of this crate from making one too
pub struct Restored {
    pub engine: String,
    pub from: PathBuf,
    pub entries: usize,
    _verified: (),
}

/// A switched service, with its prior volume for [`undo`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cutover {
    pub service: String,
    pub prior: String,
    pub restored: String,
}

// ---------------------------------------------------------------------------------------
// Preflight and export

/// Collect writers, space and destination. Refusals become `blockers`; an `Err` is an
/// engine failure. `size_bytes` is the volume's recorded size, `free_bytes` the
/// destination disk's free space, `forbidden` the VM, worktree and prune roots.
pub fn preflight(io: &dyn VolumeIo, source: &Source, size_bytes: u64, free_bytes: u64, destination: &Path, forbidden: &[PathBuf], consistency: Consistency) -> Result<Preflight, String> {
    let writers = io.writers(&source.engine)?;
    // tar headers and padding: ~1 block per entry; 10% + 1 MiB covers small-file volumes.
    let needed_bytes = size_bytes.saturating_add(size_bytes / 10).saturating_add(1 << 20);
    let mut blockers = Vec::new();
    if !writers.is_empty() && consistency == Consistency::WritersStopped {
        blockers.push(format!("stop the writers first ({}) or make a verified app-consistent snapshot", writers.join(", ")));
    }
    if free_bytes < needed_bytes {
        blockers.push(format!("not enough space: {needed_bytes} bytes needed, {free_bytes} free at the destination"));
    }
    if !destination.is_absolute() {
        blockers.push("the destination must be an absolute path".into());
    }
    if let Some(root) = forbidden.iter().find(|root| inside(destination, root)) {
        blockers.push(format!("the destination is inside {} (VM, worktree or prune path); archives stay outside them", root.display()));
    }
    Ok(Preflight { source: source.clone(), writers, needed_bytes, free_bytes, destination: destination.to_path_buf(), consistency, blockers, protected: false })
}

fn inside(child: &Path, root: &Path) -> bool {
    let canon = |p: &Path| fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    child.starts_with(root) || canon(child).starts_with(canon(root))
}

fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 128 && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

fn private_dir(dir: &Path) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// A restore's own read-back file beside `archive`: one name per call (process and count), so
/// two restores of one backup at once never remove each other's (with one name per backup,
/// one's clean-up removed the file the other was about to read: os error 2).
fn readback_temp(dir: &Path, archive: &str) -> PathBuf {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    dir.join(format!("{archive}.{}-{}.readback.partial", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)))
}

fn private_new(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

fn disk_full(text: &str) -> bool {
    let t = text.to_lowercase();
    ["no space left", "not enough space", "disk full", "enospc", "os error 28", "os error 112"].iter().any(|k| t.contains(k))
}

fn explain(what: &str, error: impl ToString) -> String {
    let e = error.to_string();
    if disk_full(&e) {
        format!("{what}: disk full (ENOSPC): {e}")
    } else {
        format!("{what}: {e}")
    }
}

/// Removes its files on drop unless disarmed: no partial archive survives a failure.
struct Cleanup(Vec<PathBuf>);

impl Drop for Cleanup {
    fn drop(&mut self) {
        for path in &self.0 {
            let _ = fs::remove_file(path);
        }
    }
}

/// The export stream: hashes, counts, bounds, reports progress and honours cancel.
struct Sink<'a> {
    file: File,
    hasher: Sha256,
    bytes: u64,
    limit: u64,
    progress: &'a mut dyn FnMut(u64),
    cancel: &'a AtomicBool,
}

impl Write for Sink<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.cancel.load(Ordering::Relaxed) {
            // never ErrorKind::Interrupted: write_all and io::copy retry that kind forever
            return Err(io::Error::other("cancelled"));
        }
        if self.bytes + buf.len() as u64 > self.limit {
            return Err(io::Error::other(format!("the archive is bigger than the {} byte limit", self.limit)));
        }
        self.file.write_all(buf)?;
        self.hasher.update(buf);
        self.bytes += buf.len() as u64;
        (self.progress)(self.bytes);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

/// Stream the volume into `<destination>/<id>.tar` with `<id>.manifest.json`. Both are
/// written as `.partial`, checked, then renamed (archive first, manifest last: a backup
/// exists only once its manifest does). An existing backup with that id is never touched.
pub fn export_volume(io: &dyn VolumeIo, pf: &Preflight, id: &str, created: u64, limits: &Limits, progress: &mut dyn FnMut(u64), cancel: &AtomicBool) -> Result<Backup, String> {
    if !pf.blockers.is_empty() {
        return Err(format!("backup refused: {}", pf.blockers.join("; ")));
    }
    if !valid_id(id) {
        return Err(format!("backup id {id:?} must be letters, digits, - or _"));
    }
    if pf.consistency == Consistency::WritersStopped {
        let writers = io.writers(&pf.source.engine)?;
        if !writers.is_empty() {
            return Err(format!("backup refused: {} started writing since the preflight", writers.join(", ")));
        }
    }
    let dir = &pf.destination;
    private_dir(dir).map_err(|e| explain("cannot create the backup folder", e))?;
    let archive = dir.join(format!("{id}.tar"));
    let manifest_path = dir.join(format!("{id}.manifest.json"));
    if archive.exists() || manifest_path.exists() {
        return Err(format!("a backup named {id} already exists there; pick another id"));
    }
    let archive_part = dir.join(format!("{id}.tar.partial"));
    let manifest_part = dir.join(format!("{id}.manifest.json.partial"));
    let cleanup = Cleanup(vec![archive_part.clone(), manifest_part.clone()]);
    // leftovers of a crashed run with this id are ours; they would block create_new
    let _ = fs::remove_file(&archive_part);
    let _ = fs::remove_file(&manifest_part);

    let file = private_new(&archive_part).map_err(|e| explain("cannot create the archive", e))?;
    let mut sink = Sink { file, hasher: Sha256::new(), bytes: 0, limit: limits.max_archive_bytes, progress, cancel };
    io.export(&pf.source.engine, &mut sink).map_err(|e| explain("export failed", e))?;
    sink.flush().and_then(|_| sink.file.sync_all()).map_err(|e| explain("cannot write the archive", e))?;
    if cancel.load(Ordering::Relaxed) {
        return Err("export: cancelled".into());
    }
    let (bytes, sha256) = (sink.bytes, hex(&sink.hasher.finalize()));

    let scan = scan(&mut BufReader::new(File::open(&archive_part).map_err(|e| e.to_string())?), limits).map_err(|e| format!("the export is not a safe archive: {e}"))?;
    let manifest = Manifest { format: FORMAT_VERSION, source: pf.source.clone(), created, archive: format!("{id}.tar"), archive_bytes: bytes, sha256, entries: scan, protected: pf.protected };
    let text = serde_json::to_vec_pretty(&manifest).map_err(|e| e.to_string())?;
    let mut mf = private_new(&manifest_part).map_err(|e| explain("cannot create the manifest", e))?;
    mf.write_all(&text).and_then(|_| mf.sync_all()).map_err(|e| explain("cannot write the manifest", e))?;
    drop(mf);

    fs::rename(&archive_part, &archive).map_err(|e| explain("cannot publish the archive", e))?;
    if let Err(e) = fs::rename(&manifest_part, &manifest_path) {
        let _ = fs::remove_file(&archive);
        return Err(explain("cannot publish the manifest", e));
    }
    drop(cleanup);
    Ok(Backup { archive, manifest_path, manifest })
}

// ---------------------------------------------------------------------------------------
// Verify and restore

/// Re-hash the archive and re-read every entry; both must match the manifest.
pub fn verify(manifest_path: &Path, limits: &Limits) -> Result<Backup, String> {
    let text = fs::read(manifest_path).map_err(|e| format!("cannot read the manifest: {e}"))?;
    let manifest: Manifest = serde_json::from_slice(&text).map_err(|e| format!("the manifest is damaged: {e}"))?;
    if manifest.format != FORMAT_VERSION {
        return Err(format!("backup format {} is not supported (this Ducky reads {FORMAT_VERSION})", manifest.format));
    }
    if !valid_id(manifest.archive.strip_suffix(".tar").unwrap_or("")) {
        return Err("the manifest names an unsafe archive file".into());
    }
    let archive = manifest_path.parent().unwrap_or(Path::new(".")).join(&manifest.archive);
    let mut file = File::open(&archive).map_err(|e| format!("the archive is missing: {e}"))?;
    let (bytes, sha256) = hash_file(&mut file, limits.max_archive_bytes)?;
    if bytes != manifest.archive_bytes || sha256 != manifest.sha256 {
        return Err(format!("the archive does not match its manifest ({bytes} of {} bytes, or a different hash)", manifest.archive_bytes));
    }
    let entries = scan(&mut BufReader::new(File::open(&archive).map_err(|e| e.to_string())?), limits)?;
    if let Some(diff) = differ(&manifest.entries, &entries, true) {
        return Err(format!("the archive does not match its manifest: {diff}"));
    }
    Ok(Backup { archive, manifest_path: manifest_path.to_path_buf(), manifest })
}

fn hash_file(file: &mut File, limit: u64) -> Result<(u64, String), String> {
    let mut hasher = Sha256::new();
    let mut bytes = 0u64;
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            return Ok((bytes, hex(&hasher.finalize())));
        }
        bytes += n as u64;
        if bytes > limit {
            return Err(format!("the archive is bigger than the {limit} byte limit"));
        }
        hasher.update(&buf[..n]);
    }
}

struct CancelReader<'a, R> {
    inner: R,
    cancel: &'a AtomicBool,
}

impl<R: Read> Read for CancelReader<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.cancel.load(Ordering::Relaxed) {
            // never ErrorKind::Interrupted: io::copy and read_to_end retry that kind forever
            return Err(io::Error::other("cancelled"));
        }
        self.inner.read(buf)
    }
}

/// Restore a verified backup into the NEW volume `new_engine` (owned by `chat`/`project`),
/// then read it back and compare it with the manifest. On any failure (cancel, corrupt
/// input, exit 125, ENOSPC, a mismatch) the new volume is removed; the source volume and
/// the backup are never written.
pub fn restore_copy(io: &dyn VolumeIo, manifest_path: &Path, chat: &str, project: &str, new_engine: &str, limits: &Limits, cancel: &AtomicBool) -> Result<Restored, String> {
    let backup = verify(manifest_path, limits)?;
    let src = &backup.manifest.source;
    if src.chat != chat || src.project != project {
        return Err(format!("this backup belongs to another owner ({}/{}); restore refused", src.project, src.name));
    }
    if new_engine.trim().is_empty() || new_engine == src.engine {
        return Err("restore goes into a new volume, never over the source".into());
    }
    if io.exists(new_engine)? {
        return Err(format!("{new_engine} already exists; restore only into a new volume"));
    }
    io.create(new_engine).map_err(|e| explain("cannot create the new volume", e))?;
    match fill_and_check(io, &backup, new_engine, limits, cancel) {
        Ok(entries) => Ok(Restored { engine: new_engine.into(), from: backup.manifest_path, entries, _verified: () }),
        Err(e) => match io.remove(new_engine) {
            Ok(()) => Err(format!("{e} (the new volume was removed)")),
            Err(r) => Err(format!("{e}; removing the new volume {new_engine} also failed, remove it before using it: {r}")),
        },
    }
}

fn fill_and_check(io: &dyn VolumeIo, backup: &Backup, new_engine: &str, limits: &Limits, cancel: &AtomicBool) -> Result<usize, String> {
    let file = File::open(&backup.archive).map_err(|e| e.to_string())?;
    let mut input = CancelReader { inner: BufReader::new(file), cancel };
    io.import(new_engine, &mut input).map_err(|e| explain("import failed", e))?;
    if cancel.load(Ordering::Relaxed) {
        return Err("restore: cancelled".into());
    }
    // ponytail: read-back goes through a temp file next to the archive (needs the volume's
    // size free again); stream it through a pipe if that space matters.
    let dir = backup.archive.parent().unwrap_or(Path::new("."));
    let temp = readback_temp(dir, &backup.manifest.archive);
    let _cleanup = Cleanup(vec![temp.clone()]);
    let _ = fs::remove_file(&temp);
    let mut sink = Sink { file: private_new(&temp).map_err(|e| explain("cannot create the read-back file", e))?, hasher: Sha256::new(), bytes: 0, limit: limits.max_archive_bytes, progress: &mut |_: u64| {}, cancel };
    io.export(new_engine, &mut sink).map_err(|e| explain("read-back failed", e))?;
    sink.flush().map_err(|e| explain("read-back failed", e))?;
    drop(sink);
    let got = scan(&mut BufReader::new(File::open(&temp).map_err(|e| e.to_string())?), limits).map_err(|e| format!("the restored volume does not read back: {e}"))?;
    match differ(&backup.manifest.entries, &got, false) {
        Some(diff) => Err(format!("the restored volume differs from the backup: {diff}")),
        None => Ok(got.len()),
    }
}

/// The first difference, by path only (never content). `strict` compares the volume root
/// and link kinds too; a read-back skips the root (the new volume's own) and treats a hard
/// link like the file it shares (which one is the link depends on walk order).
fn differ(want: &[Entry], got: &[Entry], strict: bool) -> Option<String> {
    type Key = (EntryKind, u64, u32, u64, u64, Option<String>, Option<String>);
    let key = |e: &Entry| -> Key {
        if strict {
            return (e.kind, e.size, e.mode, e.uid, e.gid, e.sha256.clone(), e.link.clone());
        }
        match e.kind {
            EntryKind::Hardlink => (EntryKind::File, e.size, e.mode, e.uid, e.gid, e.sha256.clone(), None),
            kind => (kind, e.size, e.mode, e.uid, e.gid, e.sha256.clone(), e.link.clone()),
        }
    };
    let map = |list: &[Entry]| -> BTreeMap<String, Key> { list.iter().filter(|e| strict || e.path != ".").map(|e| (e.path.clone(), key(e))).collect() };
    let (a, b) = (map(want), map(got));
    for (path, k) in &a {
        match b.get(path) {
            None => return Some(format!("{path} is missing")),
            Some(other) if other != k => return Some(format!("{path} has a different type, size, mode, owner or content")),
            _ => {}
        }
    }
    b.keys().find(|p| !a.contains_key(*p)).map(|p| format!("{p} is not in the backup"))
}

// ---------------------------------------------------------------------------------------
// Cutover and engine removal

/// Point a STOPPED service at the restored copy. `apply` does the switch; if it fails the
/// mapping stays on the prior volume. The prior volume is kept for [`undo`].
pub fn cut_over(mappings: &mut BTreeMap<String, String>, service: &str, restored: &Restored, service_stopped: bool, apply: impl FnOnce(&str) -> Result<(), String>) -> Result<Cutover, String> {
    if !service_stopped {
        return Err(format!("stop {service} before switching it to {}", restored.engine));
    }
    let prior = mappings.get(service).cloned().ok_or_else(|| format!("{service} has no volume mapping to switch"))?;
    apply(&restored.engine).map_err(|e| format!("switching {service} failed; it still uses {prior}: {e}"))?;
    mappings.insert(service.into(), restored.engine.clone());
    Ok(Cutover { service: service.into(), prior, restored: restored.engine.clone() })
}

/// Switch the service back to its prior volume.
pub fn undo(mappings: &mut BTreeMap<String, String>, cut: &Cutover, apply: impl FnOnce(&str) -> Result<(), String>) -> Result<(), String> {
    apply(&cut.prior).map_err(|e| format!("undo failed; {} still uses {}: {e}", cut.service, cut.restored))?;
    mappings.insert(cut.service.clone(), cut.prior.clone());
    Ok(())
}

/// An engine removal or rebuild waits until the owner resolved (backed up, moved or chose
/// to drop) every volume that still holds data.
pub fn guard_engine_removal(volumes: &[String], resolved: &BTreeSet<String>) -> Result<(), String> {
    let left: Vec<&str> = volumes.iter().filter(|v| !resolved.contains(*v)).map(String::as_str).collect();
    if left.is_empty() {
        Ok(())
    } else {
        Err(format!("the engine still holds data the owner has not resolved: {}; back it up or delete it first", left.join(", ")))
    }
}

// ---------------------------------------------------------------------------------------
// Podman

/// [`VolumeIo`] over Podman. `podman` builds a ready command for the given arguments
/// (the wiring owner passes the VM's `EngineCmd::command`).
pub struct PodmanIo {
    pub podman: Box<dyn Fn(&[&str]) -> Command + Send + Sync>,
}

fn finish(child: std::process::Child, what: &str) -> Result<(), String> {
    let out = child.wait_with_output().map_err(|e| e.to_string())?;
    if out.status.success() {
        Ok(())
    } else {
        Err(format!("{what} exited {}: {}", out.status.code().map_or("by signal".into(), |c| c.to_string()), String::from_utf8_lossy(&out.stderr).trim()))
    }
}

impl PodmanIo {
    fn cmd(&self, args: &[&str]) -> Command {
        (self.podman)(args)
    }

    fn output(&self, args: &[&str]) -> Result<std::process::Output, String> {
        self.cmd(args).stdin(Stdio::null()).output().map_err(|e| format!("podman did not start: {e}"))
    }
}

impl VolumeIo for PodmanIo {
    fn writers(&self, engine: &str) -> Result<Vec<String>, String> {
        let filter = format!("volume={engine}");
        let out = self.output(&["ps", "--filter", filter.as_str(), "--format", "{{.Names}}"])?;
        if !out.status.success() {
            return Err(format!("podman ps failed: {}", String::from_utf8_lossy(&out.stderr).trim()));
        }
        Ok(String::from_utf8_lossy(&out.stdout).lines().map(str::trim).filter(|l| !l.is_empty()).map(String::from).collect())
    }

    fn exists(&self, engine: &str) -> Result<bool, String> {
        let out = self.output(&["volume", "exists", engine])?;
        match out.status.code() {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            _ => Err(format!("podman volume exists failed: {}", String::from_utf8_lossy(&out.stderr).trim())),
        }
    }

    fn export(&self, engine: &str, out: &mut dyn Write) -> Result<(), String> {
        let mut child = self.cmd(&["volume", "export", engine]).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().map_err(|e| format!("podman did not start: {e}"))?;
        let mut stdout = child.stdout.take().expect("piped");
        if let Err(e) = io::copy(&mut stdout, out) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(e.to_string());
        }
        drop(stdout);
        finish(child, "podman volume export")
    }

    fn create(&self, engine: &str) -> Result<(), String> {
        let out = self.output(&["volume", "create", engine])?;
        if out.status.success() {
            Ok(())
        } else {
            Err(format!("podman volume create failed: {}", String::from_utf8_lossy(&out.stderr).trim()))
        }
    }

    fn import(&self, engine: &str, input: &mut dyn Read) -> Result<(), String> {
        let mut child = self.cmd(&["volume", "import", engine, "-"]).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::piped()).spawn().map_err(|e| format!("podman did not start: {e}"))?;
        let mut stdin = child.stdin.take().expect("piped");
        let copied = io::copy(input, &mut stdin);
        drop(stdin);
        if let Err(e) = copied {
            let _ = child.kill();
            let _ = child.wait();
            return Err(e.to_string());
        }
        finish(child, "podman volume import")
    }

    fn remove(&self, engine: &str) -> Result<(), String> {
        let out = self.output(&["volume", "rm", engine])?;
        if out.status.success() {
            Ok(())
        } else {
            Err(format!("podman volume rm failed: {}", String::from_utf8_lossy(&out.stderr).trim()))
        }
    }
}

// ---------------------------------------------------------------------------------------
// Tar reading (ustar, pax and GNU long names; nothing is ever extracted to the host)

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

struct Counted<'a> {
    inner: &'a mut dyn Read,
    n: u64,
    limit: u64,
}

impl Read for Counted<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.n += n as u64;
        if self.n > self.limit {
            return Err(io::Error::other(format!("the archive is bigger than the {} byte limit", self.limit)));
        }
        Ok(n)
    }
}

/// One block; `false` at a clean end of input, an error inside a block.
fn read_block(r: &mut impl Read, block: &mut [u8; BLOCK]) -> Result<bool, String> {
    let mut got = 0;
    while got < BLOCK {
        let n = r.read(&mut block[got..]).map_err(|e| e.to_string())?;
        if n == 0 {
            return if got == 0 { Ok(false) } else { Err("the archive is truncated inside a header".into()) };
        }
        got += n;
    }
    Ok(true)
}

/// Read `size` bytes of entry data plus padding, feeding them to `each`.
fn read_data(r: &mut impl Read, size: u64, mut each: impl FnMut(&[u8])) -> Result<(), String> {
    let padded = size.div_ceil(BLOCK as u64) * BLOCK as u64;
    let mut left = padded;
    let mut buf = vec![0u8; 64 * 1024];
    while left > 0 {
        let want = left.min(buf.len() as u64) as usize;
        let n = r.read(&mut buf[..want]).map_err(|e| e.to_string())?;
        if n == 0 {
            return Err("the archive is truncated inside an entry".into());
        }
        let done = padded - left;
        if done < size {
            each(&buf[..n.min((size - done) as usize)]);
        }
        left -= n as u64;
    }
    Ok(())
}

fn field(bytes: &[u8]) -> &[u8] {
    &bytes[..bytes.iter().position(|b| *b == 0).unwrap_or(bytes.len())]
}

fn num(bytes: &[u8]) -> Result<u64, String> {
    if bytes[0] & 0x80 != 0 {
        // base-256 (GNU/Go for big values); negative numbers are refused
        if bytes[0] & 0x40 != 0 {
            return Err("negative number in a header".into());
        }
        let mut v = u64::from(bytes[0] & 0x3f);
        for b in &bytes[1..] {
            v = v.checked_mul(256).and_then(|v| v.checked_add(u64::from(*b))).ok_or("number too big in a header")?;
        }
        return Ok(v);
    }
    let text = std::str::from_utf8(field(bytes)).map_err(|_| "bad number in a header")?.trim();
    if text.is_empty() {
        return Ok(0);
    }
    u64::from_str_radix(text, 8).map_err(|_| "bad number in a header".into())
}

fn check_sum(block: &[u8; BLOCK]) -> Result<(), String> {
    let want = num(&block[148..156])?;
    let got: u64 = block.iter().enumerate().map(|(i, b)| if (148..156).contains(&i) { 32 } else { u64::from(*b) }).sum();
    if want == got {
        Ok(())
    } else {
        Err("a header checksum is wrong (corrupt archive)".into())
    }
}

fn parse_pax(data: &[u8]) -> Result<BTreeMap<String, String>, String> {
    let mut out = BTreeMap::new();
    let mut rest = data;
    while !rest.is_empty() {
        let space = rest.iter().position(|b| *b == b' ').ok_or("bad pax record")?;
        let len: usize = std::str::from_utf8(&rest[..space]).ok().and_then(|s| s.parse().ok()).ok_or("bad pax record")?;
        if len <= space + 1 || len > rest.len() || rest[len - 1] != b'\n' {
            return Err("bad pax record".into());
        }
        let kv = std::str::from_utf8(&rest[space + 1..len - 1]).map_err(|_| "a pax record is not UTF-8")?;
        let (k, v) = kv.split_once('=').ok_or("bad pax record")?;
        out.insert(k.to_string(), v.to_string());
        rest = &rest[len..];
    }
    Ok(out)
}

/// An archive path relative to the volume root, or a refusal.
fn clean_path(raw: &[u8]) -> Result<String, String> {
    let s = std::str::from_utf8(raw).map_err(|_| "an entry name is not UTF-8")?;
    if s.contains('\0') || s.starts_with('/') {
        return Err(format!("unsafe entry path {s:?}"));
    }
    let parts: Vec<&str> = s.split('/').filter(|p| !p.is_empty() && *p != ".").collect();
    if parts.contains(&"..") {
        return Err(format!("unsafe entry path {s:?}"));
    }
    Ok(if parts.is_empty() { ".".into() } else { parts.join("/") })
}

/// A symlink must stay inside the volume, resolved from its own folder.
fn check_symlink(path: &str, target: &str) -> Result<(), String> {
    if path == "." || target.is_empty() || target.starts_with('/') {
        return Err(format!("the link {path:?} points outside the volume"));
    }
    let mut stack: Vec<&str> = path.split('/').collect();
    stack.pop();
    for part in target.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                stack.pop().ok_or_else(|| format!("the link {path:?} points outside the volume"))?;
            }
            p => stack.push(p),
        }
    }
    Ok(())
}

/// Read a whole tar stream: every entry checked, every file hashed, sorted by path.
fn scan(input: &mut dyn Read, limits: &Limits) -> Result<Vec<Entry>, String> {
    let mut r = Counted { inner: input, n: 0, limit: limits.max_archive_bytes };
    let mut entries: BTreeMap<String, Entry> = BTreeMap::new();
    let mut content = 0u64;
    let mut pax: BTreeMap<String, String> = BTreeMap::new();
    let (mut long_name, mut long_link): (Option<Vec<u8>>, Option<Vec<u8>>) = (None, None);
    let mut block = [0u8; BLOCK];
    loop {
        if !read_block(&mut r, &mut block)? {
            return Err("the archive is truncated: it ends before the end-of-archive marker".into());
        }
        if block.iter().all(|b| *b == 0) {
            break;
        }
        check_sum(&block)?;
        let typeflag = block[156];
        let header_size = num(&block[124..136])?;
        if matches!(typeflag, b'x' | b'g' | b'L' | b'K') {
            if header_size > META_MAX {
                return Err("an extended header is too big".into());
            }
            let mut data = Vec::new();
            read_data(&mut r, header_size, |chunk| data.extend_from_slice(chunk))?;
            match typeflag {
                b'x' => pax = parse_pax(&data)?,
                b'g' => {}
                b'L' => long_name = Some(field(&data).to_vec()),
                _ => long_link = Some(field(&data).to_vec()),
            }
            continue;
        }
        if entries.len() as u64 >= limits.max_entries {
            return Err(format!("the archive has more than {} entries", limits.max_entries));
        }
        let pax_num = |key: &str, fallback: u64| -> Result<u64, String> { pax.get(key).map_or(Ok(fallback), |v| v.parse().map_err(|_| format!("bad pax {key}"))) };
        let size = pax_num("size", header_size)?;
        let uid = pax_num("uid", num(&block[108..116])?)?;
        let gid = pax_num("gid", num(&block[116..124])?)?;
        let mode = (num(&block[100..108])? & 0o7777) as u32;
        let raw_name = match (pax.get("path"), long_name.take()) {
            (Some(p), _) => p.clone().into_bytes(),
            (None, Some(n)) => n,
            (None, None) => {
                let name = field(&block[0..100]);
                let prefix = field(&block[345..500]);
                if &block[257..262] == b"ustar" && !prefix.is_empty() {
                    [prefix, b"/", name].concat()
                } else {
                    name.to_vec()
                }
            }
        };
        let raw_link = match (pax.get("linkpath"), long_link.take()) {
            (Some(p), _) => p.clone().into_bytes(),
            (None, Some(n)) => n,
            (None, None) => field(&block[157..257]).to_vec(),
        };
        pax.clear();
        let path = clean_path(&raw_name)?;
        if entries.contains_key(&path) {
            return Err(format!("{path:?} appears twice in the archive"));
        }
        let kind = match typeflag {
            b'0' | 0 | b'7' => EntryKind::File,
            b'1' => EntryKind::Hardlink,
            b'2' => EntryKind::Symlink,
            b'5' => EntryKind::Dir,
            b'3' | b'4' => return Err(format!("{path:?} is a device; devices are refused")),
            b'6' => return Err(format!("{path:?} is a FIFO; special files are refused")),
            other => return Err(format!("{path:?} has an unsupported entry type {:?}", other as char)),
        };
        let mut entry = Entry { path: path.clone(), kind, size: 0, mode, uid, gid, sha256: None, link: None };
        match kind {
            EntryKind::File => {
                content = content.saturating_add(size);
                if content > limits.max_content_bytes {
                    return Err(format!("the archive expands past the {} byte limit", limits.max_content_bytes));
                }
                let mut hasher = Sha256::new();
                read_data(&mut r, size, |chunk| hasher.update(chunk))?;
                entry.size = size;
                entry.sha256 = Some(hex(&hasher.finalize()));
            }
            EntryKind::Dir => read_data(&mut r, size, |_| {})?,
            EntryKind::Symlink => {
                read_data(&mut r, size, |_| {})?;
                let target = String::from_utf8(raw_link).map_err(|_| format!("the link {path:?} is not UTF-8"))?;
                check_symlink(&path, &target)?;
                entry.link = Some(target);
            }
            EntryKind::Hardlink => {
                read_data(&mut r, size, |_| {})?;
                let target = clean_path(&raw_link)?;
                let shared = entries.get(&target).filter(|t| matches!(t.kind, EntryKind::File | EntryKind::Hardlink)).ok_or_else(|| format!("the hard link {path:?} points outside the archive"))?;
                entry.size = shared.size;
                entry.sha256 = shared.sha256.clone();
                entry.link = Some(target);
            }
        }
        entries.insert(path, entry);
    }
    // Only zero padding may follow the end marker.
    let mut rest = [0u8; BLOCK];
    loop {
        let n = r.read(&mut rest).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        if rest[..n].iter().any(|b| *b != 0) {
            return Err("data follows the end-of-archive marker".into());
        }
    }
    Ok(entries.into_values().collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    #[test]
    fn two_restores_of_one_backup_read_back_through_their_own_files() {
        let dir = Path::new("C:/d/sandbox-backups/chat-1");
        let (a, b) = (readback_temp(dir, "data-1797789880.tar"), readback_temp(dir, "data-1797789880.tar"));
        assert_ne!(a, b, "one name for both: one's clean-up removes the other's read-back");
        for temp in [&a, &b] {
            assert_eq!(temp.parent(), Some(dir), "beside the archive");
            let name = temp.file_name().unwrap().to_string_lossy();
            assert!(name.starts_with("data-1797789880.tar.") && name.ends_with(".readback.partial"), "{name}");
        }
    }

    // --- a tiny tar writer ------------------------------------------------------------

    fn octal(out: &mut [u8], v: u64) {
        let s = format!("{:0width$o}\0", v, width = out.len() - 1);
        out.copy_from_slice(s.as_bytes());
    }

    fn header(name: &str, typeflag: u8, size: u64, mode: u32, uid: u64, gid: u64, link: &str) -> [u8; BLOCK] {
        let mut h = [0u8; BLOCK];
        assert!(name.len() <= 100 && link.len() <= 100);
        h[..name.len()].copy_from_slice(name.as_bytes());
        octal(&mut h[100..108], u64::from(mode));
        octal(&mut h[108..116], uid);
        octal(&mut h[116..124], gid);
        octal(&mut h[124..136], size);
        octal(&mut h[136..148], 0);
        h[156] = typeflag;
        h[157..157 + link.len()].copy_from_slice(link.as_bytes());
        h[257..263].copy_from_slice(b"ustar\0");
        h[263..265].copy_from_slice(b"00");
        h[148..156].copy_from_slice(b"        ");
        let sum: u64 = h.iter().map(|b| u64::from(*b)).sum();
        let s = format!("{sum:06o}\0 ");
        h[148..156].copy_from_slice(s.as_bytes());
        h
    }

    #[derive(Default)]
    struct Tar(Vec<u8>);

    impl Tar {
        fn raw(mut self, name: &str, typeflag: u8, data: &[u8], mode: u32, uid: u64, link: &str) -> Self {
            self.0.extend_from_slice(&header(name, typeflag, data.len() as u64, mode, uid, uid, link));
            self.0.extend_from_slice(data);
            let pad = (BLOCK - data.len() % BLOCK) % BLOCK;
            self.0.extend(vec![0u8; pad]);
            self
        }
        fn dir(self, name: &str, mode: u32) -> Self {
            self.raw(name, b'5', b"", mode, 0, "")
        }
        fn file(self, name: &str, data: &[u8], mode: u32, uid: u64) -> Self {
            self.raw(name, b'0', data, mode, uid, "")
        }
        /// A file whose name travels in a pax record (how Podman writes non-ASCII names).
        fn pax_file(self, name: &str, data: &[u8], mode: u32, uid: u64) -> Self {
            let body = format!(" path={name}\n");
            let mut len = body.len() + 1;
            while format!("{len}{body}").len() != len {
                len += 1;
            }
            let record = format!("{len}{body}");
            self.raw("PaxHeaders/0", b'x', record.as_bytes(), 0o644, 0, "").file("placeholder", data, mode, uid)
        }
        fn symlink(self, name: &str, target: &str) -> Self {
            self.raw(name, b'2', b"", 0o777, 0, target)
        }
        fn hardlink(self, name: &str, target: &str) -> Self {
            self.raw(name, b'1', b"", 0o644, 0, target)
        }
        fn finish(mut self) -> Vec<u8> {
            self.0.extend(vec![0u8; 2 * BLOCK]);
            self.0
        }
    }

    fn shop_db() -> Vec<u8> {
        Tar::default()
            .dir("./", 0o755)
            .dir("data/", 0o700)
            .file("data/orders.db", b"order 42: two lamps", 0o640, 999)
            .pax_file("data/données-ζ-注文.txt", "café ☕".as_bytes(), 0o600, 1001)
            .symlink("data/current", "orders.db")
            .hardlink("data/orders.bak", "data/orders.db")
            .finish()
    }

    // --- a fake engine -----------------------------------------------------------------

    #[derive(Clone, Copy, PartialEq, Debug)]
    enum Import {
        Ok,
        /// Keeps half the data, exits 125 (what Podman does with a truncated archive).
        Truncated125,
        /// Keeps half the data and claims success.
        PartialOk,
        /// Out of space.
        Full,
    }

    struct Fake {
        vols: RefCell<BTreeMap<String, Vec<u8>>>,
        writers: RefCell<Vec<String>>,
        export_fails_after: Cell<Option<usize>>,
        import: Cell<Import>,
    }

    impl Fake {
        fn with(engine: &str, data: Vec<u8>) -> Fake {
            Fake { vols: RefCell::new(BTreeMap::from([(engine.to_string(), data)])), writers: RefCell::new(Vec::new()), export_fails_after: Cell::new(None), import: Cell::new(Import::Ok) }
        }
        fn has(&self, engine: &str) -> bool {
            self.vols.borrow().contains_key(engine)
        }
    }

    impl VolumeIo for Fake {
        fn writers(&self, _: &str) -> Result<Vec<String>, String> {
            Ok(self.writers.borrow().clone())
        }
        fn exists(&self, engine: &str) -> Result<bool, String> {
            Ok(self.has(engine))
        }
        fn export(&self, engine: &str, out: &mut dyn Write) -> Result<(), String> {
            let data = self.vols.borrow().get(engine).cloned().ok_or("no such volume")?;
            let stop = self.export_fails_after.get().unwrap_or(usize::MAX);
            for (i, chunk) in data.chunks(700).enumerate() {
                if i * 700 >= stop {
                    return Err("exit status 125: connection to the machine was lost".into());
                }
                out.write_all(chunk).map_err(|e| e.to_string())?;
            }
            Ok(())
        }
        fn create(&self, engine: &str) -> Result<(), String> {
            self.vols.borrow_mut().insert(engine.into(), Vec::new());
            Ok(())
        }
        fn import(&self, engine: &str, input: &mut dyn Read) -> Result<(), String> {
            if !self.has(engine) {
                return Err("no such volume".into());
            }
            let mut data = Vec::new();
            input.read_to_end(&mut data).map_err(|e| e.to_string())?;
            let half = data[..data.len() / 2].to_vec();
            let (kept, result) = match self.import.get() {
                Import::Ok => (data, Ok(())),
                Import::Truncated125 => (half, Err("exit status 125: unexpected EOF".to_string())),
                Import::PartialOk => (half, Ok(())),
                Import::Full => (half, Err("exit status 125: write data/orders.db: no space left on device".to_string())),
            };
            self.vols.borrow_mut().insert(engine.into(), kept);
            result
        }
        fn remove(&self, engine: &str) -> Result<(), String> {
            self.vols.borrow_mut().remove(engine);
            Ok(())
        }
    }

    // --- helpers -----------------------------------------------------------------------

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> TempDir {
            let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
            let dir = std::env::temp_dir().join(format!("ducky-backup-{tag}-{}-{nanos}", std::process::id()));
            fs::create_dir_all(&dir).unwrap();
            TempDir(dir)
        }
        fn names(&self) -> BTreeSet<String> {
            fs::read_dir(&self.0).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect()
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    const SRC: &str = "ducky-vol-chat1.shop.db";
    const COPY: &str = "ducky-vol-chat1.shop.db-copy";

    fn source() -> Source {
        Source { chat: "chat1".into(), project: "shop".into(), name: "db".into(), engine: SRC.into() }
    }

    fn plan(io: &Fake, dir: &Path, consistency: Consistency) -> Preflight {
        preflight(io, &source(), 10_000, 1 << 30, dir, &[], consistency).unwrap()
    }

    fn back_up(io: &Fake, dir: &Path, id: &str) -> Result<Backup, String> {
        let pf = plan(io, dir, Consistency::WritersStopped);
        export_volume(io, &pf, id, 1, &Limits::default(), &mut |_| {}, &AtomicBool::new(false))
    }

    fn restore(io: &Fake, b: &Backup) -> Result<Restored, String> {
        restore_copy(io, &b.manifest_path, "chat1", "shop", COPY, &Limits::default(), &AtomicBool::new(false))
    }

    // --- tests -------------------------------------------------------------------------

    #[test]
    fn a_protected_backup_says_so_and_an_old_manifest_reads_unprotected() {
        let dir = TempDir::new("protected");
        let io = Fake::with(SRC, shop_db());
        let mut pf = plan(&io, &dir.0, Consistency::WritersStopped);
        pf.protected = true;
        let kept = export_volume(&io, &pf, "kept", 1, &Limits::default(), &mut |_| {}, &AtomicBool::new(false)).unwrap();
        let text: Value = serde_json::from_slice(&fs::read(&kept.manifest_path).unwrap()).unwrap();
        assert_eq!(text["protected"], true, "{text}");
        assert!(verify(&kept.manifest_path, &Limits::default()).unwrap().manifest.protected, "reads back protected");
        // A plain backup writes no field; an older manifest without it reads false and still verifies.
        let plain = back_up(&io, &dir.0, "plain").unwrap();
        let text: Value = serde_json::from_slice(&fs::read(&plain.manifest_path).unwrap()).unwrap();
        assert!(text.get("protected").is_none(), "{text}");
        assert!(!verify(&plain.manifest_path, &Limits::default()).unwrap().manifest.protected);
    }

    #[test]
    fn restore_shop_db_into_a_copy_and_read_order_42() {
        let dir = TempDir::new("roundtrip");
        let io = Fake::with(SRC, shop_db());
        let mut seen = 0;
        let pf = plan(&io, &dir.0, Consistency::WritersStopped);
        assert!(pf.blockers.is_empty(), "{:?}", pf.blockers);
        let b = export_volume(&io, &pf, "b1", 7, &Limits::default(), &mut |n| seen = n, &AtomicBool::new(false)).unwrap();
        assert_eq!(seen, shop_db().len() as u64, "progress reaches the byte count");
        assert_eq!(b.manifest.archive_bytes, shop_db().len() as u64);
        assert_eq!(b.manifest.sha256, hex(&Sha256::digest(shop_db())));
        assert_eq!(b.manifest.format, FORMAT_VERSION);
        assert_eq!(b.manifest.source, source());
        verify(&b.manifest_path, &Limits::default()).unwrap();

        let r = restore(&io, &b).unwrap();
        assert_eq!(r.engine, COPY);
        assert_eq!(io.vols.borrow()[COPY], shop_db(), "order 42 reads back from the copy");
        assert_eq!(io.vols.borrow()[SRC], shop_db(), "source untouched");
        // no read-back scratch left next to the archive
        assert_eq!(dir.names(), BTreeSet::from(["b1.tar".to_string(), "b1.manifest.json".to_string()]));
    }

    #[test]
    fn unicode_names_modes_and_uids_survive() {
        let dir = TempDir::new("fidelity");
        let io = Fake::with(SRC, shop_db());
        let b = back_up(&io, &dir.0, "b1").unwrap();
        let by: BTreeMap<_, _> = b.manifest.entries.iter().map(|e| (e.path.as_str(), e)).collect();
        let db = by["data/orders.db"];
        assert_eq!((db.mode, db.uid, db.gid, db.size), (0o640, 999, 999, 19));
        assert_eq!(db.sha256.as_deref(), Some(hex(&Sha256::digest(b"order 42: two lamps")).as_str()));
        let uni = by["data/données-ζ-注文.txt"];
        assert_eq!((uni.mode, uni.uid), (0o600, 1001));
        assert_eq!(by["data"].mode, 0o700);
        assert_eq!(by["data/current"].link.as_deref(), Some("orders.db"));
        assert_eq!(by["data/orders.bak"].sha256, db.sha256, "a hard link carries its target's hash");
        restore(&io, &b).unwrap();

        // a mode or owner that changes on the way in is caught by the read-back
        let changed = Tar::default().dir("./", 0o755).dir("data/", 0o700).file("data/orders.db", b"order 42: two lamps", 0o644, 999)
            .pax_file("data/données-ζ-注文.txt", "café ☕".as_bytes(), 0o600, 0).symlink("data/current", "orders.db").hardlink("data/orders.bak", "data/orders.db").finish();
        let lossy = LossyImport { inner: Fake::with(SRC, shop_db()), replace: changed };
        let b2 = back_up(&lossy.inner, &dir.0, "b2").unwrap();
        let err = restore_copy(&lossy, &b2.manifest_path, "chat1", "shop", COPY, &Limits::default(), &AtomicBool::new(false)).unwrap_err();
        assert!(err.contains("differs"), "{err}");
        assert!(!lossy.inner.has(COPY), "the mismatched copy is removed");
    }

    /// Imports something other than what it was given (lost modes/owners).
    struct LossyImport {
        inner: Fake,
        replace: Vec<u8>,
    }

    impl VolumeIo for LossyImport {
        fn writers(&self, e: &str) -> Result<Vec<String>, String> {
            self.inner.writers(e)
        }
        fn exists(&self, e: &str) -> Result<bool, String> {
            self.inner.exists(e)
        }
        fn export(&self, e: &str, out: &mut dyn Write) -> Result<(), String> {
            self.inner.export(e, out)
        }
        fn create(&self, e: &str) -> Result<(), String> {
            self.inner.create(e)
        }
        fn import(&self, e: &str, input: &mut dyn Read) -> Result<(), String> {
            io::copy(input, &mut io::sink()).map_err(|x| x.to_string())?;
            self.inner.vols.borrow_mut().insert(e.into(), self.replace.clone());
            Ok(())
        }
        fn remove(&self, e: &str) -> Result<(), String> {
            self.inner.remove(e)
        }
    }

    #[test]
    fn an_empty_volume_backs_up_and_restores() {
        let dir = TempDir::new("empty");
        let empty = Tar::default().finish();
        let io = Fake::with(SRC, empty.clone());
        let b = back_up(&io, &dir.0, "b1").unwrap();
        assert!(b.manifest.entries.is_empty());
        let r = restore(&io, &b).unwrap();
        assert_eq!(r.entries, 0);
        assert_eq!(io.vols.borrow()[COPY], empty);
    }

    #[test]
    fn an_interrupted_write_publishes_nothing_and_keeps_the_prior_backup() {
        let dir = TempDir::new("interrupt");
        let io = Fake::with(SRC, shop_db());
        let prior = back_up(&io, &dir.0, "prior").unwrap();
        let before = dir.names();

        io.export_fails_after.set(Some(1000));
        let err = back_up(&io, &dir.0, "next").unwrap_err();
        assert!(err.contains("export failed"), "{err}");
        assert_eq!(dir.names(), before, "no partial archive or manifest left");

        io.export_fails_after.set(None);
        let pf = plan(&io, &dir.0, Consistency::WritersStopped);
        let cancel = AtomicBool::new(false);
        let err = export_volume(&io, &pf, "next", 1, &Limits::default(), &mut |n| if n > 500 { cancel.store(true, Ordering::Relaxed) }, &cancel).unwrap_err();
        assert!(err.contains("cancelled"), "{err}");
        assert_eq!(dir.names(), before);

        // the same id is never overwritten
        assert!(back_up(&io, &dir.0, "prior").unwrap_err().contains("already exists"));
        verify(&prior.manifest_path, &Limits::default()).unwrap();
        assert_eq!(io.vols.borrow()[SRC], shop_db());
    }

    #[test]
    fn a_truncated_archive_leaves_no_volume() {
        let dir = TempDir::new("truncated");
        let io = Fake::with(SRC, shop_db());
        let b = back_up(&io, &dir.0, "b1").unwrap();

        // 1. import exits 125 after writing part of the data: the partial copy goes
        io.import.set(Import::Truncated125);
        let err = restore(&io, &b).unwrap_err();
        assert!(err.contains("import failed") && err.contains("removed"), "{err}");
        assert!(!io.has(COPY));

        // 2. import claims success but the copy is partial: the read-back catches it
        io.import.set(Import::PartialOk);
        let err = restore(&io, &b).unwrap_err();
        assert!(err.contains("does not read back") || err.contains("differs"), "{err}");
        assert!(!io.has(COPY));

        // 3. a truncated archive file never reaches the engine
        io.import.set(Import::Ok);
        let full = fs::read(&b.archive).unwrap();
        fs::write(&b.archive, &full[..full.len() / 2]).unwrap();
        assert!(restore(&io, &b).unwrap_err().contains("does not match"));
        assert!(!io.has(COPY));
        assert_eq!(io.vols.borrow()[SRC], shop_db(), "source untouched");

        // and a truncated stream is refused by the reader itself
        let whole = shop_db();
        let half = &whole[..whole.len() / 2];
        assert!(scan(&mut &half[..], &Limits::default()).unwrap_err().contains("truncated"));
    }

    #[test]
    fn space_exhaustion_keeps_the_source_and_the_prior_backup() {
        let dir = TempDir::new("space");
        let io = Fake::with(SRC, shop_db());
        let pf = preflight(&io, &source(), 10 << 20, 1 << 20, &dir.0, &[], Consistency::WritersStopped).unwrap();
        assert!(pf.blockers.iter().any(|b| b.contains("not enough space")), "{:?}", pf.blockers);
        assert!(pf.needed_bytes > 10 << 20);
        assert!(export_volume(&io, &pf, "b0", 1, &Limits::default(), &mut |_| {}, &AtomicBool::new(false)).is_err());
        assert!(dir.names().is_empty());

        let b = back_up(&io, &dir.0, "b1").unwrap();
        io.import.set(Import::Full);
        let err = restore(&io, &b).unwrap_err();
        assert!(err.contains("disk full (ENOSPC)"), "{err}");
        assert!(!io.has(COPY));
        verify(&b.manifest_path, &Limits::default()).unwrap();
        assert_eq!(io.vols.borrow()[SRC], shop_db());

        // an archive bigger than its limit is refused without publishing
        let small = Limits { max_archive_bytes: 1000, ..Limits::default() };
        let pf = plan(&io, &dir.0, Consistency::WritersStopped);
        assert!(export_volume(&io, &pf, "b2", 1, &small, &mut |_| {}, &AtomicBool::new(false)).unwrap_err().contains("limit"));
        assert!(!dir.names().iter().any(|n| n.starts_with("b2")));
    }

    #[test]
    fn a_wrong_owner_is_refused() {
        let dir = TempDir::new("owner");
        let io = Fake::with(SRC, shop_db());
        let b = back_up(&io, &dir.0, "b1").unwrap();
        let err = restore_copy(&io, &b.manifest_path, "chat2", "shop", COPY, &Limits::default(), &AtomicBool::new(false)).unwrap_err();
        assert!(err.contains("another owner"), "{err}");
        assert!(restore_copy(&io, &b.manifest_path, "chat1", "other", COPY, &Limits::default(), &AtomicBool::new(false)).is_err());
        assert!(!io.has(COPY));

        // never over the source, never into an existing volume
        assert!(restore_copy(&io, &b.manifest_path, "chat1", "shop", SRC, &Limits::default(), &AtomicBool::new(false)).is_err());
        io.vols.borrow_mut().insert(COPY.into(), b"keep me".to_vec());
        assert!(restore(&io, &b).unwrap_err().contains("already exists"));
        assert_eq!(io.vols.borrow()[COPY], b"keep me");
    }

    #[test]
    fn a_live_writer_blocks_the_backup() {
        let dir = TempDir::new("writer");
        let io = Fake::with(SRC, shop_db());
        io.writers.borrow_mut().push("shop-api".into());
        let pf = plan(&io, &dir.0, Consistency::WritersStopped);
        assert_eq!(pf.writers, vec!["shop-api".to_string()]);
        assert!(pf.blockers.iter().any(|b| b.contains("shop-api")));
        assert!(export_volume(&io, &pf, "b1", 1, &Limits::default(), &mut |_| {}, &AtomicBool::new(false)).is_err());

        // a writer that starts after the preflight is caught too
        io.writers.borrow_mut().clear();
        let pf = plan(&io, &dir.0, Consistency::WritersStopped);
        io.writers.borrow_mut().push("shop-worker".into());
        assert!(export_volume(&io, &pf, "b1", 1, &Limits::default(), &mut |_| {}, &AtomicBool::new(false)).unwrap_err().contains("shop-worker"));
        assert!(dir.names().is_empty());

        // a verified app-consistent snapshot may be read while writers run
        let pf = plan(&io, &dir.0, Consistency::VerifiedSnapshot);
        assert!(pf.blockers.is_empty());
        export_volume(&io, &pf, "b1", 1, &Limits::default(), &mut |_| {}, &AtomicBool::new(false)).unwrap();
    }

    #[test]
    fn archives_stay_outside_vm_worktree_and_prune_paths() {
        let dir = TempDir::new("forbidden");
        let io = Fake::with(SRC, shop_db());
        let pf = preflight(&io, &source(), 1, 1 << 30, &dir.0.join("vm/backups"), &[dir.0.join("vm")], Consistency::WritersStopped).unwrap();
        assert!(pf.blockers.iter().any(|b| b.contains("outside")), "{:?}", pf.blockers);
        let pf = preflight(&io, &source(), 1, 1 << 30, Path::new("relative"), &[], Consistency::WritersStopped).unwrap();
        assert!(!pf.blockers.is_empty());
    }

    #[test]
    fn unsafe_archives_are_refused() {
        let bad = |tar: Vec<u8>| scan(&mut &tar[..], &Limits::default()).unwrap_err();
        assert!(bad(Tar::default().file("../escape", b"x", 0o644, 0).finish()).contains("unsafe"));
        assert!(bad(Tar::default().file("/etc/passwd", b"x", 0o644, 0).finish()).contains("unsafe"));
        assert!(bad(Tar::default().file("a/../../b", b"x", 0o644, 0).finish()).contains("unsafe"));
        assert!(bad(Tar::default().raw("dev/sda", b'4', b"", 0o600, 0, "").finish()).contains("device"));
        assert!(bad(Tar::default().raw("dev/tty", b'3', b"", 0o600, 0, "").finish()).contains("device"));
        assert!(bad(Tar::default().raw("pipe", b'6', b"", 0o600, 0, "").finish()).contains("FIFO"));
        assert!(bad(Tar::default().symlink("a/link", "../../etc").finish()).contains("outside"));
        assert!(bad(Tar::default().symlink("link", "/etc/shadow").finish()).contains("outside"));
        assert!(bad(Tar::default().hardlink("link", "missing").finish()).contains("outside"));
        assert!(bad(Tar::default().file("a", b"1", 0o644, 0).file("a", b"2", 0o644, 0).finish()).contains("twice"));

        let mut trailing = Tar::default().file("a", b"1", 0o644, 0).finish();
        trailing.extend_from_slice(b"hidden");
        assert!(bad(trailing).contains("follows"));

        let mut corrupt = Tar::default().file("a", b"1", 0o644, 0).finish();
        corrupt[0] = b'b';
        assert!(bad(corrupt).contains("checksum"));

        let two = Tar::default().file("a", b"1", 0o644, 0).file("b", b"2", 0o644, 0).finish();
        assert!(scan(&mut &two[..], &Limits { max_entries: 1, ..Limits::default() }).unwrap_err().contains("entries"));
        assert!(scan(&mut &two[..], &Limits { max_content_bytes: 1, ..Limits::default() }).unwrap_err().contains("expands"));
        // a symlink inside the volume is fine
        scan(&mut &Tar::default().symlink("a/b/link", "../c").finish()[..], &Limits::default()).unwrap();
    }

    #[test]
    fn a_tampered_manifest_fails_verify() {
        let dir = TempDir::new("tamper");
        let io = Fake::with(SRC, shop_db());
        let b = back_up(&io, &dir.0, "b1").unwrap();
        let mut m = b.manifest.clone();
        m.entries[0].mode ^= 0o1;
        fs::write(&b.manifest_path, serde_json::to_vec(&m).unwrap()).unwrap();
        assert!(verify(&b.manifest_path, &Limits::default()).unwrap_err().contains("does not match"));
        m.archive = "../elsewhere.tar".into();
        fs::write(&b.manifest_path, serde_json::to_vec(&m).unwrap()).unwrap();
        assert!(verify(&b.manifest_path, &Limits::default()).unwrap_err().contains("unsafe"));
    }

    #[test]
    fn a_failed_cutover_keeps_the_prior_mapping() {
        let dir = TempDir::new("cutover");
        let io = Fake::with(SRC, shop_db());
        let b = back_up(&io, &dir.0, "b1").unwrap();
        let r = restore(&io, &b).unwrap();
        let mut map = BTreeMap::from([("api".to_string(), SRC.to_string())]);

        assert!(cut_over(&mut map, "api", &r, false, |_| Ok(())).unwrap_err().contains("stop api"));
        let err = cut_over(&mut map, "api", &r, true, |_| Err("recreate failed".into())).unwrap_err();
        assert!(err.contains(SRC), "{err}");
        assert_eq!(map["api"], SRC);

        let cut = cut_over(&mut map, "api", &r, true, |_| Ok(())).unwrap();
        assert_eq!((map["api"].as_str(), cut.prior.as_str()), (COPY, SRC));
        assert!(undo(&mut map, &cut, |_| Err("nope".into())).is_err());
        assert_eq!(map["api"], COPY);
        undo(&mut map, &cut, |_| Ok(())).unwrap();
        assert_eq!(map["api"], SRC);
    }

    #[test]
    fn engine_removal_waits_for_the_owner() {
        let vols = vec![SRC.to_string(), COPY.to_string()];
        assert!(guard_engine_removal(&vols, &BTreeSet::from([SRC.to_string()])).unwrap_err().contains(COPY));
        guard_engine_removal(&vols, &vols.iter().cloned().collect()).unwrap();
    }

    #[test]
    fn the_summary_carries_no_archive_data() {
        let dir = TempDir::new("summary");
        let io = Fake::with(SRC, shop_db());
        let b = back_up(&io, &dir.0, "b1").unwrap();
        let text = b.summary().to_string();
        assert!(!text.contains("orders") && !text.contains("order 42") && !text.contains("café"), "{text}");
        assert_eq!(b.summary()["entries"], 6);
    }
}
