//! Copies one file or folder from the PC (or from a chat's sandbox) into a container.
//!
//! Everything is checked before a byte moves: the source is no link and at most
//! [`MAX_BYTES`], the target is a plain absolute path of the caller's own container
//! (`inspect::landing`), and something already there is replaced only with `replace`. The copy
//! is one archive streamed to `podman cp -` (`PodmanInspect::copy_in`), so a stopped container
//! takes it too. An agent copies only from its own chat's sandbox.
#![allow(clippy::disallowed_methods)] // sync code: `tab` and `agent` call it in spawn_blocking

use std::fs::File;
use std::io::{self, Cursor, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use serde_json::{json, Map, Value};

use super::inspect::{self, Ctx, Landing, NodeKind};
use super::inventory::{self, Row};
use super::operations::{Action, Operations, Request};
use super::panel::{refusal, unsupported};
use super::vm::{Generation, JobSpec, OperationKey, OwnerKey};
use super::{paths, project_services, resources};
use crate::api::Api;

type Fields = Map<String, Value>;

/// Most bytes one copy takes, a folder's files together.
const MAX_BYTES: u64 = 2 * 1024 * 1024 * 1024;
/// Most files and folders in one copied folder.
const MAX_ENTRIES: usize = 100_000;
/// How long a call waits for its copy. The panel's call ends at 30 s; a longer copy goes on as
/// a job, which the answer names.
const WAIT: Duration = Duration::from_secs(20);

/// The tab's calls; `name` is the panel method.
pub async fn tab(_api: Arc<Api>, name: &'static str, args: Fields) -> Value {
    if name != "sandbox_transfer" {
        return unsupported(name);
    }
    if let Some(later) = super::platform_notice::later_here("copy_in") {
        return later;
    }
    blocking(move || tab_answer(&args)).await
}

/// An agent's call; `who` says which chat asks. `name` is the container, `path` a file in the
/// chat's sandbox, `target` the full path in the container.
pub async fn agent(args: Value, who: Value) -> Value {
    if let Some(later) = super::platform_notice::later_here("copy_in") {
        return later;
    }
    blocking(move || agent_answer(&args, &who)).await
}

async fn blocking(work: impl FnOnce() -> Value + Send + 'static) -> Value {
    tokio::task::spawn_blocking(work).await.unwrap_or_else(|error| refusal("unknown", error.to_string(), None))
}

fn text(args: &Value, key: &str) -> String {
    args[key].as_str().map(str::trim).unwrap_or_default().to_string()
}

fn rows() -> Vec<Row> {
    inventory::shared().map(|inv| inv.snapshots().into_iter().flat_map(|s| s.rows).collect()).unwrap_or_default()
}

/// `sandbox_transfer(row_id, direction, host_path, guest_path, replace=False, chat_id='')`.
fn tab_answer(args: &Fields) -> Value {
    let args = Value::Object(args.clone());
    if !matches!(text(&args, "direction").as_str(), "" | "in") {
        return refusal("unsupported", "This copies into a container only; nothing was copied.".into(), Some("Open the file under Files and use Copy to work folder."));
    }
    let row = text(&args, "row_id");
    // The owner is the asking chat, else the row's own, as `sandbox_copy_out` reads it.
    let chat = Some(text(&args, "chat_id")).filter(|c| !c.is_empty()).or_else(|| rows().into_iter().find(|r| r.id == row).map(|r| r.owner_chat)).unwrap_or_default();
    if chat.is_empty() {
        return refusal("not_found", format!("No container row '{row}'."), None);
    }
    let host = PathBuf::from(text(&args, "host_path"));
    if !host.is_absolute() {
        return refusal("invalid", "Pick a file on this PC; nothing was copied.".into(), None);
    }
    live(&chat, &row, &host, &text(&args, "guest_path"), args["replace"] == true)
}

fn agent_answer(args: &Value, who: &Value) -> Value {
    let chat = text(who, "conv_id");
    let sandbox = match paths::sandbox_dir(&chat, false) {
        Ok(dir) => dir,
        Err(why) => return refusal("no_chat", why, None),
    };
    let file = match sandbox_file(&sandbox, &text(args, "path")) {
        Ok(file) => file,
        Err(no) => return no,
    };
    match own_row(&rows(), &chat, &text(args, "name")) {
        Ok(row) => live(&chat, &row, &file, &text(args, "target"), args["replace"] == true),
        Err(no) => no,
    }
}

/// `path` (from the sandbox folder, or absolute) once every link in it is resolved and it is
/// still inside the sandbox.
fn sandbox_file(sandbox: &Path, path: &str) -> Result<PathBuf, Value> {
    let full = sandbox.join(path);
    if path.is_empty() || !paths::is_inside(&full, sandbox) {
        return Err(refusal("forbidden", format!("'{path}' is outside the sandbox; nothing was copied."), Some("Name a file in this chat's sandbox, like work/app.conf.")));
    }
    Ok(full)
}

/// The id of `chat`'s own container that `name` means: its name or id, the name the chat gave
/// it, or its compose service. Another chat's reads as missing.
fn own_row(rows: &[Row], chat: &str, name: &str) -> Result<String, Value> {
    let mine = || rows.iter().filter(|r| r.kind == "service" && !chat.is_empty() && r.owner_chat == chat && !name.is_empty());
    if let Some(row) = mine().find(|r| r.name == name || r.id == name) {
        return Ok(row.id.clone());
    }
    let called = |r: &&Row| {
        let detail: Value = serde_json::from_str(&r.detail).unwrap_or_default();
        detail["given"] == name || detail["service"] == name
    };
    let found: Vec<&Row> = mine().filter(called).collect();
    match found.as_slice() {
        [row] => Ok(row.id.clone()),
        [] => Err(refusal("not_found", format!("No container '{name}' in this chat's sandbox."), None)),
        many => {
            let names: Vec<&str> = many.iter().map(|r| r.name.as_str()).collect();
            Err(refusal("invalid", format!("'{name}' is several containers of this chat: {}. Nothing was copied.", names.join(", ")), Some("Name one of them.")))
        }
    }
}

/// The checks and the copy on Ducky's own engine.
fn live(chat: &str, row: &str, path: &Path, target: &str, replace: bool) -> Value {
    if let Some(paused) = super::container_life::refuse_paused_now(row) {
        return paused;
    }
    let engine = project_services::inspect_engine();
    let index = match resources::Index::load(&resources::index_path()) {
        Ok(index) => index,
        Err(error) => return refusal("unknown", error, None),
    };
    let caller = match index.owner(&engine.engine_id, chat, chat, 0) {
        Ok(caller) => caller,
        Err(error) => return refusal("forbidden", error, None),
    };
    let work_dir = match paths::sandbox_dir(chat, false) {
        Ok(dir) => dir.join("work"),
        Err(error) => return refusal("invalid", error, None),
    };
    let ready = match prepare(&Ctx { index: &index, caller: &caller, engine: &engine, work_dir: &work_dir }, row, path, target, replace) {
        Ok(ready) => ready,
        Err(no) => return no,
    };
    let done = ready.answer();
    as_job(project_services::operations(), chat, done, WAIT, move || {
        let Checked { source, to } = ready;
        engine.copy_in(&to.id, &to.dir, &mut Tar::new(source, to.name)).map_err(|e| e.to_string())
    })
}

/// A copy that passed every check.
#[derive(Debug)]
struct Checked {
    source: Source,
    to: Landing,
}

impl Checked {
    fn answer(&self) -> Value {
        let mut out = json!({"ok": true, "bytes": self.source.bytes, "files": self.source.files, "target": full(&self.to)});
        if self.source.skipped > 0 {
            out["skipped"] = json!(self.source.skipped);
            out["note"] = json!("Links and special files in the folder were left out.");
        }
        out
    }
}

fn full(to: &Landing) -> String {
    format!("{}/{}", to.dir.trim_end_matches('/'), to.name)
}

/// Every check, source first. Reads only: nothing is sent.
fn prepare(ctx: &Ctx, row: &str, path: &Path, target: &str, replace: bool) -> Result<Checked, Value> {
    let source = Source::read(path)?;
    // `/etc/` means into that folder, under the file's own name.
    let target = match path.file_name() {
        Some(name) if target.ends_with('/') => format!("{target}{}", name.to_string_lossy()),
        _ => target.to_string(),
    };
    let to = inspect::landing(ctx, row, &target).map_err(|(code, why)| refusal(code, why, None))?;
    let at = full(&to);
    match to.existing {
        None => {}
        Some(NodeKind::Link | NodeKind::Special) => return Err(refusal("forbidden", format!("{at} in the container is a link or a special file; nothing was copied."), Some("Name the file it points to."))),
        Some(NodeKind::Dir) if !source.dir => return Err(refusal("conflict", format!("{at} is a folder in the container; nothing was copied."), Some("Name the file inside it."))),
        Some(NodeKind::File) if source.dir => return Err(refusal("conflict", format!("{at} is a file in the container, not a folder; nothing was copied."), None)),
        Some(_) if replace => {}
        Some(kind) => {
            let mut out = refusal("exists", format!("{at} is already in the container; nothing was copied."), Some("Copy it with replace to write over it."));
            out["existing"] = json!(if kind == NodeKind::Dir { "dir" } else { "file" });
            out["bytes"] = json!(source.bytes);
            return Err(out);
        }
    }
    Ok(Checked { source, to })
}

/// Runs `send` as a job in the one journal: `done` when it ends within `wait`, its error when
/// it fails by then, else the running job.
fn as_job(ops: &'static Operations, chat: &str, done: Value, wait: Duration, send: impl FnOnce() -> Result<(), String> + Send + 'static) -> Value {
    let nanos = std::time::SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    let target = done["target"].as_str().unwrap_or_default().to_string();
    let request = Request {
        // A new key every time: a copy is never replayed after an exit.
        key: OperationKey(format!("copy/{chat}/{nanos}")),
        owner: OwnerKey::new(chat.to_string(), chat.to_string()),
        resource: format!("copy {target}"),
        generation: Generation(0),
        action: Action::Run(JobSpec { program: "container".into(), args: vec!["copy".into(), target], cwd: None, env: Vec::new(), timeout: Duration::from_secs(3600) }),
        heavy: false,
        temps: Vec::new(),
    };
    let (tx, rx) = std::sync::mpsc::channel();
    let started = ops.spawn_local(request, move || {
        let sent = send();
        let _ = tx.send(sent.clone());
        sent
    });
    let job = match started {
        Ok(job) => job,
        Err(error) => return refusal("unknown", error.to_string(), None),
    };
    match rx.recv_timeout(wait) {
        Ok(Ok(())) => done,
        Ok(Err(why)) => refusal("unknown", format!("The copy failed: {why}"), None),
        Err(_) => {
            let mut out = done;
            out["running"] = json!(true);
            out["job"] = json!({"id": job.id.to_string(), "state": "running"});
            out
        }
    }
}

// ---------------------------------------------------------------- the source on this PC

#[derive(Debug)]
struct Entry {
    path: PathBuf,
    /// Its place in the copied folder with `/`; "" for the picked file or folder itself.
    rel: String,
    dir: bool,
    size: u64,
    mode: u32,
    modified: u64,
}

impl Entry {
    fn new(path: PathBuf, rel: String, meta: &std::fs::Metadata) -> Self {
        let dir = meta.is_dir();
        let modified = meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs());
        Entry { path, rel, dir, size: if dir { 0 } else { meta.len() }, mode: mode_of(meta), modified }
    }
}

#[cfg(unix)]
fn mode_of(meta: &std::fs::Metadata) -> u32 {
    std::os::unix::fs::PermissionsExt::mode(&meta.permissions()) & 0o777
}

/// Windows keeps no such bits: what a file made in the container would get.
#[cfg(not(unix))]
fn mode_of(meta: &std::fs::Metadata) -> u32 {
    if meta.is_dir() { 0o755 } else { 0o644 }
}

/// What gets copied: the file, or the folder with everything in it but links.
#[derive(Debug)]
struct Source {
    entries: Vec<Entry>,
    /// The picked path with its links resolved: each file is opened only while it is in there.
    within: PathBuf,
    dir: bool,
    bytes: u64,
    files: usize,
    skipped: usize,
}

impl Source {
    fn read(path: &Path) -> Result<Self, Value> {
        let shown = path.file_name().map_or_else(|| path.to_string_lossy(), |n| n.to_string_lossy()).into_owned();
        let meta = std::fs::symlink_metadata(path).map_err(|_| refusal("not_found", format!("'{shown}' is not there; nothing was copied."), None))?;
        if meta.file_type().is_symlink() {
            return Err(refusal("forbidden", format!("'{shown}' is a link; nothing was copied."), Some("Pick the file it points to.")));
        }
        if !meta.is_file() && !meta.is_dir() {
            return Err(refusal("invalid", format!("'{shown}' is not a file or folder; nothing was copied."), None));
        }
        let top = Entry::new(path.to_path_buf(), String::new(), &meta);
        let mut out = Source { within: paths::norm(path), dir: top.dir, bytes: top.size, files: usize::from(!top.dir), skipped: 0, entries: vec![top] };
        let unreadable = |e: io::Error| refusal("invalid", format!("'{shown}' can't be read whole: {e}. Nothing was copied."), None);
        let mut next = 0;
        while next < out.entries.len() {
            let (dir, folder, rel) = (out.entries[next].dir, out.entries[next].path.clone(), out.entries[next].rel.clone());
            next += 1;
            if !dir {
                continue;
            }
            for entry in std::fs::read_dir(&folder).map_err(unreadable)? {
                let entry = entry.map_err(unreadable)?;
                let meta = std::fs::symlink_metadata(entry.path()).map_err(unreadable)?;
                if meta.file_type().is_symlink() || !(meta.is_file() || meta.is_dir()) {
                    out.skipped += 1;
                    continue;
                }
                let name = entry.file_name().to_string_lossy().into_owned();
                let entry = Entry::new(entry.path(), if rel.is_empty() { name } else { format!("{rel}/{name}") }, &meta);
                out.bytes += entry.size;
                out.files += usize::from(!entry.dir);
                out.entries.push(entry);
                if out.entries.len() > MAX_ENTRIES {
                    return Err(refusal("too_large", format!("'{shown}' holds more than {MAX_ENTRIES} files; nothing was copied."), None));
                }
            }
            if out.bytes > MAX_BYTES {
                break;
            }
        }
        if out.bytes > MAX_BYTES {
            return Err(refusal("too_large", format!("'{shown}' is larger than 2 GB; nothing was copied."), Some("Mount it as a volume, or copy a part of it.")));
        }
        Ok(out)
    }
}

/// Opens a checked file. It must still be a plain file inside `within`: a link put in its way
/// since the check is not followed out.
fn open_checked(path: &Path, within: &Path) -> io::Result<File> {
    let changed = || io::Error::other("a file changed into something else during the copy");
    if !std::fs::symlink_metadata(path)?.is_file() {
        return Err(changed());
    }
    let file = File::open(path)?;
    if !file.metadata()?.is_file() || !paths::norm(path).starts_with(within) {
        return Err(changed());
    }
    Ok(file)
}

// ---------------------------------------------------------------- just enough tar to write one

/// The archive of a [`Source`], made as it is read: nothing is kept in memory or on disk.
struct Tar {
    entries: std::vec::IntoIter<Entry>,
    within: PathBuf,
    /// What the picked file or folder is called in the container.
    name: String,
    /// Headers and padding still to hand out.
    head: Cursor<Vec<u8>>,
    /// The open file, its bytes left and the padding after it.
    file: Option<(File, u64, usize)>,
    ended: bool,
}

impl Tar {
    fn new(source: Source, name: String) -> Self {
        Tar { entries: source.entries.into_iter(), within: source.within, name, head: Cursor::default(), file: None, ended: false }
    }
}

impl Read for Tar {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            let n = self.head.read(buf)?;
            if n > 0 {
                return Ok(n);
            }
            if let Some((file, left, pad)) = &mut self.file {
                if *left > 0 {
                    let want = buf.len().min(usize::try_from(*left).unwrap_or(usize::MAX));
                    let n = file.read(&mut buf[..want])?;
                    if n == 0 {
                        return Err(io::Error::other("a file got shorter during the copy"));
                    }
                    *left -= n as u64;
                    return Ok(n);
                }
                self.head = Cursor::new(vec![0; *pad]);
                self.file = None;
                continue;
            }
            if self.ended {
                return Ok(0);
            }
            let Some(entry) = self.entries.next() else {
                self.head = Cursor::new(vec![0; 1024]);
                self.ended = true;
                continue;
            };
            let mut name = if entry.rel.is_empty() { self.name.clone() } else { format!("{}/{}", self.name, entry.rel) };
            if entry.dir {
                name.push('/');
            } else {
                self.file = Some((open_checked(&entry.path, &self.within)?, entry.size, padding(entry.size)));
            }
            self.head = Cursor::new(header(&name, &entry));
        }
    }
}

fn padding(size: u64) -> usize {
    (size.next_multiple_of(512) - size) as usize
}

/// An entry's header; a name past 100 bytes goes before it in a GNU long-name entry.
fn header(name: &str, entry: &Entry) -> Vec<u8> {
    let mut out = Vec::with_capacity(512);
    if name.len() > 100 {
        let size = name.len() as u64 + 1;
        out.extend(block(b"././@LongLink", b'L', size, 0o644, 0));
        out.extend_from_slice(name.as_bytes());
        out.resize(out.len() + 1 + padding(size), 0);
    }
    out.extend(block(name.as_bytes(), if entry.dir { b'5' } else { b'0' }, entry.size, entry.mode, entry.modified));
    out
}

/// One 512-byte ustar header, owned by root in the container.
fn block(name: &[u8], kind: u8, size: u64, mode: u32, modified: u64) -> [u8; 512] {
    let mut h = [0u8; 512];
    let name = &name[..name.len().min(100)];
    h[..name.len()].copy_from_slice(name);
    let mut put = |at: usize, text: String| h[at..at + text.len()].copy_from_slice(text.as_bytes());
    put(100, format!("{mode:07o}"));
    put(108, "0000000".into());
    put(116, "0000000".into());
    put(124, format!("{size:011o}"));
    put(136, format!("{:011o}", modified.min(0o77_777_777_777)));
    put(148, " ".repeat(8));
    put(257, "ustar\u{0}00".into());
    h[156] = kind;
    let sum: u32 = h.iter().map(|b| u32::from(*b)).sum();
    h[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
    h
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::inspect::{Engine, Node, RawProcess, Ticket};
    use crate::sandbox::vm::{EngineState, VmResult};
    use std::sync::atomic::{AtomicU64, Ordering};

    const ID: &str = "c0ffee";

    /// One container of chat-1 with `/etc/old.conf` and the folder `/srv/site`.
    struct Fake;

    impl Engine for Fake {
        fn engine_id(&self) -> String {
            "eng".into()
        }
        fn state(&self) -> EngineState {
            EngineState::Ready
        }
        fn inspect(&self, id: &str) -> VmResult<Option<Value>> {
            let labels = json!({"ducky.chat": "chat-1", "ducky.container": "web"});
            Ok((id == ID).then(|| json!({"Id": ID, "Name": "/web", "Config": {"Labels": labels}, "Mounts": []})))
        }
        fn processes(&self, _: &str, _: usize) -> VmResult<Vec<RawProcess>> {
            Ok(Vec::new())
        }
        fn stat(&self, _: &str, path: &str) -> VmResult<Option<Node>> {
            let kind = match path {
                "/etc" | "/srv" | "/srv/site" => NodeKind::Dir,
                "/etc/old.conf" => NodeKind::File,
                "/etc/link" => NodeKind::Link,
                _ => return Ok(None),
            };
            Ok(Some(Node { name: path.rsplit('/').next().unwrap_or_default().into(), kind, size: 3, link: (kind == NodeKind::Link).then(|| "/etc/old.conf".into()) }))
        }
        fn list(&self, _: &str, _: &str, _: usize) -> VmResult<Vec<Node>> {
            Ok(Vec::new())
        }
        fn read(&self, _: &str, _: &str, _: usize, _: &Ticket) -> VmResult<Vec<u8>> {
            panic!("a copy in reads no file of the container")
        }
        fn confined_reads(&self) -> bool {
            true
        }
    }

    struct Dir(PathBuf);

    impl Dir {
        fn new() -> Self {
            static N: AtomicU64 = AtomicU64::new(0);
            let dir = std::env::temp_dir().join(format!("ducky-copy-in-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
            std::fs::create_dir_all(&dir).unwrap();
            Dir(dir)
        }
        fn file(&self, name: &str, body: &[u8]) -> PathBuf {
            let path = self.0.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, body).unwrap();
            path
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn check(chat: &str, path: &Path, target: &str, replace: bool) -> Result<Checked, Value> {
        let index = resources::Index::new();
        let caller = index.owner("eng", chat, chat, 0).unwrap();
        prepare(&Ctx { index: &index, caller: &caller, engine: &Fake, work_dir: Path::new("/nowhere") }, ID, path, target, replace)
    }

    fn code(result: Result<Checked, Value>) -> String {
        result.unwrap_err()["code"].as_str().unwrap().to_string()
    }

    /// (name, kind, body) of each entry, every checksum checked.
    fn unpack(tar: &[u8]) -> Vec<(String, u8, Vec<u8>)> {
        let number = |b: &[u8]| u64::from_str_radix(std::str::from_utf8(b).unwrap().trim_matches(['\0', ' ']), 8).unwrap();
        let (mut out, mut at, mut long) = (Vec::new(), 0, None);
        while tar[at] != 0 {
            let h = &tar[at..at + 512];
            let sum: u64 = h.iter().enumerate().map(|(i, b)| if (148..156).contains(&i) { 32 } else { u64::from(*b) }).sum();
            assert_eq!(number(&h[148..156]), sum);
            let size = number(&h[124..135]) as usize;
            let body = tar[at + 512..at + 512 + size].to_vec();
            at += 512 + size.next_multiple_of(512);
            if h[156] == b'L' {
                long = Some(String::from_utf8(body).unwrap().trim_end_matches('\0').to_string());
                continue;
            }
            let name = long.take().unwrap_or_else(|| String::from_utf8_lossy(&h[..100]).trim_end_matches('\0').to_string());
            out.push((name, h[156], body));
        }
        assert_eq!(&tar[at..], &[0u8; 1024][..], "two empty blocks end it");
        out
    }

    fn packed(copy: Checked) -> Vec<(String, u8, Vec<u8>)> {
        let mut tar = Vec::new();
        Tar::new(copy.source, copy.to.name).read_to_end(&mut tar).unwrap();
        unpack(&tar)
    }

    #[test]
    fn a_file_lands_under_its_new_name_and_its_bytes_are_answered() {
        let dir = Dir::new();
        let conf = dir.file("app.conf", &[b'x'; 412]);
        let copy = check("chat-1", &conf, "/etc/app.conf", false).unwrap();
        assert_eq!(copy.answer(), json!({"ok": true, "bytes": 412, "files": 1, "target": "/etc/app.conf"}));
        assert_eq!((copy.to.id.as_str(), copy.to.dir.as_str()), (ID, "/etc"));
        assert_eq!(packed(copy), [("app.conf".to_string(), b'0', vec![b'x'; 412])]);
        // A folder with a slash: under the file's own name. An empty file and a full block too.
        assert_eq!(full(&check("chat-1", &conf, "/etc/", false).unwrap().to), "/etc/app.conf");
        for size in [0, 512] {
            let file = dir.file("sized", &vec![7; size]);
            assert_eq!(packed(check("chat-1", &file, "/etc/b", false).unwrap()), [("b".to_string(), b'0', vec![7; size])]);
        }
        assert_eq!(code(check("chat-1", &conf, "etc/app.conf", false)), "invalid", "not absolute");
        assert_eq!(code(check("chat-1", &dir.0.join("gone"), "/etc/a", false)), "not_found");
    }

    #[test]
    fn a_folder_goes_whole_with_long_names_and_without_its_links() {
        let dir = Dir::new();
        let long = format!("{}/{}.txt", "d".repeat(60), "f".repeat(60));
        dir.file("site/index.html", b"hi");
        dir.file(&format!("site/{long}"), b"deep");
        dir.file("private/key", b"secret");
        paths::tests::link_folder(&dir.0.join("private"), &dir.0.join("site").join("out"));
        let copy = check("chat-1", &dir.0.join("site"), "/srv/www", false).unwrap();
        assert_eq!((copy.answer()["files"].clone(), copy.answer()["skipped"].clone()), (json!(2), json!(1)));
        let mut names: Vec<String> = packed(copy).into_iter().map(|(name, _, _)| name).collect();
        names.sort();
        assert_eq!(names, ["www/".to_string(), format!("www/{}/", "d".repeat(60)), format!("www/{long}"), "www/index.html".into()]);
    }

    #[test]
    fn a_link_is_refused() {
        let dir = Dir::new();
        dir.file("private/key", b"secret");
        let link = dir.0.join("link");
        paths::tests::link_folder(&dir.0.join("private"), &link);
        assert_eq!(code(check("chat-1", &link, "/etc/new", false)), "forbidden");
        // A file swapped for a way out after the check is not read.
        let site = dir.0.join("site");
        dir.file("site/sub/key", b"mine");
        let copy = check("chat-1", &site, "/srv/www", false).unwrap();
        std::fs::remove_dir_all(site.join("sub")).unwrap();
        paths::tests::link_folder(&dir.0.join("private"), &site.join("sub"));
        assert!(Tar::new(copy.source, "www".into()).read_to_end(&mut Vec::new()).is_err());
    }

    #[test]
    fn a_file_that_gets_shorter_stops_the_copy() {
        let dir = Dir::new();
        let file = dir.file("log", &[1; 2000]);
        let copy = check("chat-1", &file, "/etc/log", false).unwrap();
        std::fs::write(&file, b"short").unwrap();
        assert!(Tar::new(copy.source, "log".into()).read_to_end(&mut Vec::new()).unwrap_err().to_string().contains("shorter"));
    }

    #[test]
    fn an_existing_target_needs_replace() {
        let dir = Dir::new();
        let file = dir.file("old.conf", b"new");
        let no = check("chat-1", &file, "/etc/old.conf", false).unwrap_err();
        assert_eq!((&no["code"], &no["existing"], &no["bytes"]), (&json!("exists"), &json!("file"), &json!(3)), "{no}");
        assert!(check("chat-1", &file, "/etc/old.conf", true).is_ok());
        // Replace never turns a folder into a file or a file into a folder, nor writes to a link.
        assert_eq!(code(check("chat-1", &file, "/srv/site", true)), "conflict");
        assert_eq!(code(check("chat-1", &dir.0, "/etc/old.conf", true)), "conflict");
        assert_eq!(code(check("chat-1", &file, "/etc/link", true)), "forbidden");
        // A folder onto a folder adds to it, after the same question.
        assert_eq!(code(check("chat-1", &dir.0, "/srv/site", false)), "exists");
        assert!(check("chat-1", &dir.0, "/srv/site", true).is_ok());
    }

    #[test]
    fn another_chats_container_is_not_found() {
        let dir = Dir::new();
        let file = dir.file("a", b"a");
        assert_eq!(code(check("chat-2", &file, "/etc/a", false)), "not_found");
        let row = |id: &str, name: &str, chat: &str, detail: Value| Row { id: id.into(), kind: "service".into(), name: name.into(), owner_chat: chat.into(), state: "running".into(), detail: detail.to_string() };
        let rows = [
            row("1", "ducky-a-web", "chat-1", json!({"given": "web"})),
            row("2", "ducky-b-db", "chat-2", json!({"given": "db"})),
            row("3", "shop-api-1", "chat-1", json!({"service": "api"})),
            row("4", "blog-api-1", "chat-1", json!({"service": "api"})),
        ];
        assert_eq!(own_row(&rows, "chat-1", "web").unwrap(), "1");
        assert_eq!(own_row(&rows, "chat-1", "shop-api-1").unwrap(), "3");
        for (name, code) in [("db", "not_found"), ("ducky-b-db", "not_found"), ("2", "not_found"), ("", "not_found"), ("api", "invalid")] {
            assert_eq!(own_row(&rows, "chat-1", name).unwrap_err()["code"], code, "{name}");
        }
        assert_eq!(own_row(&rows, "", "web").unwrap_err()["code"], "not_found");
    }

    #[test]
    fn an_agent_path_outside_the_sandbox_is_refused() {
        let dir = Dir::new();
        let sandbox = dir.0.join("sandbox");
        dir.file("sandbox/work/app.conf", b"x");
        let key = dir.file("me/.ssh/id", b"secret");
        assert_eq!(sandbox_file(&sandbox, "work/app.conf").unwrap(), sandbox.join("work/app.conf"));
        assert!(sandbox_file(&sandbox, &sandbox.join("work/app.conf").to_string_lossy()).is_ok(), "its full path is fine too");
        for path in [&*key.to_string_lossy(), "../me/.ssh/id", "work/../../me/.ssh/id", ""] {
            let no = sandbox_file(&sandbox, path).unwrap_err();
            assert_eq!(no["code"], "forbidden", "{path}");
            assert!(no["error"].as_str().unwrap().contains("outside the sandbox"), "{no}");
        }
    }

    #[test]
    fn a_junction_out_of_the_sandbox_is_refused() {
        let dir = Dir::new();
        let sandbox = dir.0.join("sandbox");
        dir.file("sandbox/work/a", b"x");
        dir.file("me/id", b"secret");
        paths::tests::link_folder(&dir.0.join("me"), &sandbox.join("work").join("out"));
        assert_eq!(sandbox_file(&sandbox, "work/out/id").unwrap_err()["code"], "forbidden");
        assert_eq!(sandbox_file(&sandbox, "work/out").unwrap_err()["code"], "forbidden");
    }
}
