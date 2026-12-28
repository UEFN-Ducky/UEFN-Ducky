//! Inspect a container's files and processes without a shell (S7.25).
//!
//! Works on shell-free images and on stopped containers: everything is read from outside
//! through the engine's own APIs (inspect, top, archive stat/read) on the exact id Ducky
//! recorded, never by name or prefix, and never by running a program inside the box.
//! Nothing here starts a container or wakes a sleeping engine.
//!
//! Replies are built from an allowlist: image, digest, health, restart count, limits, mounts,
//! process names and usage. Environment values, command lines, entrypoints and labels never
//! leave this module. Paths are walked one component at a time so every link is resolved
//! here, and a path that ends in a special file, a secret or host mount, `/proc`, `/sys`,
//! `/dev` or a link pointing above the root is refused. File content is read only when the
//! person selects one file in the panel, and never handed to an agent.
//!
//! The reply shapes are the ones `InspectApi` in `views/sandbox/InspectPane.tsx` reads.
//! Engine calls block and copy-out touches the disk: call these from `spawn_blocking`.
#![allow(clippy::disallowed_methods)]

use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::Path;
use std::sync::{Arc, LazyLock, Mutex};

use serde_json::{json, Map, Value};

use super::resources::{Access, Index, Kind, Owner, Record, State};
use super::vm::{EngineState, VmResult};

/// Most bytes a file preview shows.
pub const PREVIEW_BYTES: usize = 64 * 1024;
/// Largest file copy-out writes.
pub const COPY_LIMIT: u64 = 64 * 1024 * 1024;
/// Folder inside the sandbox's work folder that copies land in.
pub const COPY_FOLDER: &str = "inspected";
/// Directory entries per page, and most entries read from one directory.
pub const DIR_PAGE: usize = 200;
pub const DIR_SCAN: usize = 10_000;
/// Processes per page, and most processes read from the engine.
pub const PROC_PAGE: usize = 100;
pub const PROC_SCAN: usize = 2_000;
const MAX_LINKS: usize = 16;
const MAX_PATH: usize = 4096;
const MAX_MOUNTS: usize = 64;
const SHELLS: [&str; 5] = ["/bin/sh", "/bin/bash", "/bin/ash", "/usr/bin/sh", "/busybox/sh"];
const SPECIAL: [&str; 3] = ["/proc", "/sys", "/dev"];
const SECRET_DIRS: [&str; 2] = ["/run/secrets", "/var/run/secrets"];

// ---------------------------------------------------------------- engine port

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NodeKind {
    Dir,
    File,
    Link,
    /// Device, socket, pipe: never read.
    Special,
}

/// One filesystem entry as the engine reports it, without following links.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Node {
    pub name: String,
    pub kind: NodeKind,
    pub size: u64,
    /// A link's target, verbatim.
    pub link: Option<String>,
}

/// One process as `top`/stats reports it. `command` is read here only for its program name.
#[derive(Clone, Debug, PartialEq)]
pub struct RawProcess {
    pub pid: u32,
    pub command: String,
    pub memory_mb: Option<f64>,
    pub cpu_percent: Option<f64>,
}

/// What inspection needs from an engine. Read-only: there is no start, exec or write here.
pub trait Engine {
    fn engine_id(&self) -> String;
    /// Read-only; never wakes the engine.
    fn state(&self) -> EngineState;
    /// The engine's inspect document for this exact id; `None` when no such id.
    fn inspect(&self, id: &str) -> VmResult<Option<Value>>;
    /// Processes of a running container, at most `limit`.
    fn processes(&self, id: &str, limit: usize) -> VmResult<Vec<RawProcess>>;
    /// lstat of a link-free absolute path in the container's filesystem (works stopped).
    fn stat(&self, id: &str, path: &str) -> VmResult<Option<Node>>;
    /// At most `limit` entries of a directory, links not followed.
    fn list(&self, id: &str, path: &str, limit: usize) -> VmResult<Vec<Node>>;
    /// Up to `max` bytes from the start of a regular file; stops early once `ticket` is cancelled.
    fn read(&self, id: &str, path: &str, max: usize, ticket: &Ticket) -> VmResult<Vec<u8>>;
    /// True only when file reads stay inside the container's root and never resolve host
    /// paths. Without it, files answer unavailable.
    fn confined_reads(&self) -> bool;
}

// ---------------------------------------------------------------- cancellation

/// The panel's current selection per chat; a newer selection cancels older reads.
#[derive(Default)]
pub struct Selections {
    current: Mutex<HashMap<String, u64>>,
}

impl Selections {
    /// Start a read for `key`, cancelling every older read for it.
    pub fn select(self: &Arc<Self>, key: &str) -> Ticket {
        let mut map = self.current.lock().unwrap_or_else(|e| e.into_inner());
        let gen = map.entry(key.to_string()).or_insert(0);
        *gen += 1;
        Ticket { key: key.to_string(), gen: *gen, all: Arc::clone(self) }
    }
}

pub struct Ticket {
    key: String,
    gen: u64,
    all: Arc<Selections>,
}

impl Ticket {
    pub fn cancelled(&self) -> bool {
        let map = self.all.current.lock().unwrap_or_else(|e| e.into_inner());
        map.get(&self.key) != Some(&self.gen)
    }
}

pub static SELECTIONS: LazyLock<Arc<Selections>> = LazyLock::new(|| Arc::new(Selections::default()));

/// One selection per chat and project: picking another row or file cancels the old read.
pub fn selection_key(caller: &Owner) -> String {
    format!("{}\n{}", caller.chat, caller.project)
}

// ---------------------------------------------------------------- the request

/// Everything a request needs, resolved on the backend (never from a request body).
pub struct Ctx<'a> {
    pub index: &'a Index,
    pub caller: &'a Owner,
    pub engine: &'a dyn Engine,
    /// This sandbox's work folder on the host: the only place copy-out writes.
    pub work_dir: &'a Path,
}

#[derive(Clone, Debug, PartialEq)]
struct Mount {
    host: String,
    guest: String,
    read_only: bool,
    denied: bool,
}

struct Target {
    rec: Record,
    id: String,
    info: Value,
    mounts: Vec<Mount>,
}

fn unavailable(reason: &str) -> Value {
    json!({"unavailable": clip(reason, 300)})
}

fn cancelled() -> Value {
    json!({"cancelled": true})
}

/// The caller's own container under `row`, checked against the engine by exact id and name.
fn target(ctx: &Ctx, row: &str) -> Result<Target, Value> {
    let rec = match ctx.index.resolve(ctx.caller, row) {
        Access::Control(r) => r.clone(),
        // A saved container (`containers::create`, the tab's and the agents' create) is not in
        // the index: the labels Ducky gave it at create name its chat.
        Access::ReadOnly(_) if ctx.index.get(row).is_none() => return saved_target(ctx, row),
        Access::ReadOnly(why) => return Err(unavailable(&format!("read-only: {why}"))),
    };
    if rec.kind != Kind::Box {
        return Err(unavailable("not a container"));
    }
    if ctx.engine.engine_id() != rec.owner.engine {
        return Err(unavailable("a different engine answered"));
    }
    if ctx.engine.state() != EngineState::Ready {
        return Err(unavailable("the engine is not running; inspecting never starts it"));
    }
    let id = rec.id.clone().ok_or_else(|| unavailable("not created yet"))?;
    let info = match ctx.engine.inspect(&id) {
        Ok(Some(v)) => v,
        Ok(None) => return Err(unavailable("the container is gone or was replaced")),
        Err(e) => return Err(unavailable(&e.to_string())),
    };
    let same_id = info.get("Id").and_then(Value::as_str) == Some(id.as_str());
    let same_name = info.get("Name").and_then(Value::as_str).map(|n| n.trim_start_matches('/')) == Some(rec.name.as_str());
    if !same_id || !same_name {
        return Err(unavailable("the container under this name is not the one Ducky made"));
    }
    let mounts = mounts(&info, ctx.work_dir);
    Ok(Target { rec, id, info, mounts })
}

/// The caller's saved container or stack service under `row` (its name or id): the engine's
/// own inspect must carry `ducky.chat` = the caller's chat and either a `ducky.container`
/// name (`containers::create`) or a compose service (`stacks` labels every service). Only
/// Ducky sets `ducky.*`: `RESERVED_LABEL` and `stack_check` refuse them from anyone else.
fn saved_target(ctx: &Ctx, row: &str) -> Result<Target, Value> {
    const NOT_OURS: &str = "read-only: not created by Ducky for this chat";
    if ctx.engine.state() != EngineState::Ready {
        return Err(unavailable("the engine is not running; inspecting never starts it"));
    }
    let info = match ctx.engine.inspect(row) {
        Ok(Some(v)) => v,
        Ok(None) => return Err(unavailable(NOT_OURS)),
        Err(e) => return Err(unavailable(&e.to_string())),
    };
    let labels = info.pointer("/Config/Labels");
    let label = |k: &str| labels.and_then(|l| l.get(k)).and_then(Value::as_str).unwrap_or("");
    let id = info.get("Id").and_then(Value::as_str).unwrap_or("").to_string();
    let name = info.get("Name").and_then(Value::as_str).map(|n| n.trim_start_matches('/')).unwrap_or("").to_string();
    let display = Some(label("ducky.container")).filter(|d| !d.is_empty()).or_else(|| Some(label("com.docker.compose.service")).filter(|s| !s.is_empty() && !label("com.docker.compose.project").is_empty()));
    // The label keeps the name it was made with; its record has the one it has now. A unit test
    // never reads this install's records.
    let renamed = if cfg!(test) { None } else { super::containers::plain_name(&ctx.caller.chat, &name) };
    let Some(display) = renamed.or_else(|| display.map(str::to_string)) else { return Err(unavailable(NOT_OURS)) };
    if label("ducky.chat") != ctx.caller.chat || id.is_empty() || (row != name && row != id) {
        return Err(unavailable(NOT_OURS));
    }
    let rec = Record {
        owner: ctx.caller.clone(),
        kind: Kind::Box,
        display,
        name,
        token: String::new(),
        id: Some(id.clone()),
        refs: Vec::new(),
        created: 0.0,
        state: State::Ready,
        verified: None,
    };
    let mounts = mounts(&info, ctx.work_dir);
    Ok(Target { rec, id, info, mounts })
}

// ---------------------------------------------------------------- summary

/// Allowlisted configuration of the caller's container. Works on a stopped one.
pub fn summary(ctx: &Ctx, row: &str) -> Value {
    let t = match target(ctx, row) {
        Ok(t) => t,
        Err(v) => return v,
    };
    let info = &t.info;
    let s = |p: &str| info.pointer(p).and_then(Value::as_str).unwrap_or("");
    let n = |p: &str| info.pointer(p).and_then(Value::as_i64).filter(|v| *v > 0);
    let image_id = s("/Image");
    let digest = if is_digest(image_id) { image_id } else { "" };
    let health = match s("/State/Health/Status") {
        h @ ("healthy" | "unhealthy" | "starting") => h,
        _ => "none",
    };
    let has_shell = ctx.engine.confined_reads()
        && SHELLS.iter().any(|sh| matches!(walk(ctx.engine, &t.id, sh, &t.mounts), Ok((_, node)) if node.kind == NodeKind::File));
    let mut ports: Vec<String> = ["/NetworkSettings/Ports", "/HostConfig/PortBindings"]
        .iter()
        .filter_map(|p| info.pointer(p).and_then(Value::as_object))
        .flat_map(|m: &Map<String, Value>| m.keys())
        .filter(|k| k.len() <= 16 && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '/'))
        .cloned()
        .collect();
    ports.sort();
    ports.dedup();
    ports.truncate(32);
    let mounts: Vec<Value> = t
        .mounts
        .iter()
        .map(|m| {
            let mut v = json!({"host": m.host, "guest": m.guest, "read_only": m.read_only});
            if m.denied {
                v["denied"] = json!(true);
            }
            v
        })
        .collect();
    json!({
        "image": clip(s("/Config/Image"), 200),
        "digest": digest,
        "health": health,
        "has_shell": has_shell,
        "mounts": mounts,
        "state": clip(s("/State/Status"), 32),
        "running": running(info),
        "restart_count": info.pointer("/RestartCount").and_then(Value::as_u64).unwrap_or(0),
        "limits": {
            "memory_mb": n("/HostConfig/Memory").map(|b| b / (1024 * 1024)),
            "cpus": n("/HostConfig/NanoCpus").map(|c| c as f64 / 1e9),
            "pids": n("/HostConfig/PidsLimit"),
        },
        "ports": ports,
        "working_dir": clip(s("/Config/WorkingDir"), 200),
    })
}

fn running(info: &Value) -> bool {
    info.pointer("/State/Running").and_then(Value::as_bool).unwrap_or(false)
}

fn is_digest(s: &str) -> bool {
    s.strip_prefix("sha256:").is_some_and(|h| h.len() == 64 && h.chars().all(|c| c.is_ascii_hexdigit()))
}

// ---------------------------------------------------------------- processes

/// One page of process names and usage, after pid `cursor` ("" = from the start). A stopped
/// container answers an empty page without asking the engine.
pub fn processes(ctx: &Ctx, row: &str, cursor: &str) -> Value {
    let t = match target(ctx, row) {
        Ok(t) => t,
        Err(v) => return v,
    };
    if !running(&t.info) {
        return json!({"items": [], "next_cursor": null, "stopped": true});
    }
    let after = match cursor {
        "" => None,
        c => match c.parse::<u32>() {
            Ok(n) => Some(n),
            Err(_) => return unavailable("bad cursor"),
        },
    };
    let mut raw = match ctx.engine.processes(&t.id, PROC_SCAN) {
        Ok(r) => r,
        Err(e) => return unavailable(&e.to_string()),
    };
    raw.truncate(PROC_SCAN);
    raw.sort_by_key(|p| p.pid);
    raw.dedup_by_key(|p| p.pid);
    let rest: Vec<&RawProcess> = raw.iter().filter(|p| after.is_none_or(|a| p.pid > a)).collect();
    let page = &rest[..rest.len().min(PROC_PAGE)];
    let items: Vec<Value> = page
        .iter()
        .map(|p| {
            let mut v = json!({"pid": p.pid, "name": process_name(&p.command)});
            if let Some(m) = p.memory_mb.filter(|m| m.is_finite() && *m >= 0.0) {
                v["memory_mb"] = json!(m);
            }
            if let Some(c) = p.cpu_percent.filter(|c| c.is_finite() && *c >= 0.0) {
                v["cpu_percent"] = json!(c);
            }
            v
        })
        .collect();
    let next = (rest.len() > PROC_PAGE).then(|| page[page.len() - 1].pid.to_string());
    json!({"items": items, "next_cursor": next})
}

/// The program's file name only: arguments, paths and anything after them are dropped.
pub fn process_name(command: &str) -> String {
    let command = command.trim();
    let name = if command.starts_with('[') {
        command.split_inclusive(']').next().unwrap_or(command)
    } else {
        let program = command.split_whitespace().next().unwrap_or("");
        program.rsplit('/').next().unwrap_or(program)
    };
    let name: String = name.chars().filter(|c| !c.is_control()).collect();
    if name.is_empty() {
        "?".into()
    } else {
        clip(&name, 64)
    }
}

// ---------------------------------------------------------------- files

/// One page of a directory (`cursor` = entry offset, "" = from the start).
pub fn list_dir(ctx: &Ctx, row: &str, path: &str, cursor: &str, ticket: &Ticket) -> Value {
    let t = match target(ctx, row) {
        Ok(t) => t,
        Err(v) => return v,
    };
    if !ctx.engine.confined_reads() {
        return unavailable("this engine cannot keep file reads inside the container");
    }
    let shown = match clean(path) {
        Ok(c) => join(&c),
        Err(why) => return denied(path, why),
    };
    let Ok(offset) = (if cursor.is_empty() { Ok(0) } else { cursor.parse::<usize>() }) else {
        return denied(&shown, "bad cursor");
    };
    if ticket.cancelled() {
        return cancelled();
    }
    let (resolved, node) = match walk(ctx.engine, &t.id, path, &t.mounts) {
        Ok(x) => x,
        Err(r) => return denied(&shown, &r.0),
    };
    if node.kind != NodeKind::Dir {
        return denied(&shown, "not a folder");
    }
    let mut entries = match ctx.engine.list(&t.id, &resolved, DIR_SCAN + 1) {
        Ok(e) => e,
        Err(e) => return denied(&shown, &e.to_string()),
    };
    if ticket.cancelled() {
        return cancelled();
    }
    let truncated = entries.len() > DIR_SCAN;
    entries.truncate(DIR_SCAN);
    entries.retain(|e| e.kind != NodeKind::Special && plain_name(&e.name));
    entries.sort_by(|a, b| (a.kind != NodeKind::Dir, &a.name).cmp(&(b.kind != NodeKind::Dir, &b.name)));
    let page: Vec<Value> = entries
        .iter()
        .skip(offset)
        .take(DIR_PAGE)
        .map(|e| match e.kind {
            NodeKind::Dir => json!({"name": e.name, "kind": "dir"}),
            NodeKind::Link => json!({"name": e.name, "kind": "link"}),
            _ => json!({"name": e.name, "kind": "file", "size": e.size}),
        })
        .collect();
    let next = (offset + DIR_PAGE < entries.len()).then(|| (offset + DIR_PAGE).to_string());
    json!({"kind": "dir", "path": shown, "entries": page, "truncated": truncated, "next_cursor": next})
}

/// The pane's one `sandbox_files` call (`InspectDir | InspectFile`): a regular file's preview
/// ([`read_file`]) when the path ends in one, else the folder's page ([`list_dir`]), which also
/// gives every refusal. Only the person's click in the panel reaches it, never an agent.
pub fn files(ctx: &Ctx, row: &str, path: &str, cursor: &str, ticket: &Ticket) -> Value {
    let is_file = ctx.engine.confined_reads()
        && target(ctx, row).is_ok_and(|t| walk(ctx.engine, &t.id, path, &t.mounts).is_ok_and(|(_, node)| node.kind == NodeKind::File));
    if is_file { read_file(ctx, row, path, ticket) } else { list_dir(ctx, row, path, cursor, ticket) }
}

/// A bounded preview of one regular file, labelled truncated or binary.
pub fn read_file(ctx: &Ctx, row: &str, path: &str, ticket: &Ticket) -> Value {
    let t = match target(ctx, row) {
        Ok(t) => t,
        Err(v) => return v,
    };
    if !ctx.engine.confined_reads() {
        return unavailable("this engine cannot keep file reads inside the container");
    }
    let shown = match clean(path) {
        Ok(c) => join(&c),
        Err(why) => return denied(path, why),
    };
    if ticket.cancelled() {
        return cancelled();
    }
    let (resolved, node) = match walk(ctx.engine, &t.id, path, &t.mounts) {
        Ok(x) => x,
        Err(r) => return denied(&shown, &r.0),
    };
    if node.kind != NodeKind::File {
        return denied(&shown, "not a regular file");
    }
    let mut bytes = match ctx.engine.read(&t.id, &resolved, PREVIEW_BYTES, ticket) {
        Ok(b) => b,
        Err(e) => return denied(&shown, &e.to_string()),
    };
    if ticket.cancelled() {
        return cancelled();
    }
    let truncated = node.size > PREVIEW_BYTES as u64 || bytes.len() > PREVIEW_BYTES;
    bytes.truncate(PREVIEW_BYTES);
    match preview_text(bytes, truncated) {
        Some(text) => json!({"kind": "text", "path": shown, "text": text, "size": node.size, "truncated": truncated}),
        None => json!({"kind": "binary", "path": shown, "size": node.size}),
    }
}

/// Text when the bytes are UTF-8 without NULs; a character cut by truncation is dropped.
fn preview_text(bytes: Vec<u8>, truncated: bool) -> Option<String> {
    if bytes.contains(&0) {
        return None;
    }
    match String::from_utf8(bytes) {
        Ok(s) => Some(s),
        Err(e) if truncated && e.utf8_error().error_len().is_none() => {
            let end = e.utf8_error().valid_up_to();
            let mut b = e.into_bytes();
            b.truncate(end);
            String::from_utf8(b).ok()
        }
        Err(_) => None,
    }
}

/// Copy one regular file into a new file in this sandbox's work folder. The destination is
/// picked here (`inspected/<box>-<file>`), never overwritten, and the content is never
/// returned. `dry_run` says where it would land without reading or writing anything.
pub fn copy_out(ctx: &Ctx, row: &str, path: &str, dry_run: bool, ticket: &Ticket) -> Value {
    let refused = |why: &str| json!({"refused": why});
    let t = match target(ctx, row) {
        Ok(t) => t,
        Err(v) => return v,
    };
    if !ctx.engine.confined_reads() {
        return refused("denied");
    }
    if ticket.cancelled() {
        return cancelled();
    }
    let (resolved, node) = match walk(ctx.engine, &t.id, path, &t.mounts) {
        Ok(x) => x,
        Err(_) => return refused("denied"),
    };
    if node.kind != NodeKind::File {
        return refused("denied");
    }
    if node.size > COPY_LIMIT {
        return refused("too_large");
    }
    let name = copy_name(&t.rec.display, &resolved);
    let folder = ctx.work_dir.join(COPY_FOLDER);
    match std::fs::symlink_metadata(&folder) {
        Ok(m) if !m.is_dir() || m.file_type().is_symlink() => return refused("denied"),
        _ => {}
    }
    let dest = folder.join(&name);
    if std::fs::symlink_metadata(&dest).is_ok() {
        return refused("exists");
    }
    let work_path = format!("{COPY_FOLDER}/{name}");
    if dry_run {
        return json!({"work_path": work_path, "size_bytes": node.size});
    }
    let bytes = match ctx.engine.read(&t.id, &resolved, COPY_LIMIT as usize + 1, ticket) {
        Ok(b) => b,
        Err(_) => return refused("denied"),
    };
    if ticket.cancelled() {
        return cancelled();
    }
    if bytes.len() as u64 > COPY_LIMIT {
        return refused("too_large");
    }
    if std::fs::create_dir_all(&folder).is_err() {
        return refused("denied");
    }
    let mut file = match OpenOptions::new().write(true).create_new(true).open(&dest) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => return refused("exists"),
        Err(_) => return refused("denied"),
    };
    if file.write_all(&bytes).and_then(|_| file.sync_all()).is_err() {
        drop(file);
        let _ = std::fs::remove_file(&dest);
        return refused("denied");
    }
    json!({"work_path": work_path, "size_bytes": bytes.len()})
}

// ---------------------------------------------------------------- where a copy in lands

/// Where a copy into a container goes, checked: every link on the way is resolved.
#[derive(Debug, PartialEq)]
pub struct Landing {
    /// The container's exact id.
    pub id: String,
    /// The link-free folder it unpacks into, and the name it gets there.
    pub dir: String,
    pub name: String,
    /// What has that name there now.
    pub existing: Option<NodeKind>,
}

/// Checks `path` in the caller's own container `row` as the target of a copy in: an absolute
/// path whose folder exists, not a system folder, and no blocked or read-only mount at it or
/// below it. Err is `(code, sentence)`. Only reads.
pub fn landing(ctx: &Ctx, row: &str, path: &str) -> Result<Landing, (&'static str, String)> {
    let bad = |why: String| ("invalid", why);
    let mut wanted = clean(path).map_err(|_| bad(format!("The target must be a full path in the container, like /etc/app.conf, not '{}'.", clip(path, 200))))?;
    let name = wanted.pop().ok_or_else(|| bad("Name the file in the container too, like /etc/app.conf.".into()))?;
    let t = target(ctx, row).map_err(|no| {
        let why = no["unavailable"].as_str().unwrap_or("the container can't be reached").to_string();
        let foreign = why.starts_with("read-only") || why.contains("gone") || why == "not a container";
        (if foreign { "not_found" } else { "unavailable" }, if foreign { "No such container in this chat's sandbox.".into() } else { why })
    })?;
    let folder = join(&wanted);
    let (dir, node) = walk(ctx.engine, &t.id, &folder, &t.mounts).map_err(|why| bad(format!("{folder} in the container: {}.", why.0)))?;
    if node.kind != NodeKind::Dir {
        return Err(bad(format!("{folder} is not a folder in the container.")));
    }
    let full = if dir == "/" { format!("/{name}") } else { format!("{dir}/{name}") };
    if let Some(why) = refused_at(&full, &t.mounts) {
        return Err(("forbidden", format!("{full} in the container: {why}.")));
    }
    // The innermost mount holding the target says whether it can be written; one below it
    // would be written through by a copied folder.
    let holds = t.mounts.iter().filter(|m| under(&full, &m.guest)).max_by_key(|m| m.guest.len());
    let below = t.mounts.iter().find(|m| m.guest != full && under(&m.guest, &full) && (m.read_only || m.denied));
    if let Some(m) = holds.filter(|m| m.read_only).or(below) {
        return Err(("forbidden", format!("{} in the container is a read-only or blocked mount.", m.guest)));
    }
    let existing = ctx.engine.stat(&t.id, &full).map_err(|e| ("unavailable", clip(&e.to_string(), 200)))?.map(|n| n.kind);
    Ok(Landing { id: t.id, dir, name, existing })
}

/// `<box>-<file>` with only safe characters, never hidden, never empty.
fn copy_name(display: &str, path: &str) -> String {
    let safe = |s: &str| -> String {
        s.chars()
            .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') { c } else { '_' })
            .collect::<String>()
            .trim_matches('.')
            .to_string()
    };
    let base = path.rsplit('/').next().unwrap_or("");
    let mut name = format!("{}-{}", clip(&safe(display), 40), clip(&safe(base), 80));
    name = name.trim_matches(|c| c == '-' || c == '.').to_string();
    if name.is_empty() {
        name = "file".into();
    }
    name
}

fn denied(path: &str, reason: &str) -> Value {
    json!({"kind": "denied", "path": clip(path, 300), "reason": clip(reason, 200)})
}

// ---------------------------------------------------------------- paths and mounts

/// Why a path is refused, in words for the panel.
#[derive(Debug, PartialEq)]
struct Refusal(String);

/// Components of an absolute, plain path; `..` above the root is refused.
fn clean(path: &str) -> Result<Vec<String>, &'static str> {
    if !path.starts_with('/') || path.len() > MAX_PATH || path.chars().any(char::is_control) {
        return Err("not a plain absolute path");
    }
    let mut out: Vec<String> = Vec::new();
    for c in path.split('/') {
        match c {
            "" | "." => {}
            ".." => {
                out.pop().ok_or("the path climbs above the root")?;
            }
            c => out.push(c.to_string()),
        }
    }
    Ok(out)
}

fn join(components: &[String]) -> String {
    format!("/{}", components.join("/"))
}

fn under(path: &str, dir: &str) -> bool {
    let dir = dir.trim_end_matches('/');
    dir.is_empty() || path == dir || path.strip_prefix(dir).is_some_and(|rest| rest.starts_with('/'))
}

fn refused_at(path: &str, mounts: &[Mount]) -> Option<&'static str> {
    if SPECIAL.iter().any(|d| under(path, d)) {
        return Some("system files are not shown");
    }
    if mounts.iter().any(|m| m.denied && under(path, &m.guest)) {
        return Some("outside the mounted folders");
    }
    None
}

/// Walk a path one component at a time, resolving every link here. Returns the link-free
/// path and its node, or why it is refused.
fn walk(engine: &dyn Engine, id: &str, path: &str, mounts: &[Mount]) -> Result<(String, Node), Refusal> {
    let mut todo: Vec<String> = clean(path).map_err(|e| Refusal(e.into()))?.into_iter().rev().collect();
    let mut cur: Vec<String> = Vec::new();
    let mut node = Node { name: "/".into(), kind: NodeKind::Dir, size: 0, link: None };
    let mut hops = 0;
    while let Some(comp) = todo.pop() {
        if comp.is_empty() {
            continue;
        }
        if node.kind != NodeKind::Dir {
            return Err(Refusal("no such file or folder".into()));
        }
        match comp.as_str() {
            "." => continue,
            ".." => {
                if cur.pop().is_none() {
                    return Err(Refusal("a link points outside the container".into()));
                }
                continue;
            }
            _ => {}
        }
        cur.push(comp);
        let here = join(&cur);
        if let Some(why) = refused_at(&here, mounts) {
            return Err(Refusal(why.into()));
        }
        let found = engine.stat(id, &here).map_err(|e| Refusal(clip(&e.to_string(), 200)))?;
        let found = found.ok_or_else(|| Refusal("no such file or folder".into()))?;
        if found.kind == NodeKind::Link {
            hops += 1;
            if hops > MAX_LINKS {
                return Err(Refusal("too many links".into()));
            }
            let target = found.link.unwrap_or_default();
            if target.is_empty() || target.len() > MAX_PATH || target.chars().any(char::is_control) {
                return Err(Refusal("a broken link".into()));
            }
            cur.pop();
            if target.starts_with('/') {
                cur.clear();
            }
            todo.extend(target.split('/').rev().map(String::from));
            node = Node { name: "/".into(), kind: NodeKind::Dir, size: 0, link: None };
            continue;
        }
        node = found;
    }
    let resolved = join(&cur);
    if let Some(why) = refused_at(&resolved, mounts) {
        return Err(Refusal(why.into()));
    }
    Ok((resolved, node))
}

/// Mounts from the inspect document. Secrets, engine sockets and host folders other than
/// this sandbox's work folder are denied, and their host paths are not shown.
fn mounts(info: &Value, work_dir: &Path) -> Vec<Mount> {
    let work = host_forms(work_dir);
    let list = info.get("Mounts").and_then(Value::as_array).map(Vec::as_slice).unwrap_or(&[]);
    list.iter()
        .take(MAX_MOUNTS)
        .filter_map(|m| {
            let guest = join(&clean(m.get("Destination")?.as_str()?).ok()?);
            let ty = m.get("Type").and_then(Value::as_str).unwrap_or("");
            let source = m.get("Source").and_then(Value::as_str).unwrap_or("");
            let rw = m.get("RW").and_then(Value::as_bool).unwrap_or(false);
            let socket = |s: &str| s.ends_with(".sock") || s.contains("docker.sock") || s.contains("podman.sock");
            let secret = ty == "secret" || SECRET_DIRS.iter().any(|d| under(&guest, d)) || socket(source) || socket(&guest);
            let (host, denied) = if secret {
                ("<secret>".to_string(), true)
            } else if ty == "volume" {
                (format!("volume:{}", clip(m.get("Name").and_then(Value::as_str).unwrap_or(""), 64)), false)
            } else if ty == "tmpfs" {
                ("tmpfs".to_string(), false)
            } else if let Some(rel) = within(source, &work) {
                (format!("<work>{}", clip(&rel, 200)), false)
            } else {
                ("<host>".to_string(), true)
            };
            Some(Mount { host, guest, read_only: !rw, denied })
        })
        .collect()
}

/// The work folder as an engine may report it: `c:/x`, `/mnt/c/x`, `/c/x`, and its place in
/// Ducky's Windows machine (`/ducky/data/…`), all lowercased.
fn host_forms(work_dir: &Path) -> Vec<String> {
    let base = work_dir.to_string_lossy().replace('\\', "/").trim_end_matches('/').to_lowercase();
    let mut forms = vec![base.clone()];
    if let Some(in_machine) = super::vm::paths::machine_path(&work_dir.to_string_lossy()).map(|p| p.to_lowercase()).filter(|p| *p != base) {
        forms.push(in_machine);
    }
    if let Some((drive, rest)) = base.split_once(":/") {
        if drive.len() == 1 {
            forms.push(format!("/mnt/{drive}/{rest}"));
            forms.push(format!("/{drive}/{rest}"));
        }
    }
    forms
}

/// The part of `source` inside the work folder (`""` or `/sub`), if it is inside.
fn within(source: &str, forms: &[String]) -> Option<String> {
    let src = source.replace('\\', "/").to_lowercase();
    let comps = clean(&if src.starts_with('/') { src.clone() } else { format!("/{src}") }).ok()?;
    let src = join(&comps);
    forms.iter().find_map(|f| {
        let f = if f.starts_with('/') { f.clone() } else { format!("/{f}") };
        under(&src, &f).then(|| src[f.len().min(src.len())..].to_string())
    })
}

fn plain_name(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && name.len() <= 255 && !name.contains('/') && !name.chars().any(char::is_control)
}

fn clip(s: &str, max: usize) -> String {
    match s.char_indices().nth(max) {
        Some((i, _)) => s[..i].to_string(),
        None => s.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::resources::State;
    use std::collections::BTreeMap;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    const ID: &str = "c0ffee";

    struct Fake {
        info: Option<Value>,
        nodes: BTreeMap<String, (Node, Vec<u8>)>,
        procs: Vec<RawProcess>,
        state: EngineState,
        confined: bool,
        calls: Mutex<Vec<String>>,
        on_read: Option<Box<dyn Fn()>>,
    }

    impl Fake {
        fn new(name: &str, running: bool) -> Self {
            let info = json!({
                "Id": ID, "Name": format!("/{name}"), "Image": format!("sha256:{}", "a".repeat(64)),
                "RestartCount": 2,
                "State": {"Status": if running { "running" } else { "exited" }, "Running": running},
                "Config": {"Image": "ghcr.io/me/server:1", "WorkingDir": "/app",
                           "Env": ["API_KEY=CANARY_ENV"], "Cmd": ["--token", "CANARY_ARG"],
                           "Entrypoint": ["/app/server"], "Labels": {"x": "CANARY_LABEL"}},
                "HostConfig": {"Memory": 512 * 1024 * 1024, "NanoCpus": 1_500_000_000i64, "PidsLimit": 256,
                               "PortBindings": {"8080/tcp": [{"HostPort": "CANARY_PORT"}]}},
                "Mounts": [],
            });
            let mut f = Fake {
                info: Some(info),
                nodes: BTreeMap::new(),
                procs: Vec::new(),
                state: EngineState::Ready,
                confined: true,
                calls: Mutex::new(Vec::new()),
                on_read: None,
            };
            for d in ["/app", "/out", "/etc", "/proc"] {
                f.dir(d);
            }
            f
        }
        fn put(&mut self, path: &str, kind: NodeKind, bytes: Vec<u8>, size: u64, link: Option<&str>) {
            let name = path.rsplit('/').next().unwrap().to_string();
            self.nodes.insert(path.into(), (Node { name, kind, size, link: link.map(String::from) }, bytes));
        }
        fn dir(&mut self, p: &str) {
            self.put(p, NodeKind::Dir, vec![], 0, None);
        }
        fn file(&mut self, p: &str, b: &[u8]) {
            self.put(p, NodeKind::File, b.to_vec(), b.len() as u64, None);
        }
        fn link(&mut self, p: &str, to: &str) {
            self.put(p, NodeKind::Link, vec![], 0, Some(to));
        }
        fn mount(&mut self, v: Value) {
            self.info.as_mut().unwrap()["Mounts"].as_array_mut().unwrap().push(v);
        }
        fn log(&self, s: String) {
            self.calls.lock().unwrap().push(s);
        }
        fn called(&self, prefix: &str) -> usize {
            self.calls.lock().unwrap().iter().filter(|c| c.starts_with(prefix)).count()
        }
    }

    impl Engine for Fake {
        fn engine_id(&self) -> String {
            "eng".into()
        }
        fn state(&self) -> EngineState {
            self.state.clone()
        }
        fn inspect(&self, id: &str) -> VmResult<Option<Value>> {
            self.log(format!("inspect {id}"));
            Ok(self.info.clone().filter(|i| i["Id"] == id))
        }
        fn processes(&self, id: &str, limit: usize) -> VmResult<Vec<RawProcess>> {
            self.log(format!("top {id}"));
            Ok(self.procs.iter().take(limit).cloned().collect())
        }
        fn stat(&self, _id: &str, path: &str) -> VmResult<Option<Node>> {
            self.log(format!("stat {path}"));
            Ok(self.nodes.get(path).map(|(n, _)| n.clone()))
        }
        fn list(&self, _id: &str, path: &str, limit: usize) -> VmResult<Vec<Node>> {
            self.log(format!("list {path} {limit}"));
            let prefix = if path == "/" { "/".to_string() } else { format!("{path}/") };
            Ok(self
                .nodes
                .iter()
                .filter(|(k, _)| k.strip_prefix(&prefix).is_some_and(|r| !r.is_empty() && !r.contains('/')))
                .take(limit)
                .map(|(_, (n, _))| n.clone())
                .collect())
        }
        fn read(&self, _id: &str, path: &str, max: usize, _t: &Ticket) -> VmResult<Vec<u8>> {
            self.log(format!("read {path}"));
            if let Some(hook) = &self.on_read {
                hook();
            }
            let (n, b) = self.nodes.get(path).expect("read only resolved files");
            assert_eq!(n.kind, NodeKind::File, "read only regular files");
            Ok(b.iter().take(max).copied().collect())
        }
        fn confined_reads(&self) -> bool {
            self.confined
        }
    }

    fn setup(kind: Kind) -> (Index, Owner, String) {
        let mut index = Index::new();
        let owner = index.owner("eng", "chat-1", "proj", 1).unwrap();
        let rec = index.reserve(&owner, kind, "server", &[], &BTreeMap::new()).unwrap();
        let r = index.records.iter_mut().find(|r| r.name == rec.name).unwrap();
        r.id = Some(ID.into());
        r.state = State::Ready;
        (index, owner, rec.name)
    }

    fn work_dir() -> PathBuf {
        static N: AtomicU64 = AtomicU64::new(0);
        let d = std::env::temp_dir().join(format!("ducky-inspect-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn ticket() -> Ticket {
        Arc::new(Selections::default()).select("k")
    }

    macro_rules! ctx {
        ($index:expr, $owner:expr, $fake:expr, $work:expr) => {
            Ctx { index: &$index, caller: &$owner, engine: &$fake, work_dir: &$work }
        };
    }

    #[test]
    fn shell_free_image_is_inspectable() {
        let (index, owner, name) = setup(Kind::Box);
        let mut fake = Fake::new(&name, true);
        fake.file("/app/server", b"\x7fELF\0\0");
        let w = work_dir();
        let ctx = ctx!(index, owner, fake, w);
        let s = summary(&ctx, &name);
        assert_eq!(s["has_shell"], false);
        assert_eq!(s["image"], "ghcr.io/me/server:1");
        assert_eq!(s["digest"], format!("sha256:{}", "a".repeat(64)));
        assert_eq!(s["health"], "none");
        assert_eq!(s["restart_count"], 2);
        assert_eq!(s["limits"]["memory_mb"], 512);
        assert_eq!(s["limits"]["pids"], 256);
        assert_eq!(s["ports"], json!(["8080/tcp"]));
        let root = list_dir(&ctx, &name, "/", "", &ticket());
        assert_eq!(root["kind"], "dir");
        let names: Vec<&str> = root["entries"].as_array().unwrap().iter().map(|e| e["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["app", "etc", "out", "proc"]);
        // A busybox-style link to a real shell counts.
        fake.file("/bin/busybox", b"x");
        fake.dir("/bin");
        fake.link("/bin/sh", "busybox");
        let ctx = ctx!(index, owner, fake, w);
        assert_eq!(summary(&ctx, &name)["has_shell"], true);
        let _ = std::fs::remove_dir_all(&w);
    }

    #[test]
    fn stopped_container_is_read_without_starting_it() {
        let (index, owner, name) = setup(Kind::Box);
        let mut fake = Fake::new(&name, false);
        fake.file("/out/result.log", b"done\n");
        fake.procs.push(RawProcess { pid: 1, command: "server".into(), memory_mb: None, cpu_percent: None });
        let w = work_dir();
        let ctx = ctx!(index, owner, fake, w);
        assert_eq!(summary(&ctx, &name)["running"], false);
        let p = processes(&ctx, &name, "");
        assert_eq!(p, json!({"items": [], "next_cursor": null, "stopped": true}));
        assert_eq!(fake.called("top"), 0);
        let f = read_file(&ctx, &name, "/out/result.log", &ticket());
        assert_eq!(f["kind"], "text");
        assert_eq!(f["text"], "done\n");
        assert_eq!(f["truncated"], false);
        // Inspecting changed nothing about the container.
        assert_eq!(fake.info.as_ref().unwrap()["State"]["Running"], false);
        let _ = std::fs::remove_dir_all(&w);
    }

    #[test]
    fn a_saved_container_is_inspected_by_its_create_labels() {
        // `containers::create` makes no index record: only its labels name the chat.
        let index = Index::new();
        let owner = index.owner("eng", "chat-1", "chat-1", 0).unwrap();
        let mut fake = Fake::new("ducky-chat-1-uiweb-1", true);
        fake.info.as_mut().unwrap()["Config"]["Labels"] = json!({"ducky.chat": "chat-1", "ducky.container": "uiweb"});
        fake.file("/etc/nginx.conf", b"x");
        let w = work_dir();
        let s = summary(&ctx!(index, owner, fake, w), ID);
        assert_eq!((&s["image"], &s["ports"]), (&json!("ghcr.io/me/server:1"), &json!(["8080/tcp"])), "{s}");
        let etc = list_dir(&ctx!(index, owner, fake, w), ID, "/etc", "", &ticket());
        assert_eq!(etc["kind"], "dir", "{etc}");
        // Another chat's labels, a container with no create label, an unknown id: read-only.
        let other = index.owner("eng", "chat-2", "chat-2", 0).unwrap();
        assert!(summary(&ctx!(index, other, fake, w), ID)["unavailable"].as_str().unwrap().starts_with("read-only"));
        fake.info.as_mut().unwrap()["Config"]["Labels"] = json!({"ducky.chat": "chat-1"});
        assert!(summary(&ctx!(index, owner, fake, w), ID)["unavailable"].as_str().unwrap().starts_with("read-only"));
        // A stack's service (Ducky labels every service with its chat): the chat's own, never another's.
        fake.info.as_mut().unwrap()["Config"]["Labels"] = json!({"ducky.chat": "chat-1", "com.docker.compose.project": "ducky-ab12-shop", "com.docker.compose.service": "api"});
        assert_eq!(summary(&ctx!(index, owner, fake, w), ID)["image"], "ghcr.io/me/server:1", "a service of the chat's stack");
        assert!(summary(&ctx!(index, other, fake, w), ID)["unavailable"].as_str().unwrap().starts_with("read-only"), "another chat's service");
        fake.info.as_mut().unwrap()["Config"]["Labels"] = json!({"ducky.chat": "chat-1", "com.docker.compose.service": "api"});
        assert!(summary(&ctx!(index, owner, fake, w), ID)["unavailable"].as_str().unwrap().starts_with("read-only"), "a service with no project");
        assert!(summary(&ctx!(index, owner, fake, w), "deadbeef")["unavailable"].as_str().unwrap().starts_with("read-only"));
        // A sleeping engine is never woken for it.
        fake.state = EngineState::Sleeping;
        let calls = fake.called("inspect");
        assert!(summary(&ctx!(index, owner, fake, w), ID)["unavailable"].as_str().unwrap().contains("not running"));
        assert_eq!(fake.called("inspect"), calls);
        let _ = std::fs::remove_dir_all(&w);
    }

    #[test]
    fn replaced_gone_foreign_and_non_containers_are_unavailable() {
        let (index, owner, name) = setup(Kind::Box);
        let w = work_dir();
        // Same name, new id: the recorded id is gone.
        let mut fake = Fake::new(&name, true);
        fake.info.as_mut().unwrap()["Id"] = json!("other-id");
        assert!(summary(&ctx!(index, owner, fake, w), &name)["unavailable"].is_string());
        // Same id, another name.
        let fake = Fake::new("ducky-box-someone-else", true);
        assert!(summary(&ctx!(index, owner, fake, w), &name)["unavailable"].as_str().unwrap().contains("not the one"));
        // Another chat's container.
        let other = index.owner("eng", "chat-2", "proj", 1).unwrap();
        let fake = Fake::new(&name, true);
        assert!(summary(&ctx!(index, other, fake, w), &name)["unavailable"].as_str().unwrap().starts_with("read-only"));
        assert_eq!(fake.called("inspect"), 0);
        // A row that is not a container.
        let (index2, owner2, image) = setup(Kind::Image);
        let fake = Fake::new(&image, true);
        assert_eq!(summary(&ctx!(index2, owner2, fake, w), &image)["unavailable"], "not a container");
        // A sleeping engine is never woken.
        let mut fake = Fake::new(&name, true);
        fake.state = EngineState::Sleeping;
        assert!(processes(&ctx!(index, owner, fake, w), &name, "")["unavailable"].is_string());
        assert_eq!(fake.called("inspect"), 0);
        let _ = std::fs::remove_dir_all(&w);
    }

    #[test]
    fn large_directory_is_paged_and_bounded() {
        let (index, owner, name) = setup(Kind::Box);
        let mut fake = Fake::new(&name, true);
        fake.dir("/data");
        for i in 0..(DIR_SCAN + 500) {
            fake.file(&format!("/data/f{i:05}"), b"");
        }
        let w = work_dir();
        let ctx = ctx!(index, owner, fake, w);
        let first = list_dir(&ctx, &name, "/data", "", &ticket());
        assert_eq!(first["entries"].as_array().unwrap().len(), DIR_PAGE);
        assert_eq!(first["truncated"], true);
        assert_eq!(first["next_cursor"], DIR_PAGE.to_string());
        assert_eq!(fake.called(&format!("list /data {}", DIR_SCAN + 1)), 1);
        let last = list_dir(&ctx, &name, "/data", &(DIR_SCAN - 10).to_string(), &ticket());
        assert_eq!(last["entries"].as_array().unwrap().len(), 10);
        assert_eq!(last["next_cursor"], Value::Null);
        let _ = std::fs::remove_dir_all(&w);
    }

    #[test]
    fn the_panes_file_call_shows_a_files_text_and_still_lists_a_folder() {
        let (index, owner, name) = setup(Kind::Box);
        let mut fake = Fake::new(&name, false);
        fake.file("/app/notes.txt", b"hello\n");
        fake.file("/out/blob.bin", &[1, 0, 2]);
        fake.link("/out/notes", "../app/notes.txt");
        let w = work_dir();
        let ctx = ctx!(index, owner, fake, w);
        let text = files(&ctx, &name, "/app/notes.txt", "", &ticket());
        assert_eq!(text, json!({"kind": "text", "path": "/app/notes.txt", "text": "hello\n", "size": 6, "truncated": false}));
        assert_eq!(files(&ctx, &name, "/out/notes", "", &ticket())["text"], "hello\n", "a link to a file opens the file");
        assert_eq!(files(&ctx, &name, "/out/blob.bin", "", &ticket())["kind"], "binary");
        let dir = files(&ctx, &name, "/app", "", &ticket());
        assert_eq!(dir["kind"], "dir", "{dir}");
        assert_eq!(dir["entries"][0]["name"], "notes.txt");
        // The same walls as the folder list: nothing outside the container, no system files.
        for path in ["/../etc/passwd", "/proc/1/environ"] {
            let r = files(&ctx, &name, path, "", &ticket());
            assert_eq!(r["kind"], "denied", "{path}: {r}");
        }
        assert_eq!(fake.called("read /proc"), 0);
        // Another chat's container: no read at all.
        let other = index.owner("eng", "chat-2", "proj", 1).unwrap();
        let foreign = files(&ctx!(index, other, fake, w), &name, "/app/notes.txt", "", &ticket());
        assert!(foreign["unavailable"].is_string(), "{foreign}");
        assert_eq!(fake.called("read /app"), 2, "the file and the link to it; nothing for the other chat");
        let _ = std::fs::remove_dir_all(&w);
    }

    #[test]
    fn binary_and_long_files_are_labelled() {
        let (index, owner, name) = setup(Kind::Box);
        let mut fake = Fake::new(&name, true);
        fake.file("/out/blob.bin", &[1, 2, 0, 3]);
        fake.file("/out/bad.txt", &[0xff, 0xfe, b'a']);
        let long = format!("a{}", "é".repeat(PREVIEW_BYTES)); // the preview ends mid-character
        fake.file("/out/big.log", long.as_bytes());
        let w = work_dir();
        let ctx = ctx!(index, owner, fake, w);
        assert_eq!(read_file(&ctx, &name, "/out/blob.bin", &ticket()), json!({"kind": "binary", "path": "/out/blob.bin", "size": 4}));
        assert_eq!(read_file(&ctx, &name, "/out/bad.txt", &ticket())["kind"], "binary");
        let big = read_file(&ctx, &name, "/out/big.log", &ticket());
        assert_eq!(big["kind"], "text");
        assert_eq!(big["truncated"], true);
        assert_eq!(big["size"], long.len());
        assert!(big["text"].as_str().unwrap().len() <= PREVIEW_BYTES);
        let _ = std::fs::remove_dir_all(&w);
    }

    #[test]
    fn links_special_files_and_system_dirs_are_refused() {
        let (index, owner, name) = setup(Kind::Box);
        let mut fake = Fake::new(&name, true);
        fake.file("/etc/app.conf", b"ok");
        fake.link("/out/conf", "../etc/app.conf");
        fake.link("/out/escape", "../../../../etc/app.conf");
        fake.link("/out/environ", "/proc/self/environ");
        fake.link("/out/loop", "loop");
        fake.link("/out/through-file", "/etc/app.conf/..");
        fake.put("/out/pipe", NodeKind::Special, vec![], 0, None);
        let w = work_dir();
        let ctx = ctx!(index, owner, fake, w);
        assert_eq!(read_file(&ctx, &name, "/out/conf", &ticket())["text"], "ok");
        for (path, why) in [
            ("/out/escape", "outside the container"),
            ("/out/environ", "system files"),
            ("/proc/1/environ", "system files"),
            ("/out/loop", "too many links"),
            ("/out/through-file", "no such"),
            ("/out/pipe", "not a regular file"),
            ("/../etc/app.conf", "above the root"),
        ] {
            let r = read_file(&ctx, &name, path, &ticket());
            assert_eq!(r["kind"], "denied", "{path}");
            assert!(r["reason"].as_str().unwrap().contains(why), "{path}: {r}");
        }
        assert_eq!(copy_out(&ctx, &name, "/out/pipe", true, &ticket()), json!({"refused": "denied"}));
        // Special files are not listed; links are, as links.
        let out = list_dir(&ctx, &name, "/out", "", &ticket());
        let kinds: Vec<(String, String)> = out["entries"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| (e["name"].as_str().unwrap().into(), e["kind"].as_str().unwrap().into()))
            .collect();
        assert!(!kinds.iter().any(|(n, _)| n == "pipe"));
        assert!(kinds.contains(&("conf".into(), "link".into())));
        assert_eq!(fake.called("read /proc"), 0);
        let _ = std::fs::remove_dir_all(&w);
    }

    #[test]
    fn private_and_secret_mounts_are_denied_and_hidden() {
        let (index, owner, name) = setup(Kind::Box);
        let w = work_dir();
        let mut fake = Fake::new(&name, true);
        fake.mount(json!({"Type": "bind", "Source": "C:\\Users\\someone\\private", "Destination": "/home", "RW": false}));
        fake.mount(json!({"Type": "bind", "Source": "/run/secrets/db", "Destination": "/run/secrets/db", "RW": false}));
        fake.mount(json!({"Type": "bind", "Source": w.join("out").to_string_lossy(), "Destination": "/work", "RW": true}));
        fake.mount(json!({"Type": "volume", "Name": "data", "Source": "/var/lib/x", "Destination": "/data", "RW": true}));
        fake.dir("/home");
        fake.file("/home/notes.txt", b"private");
        fake.link("/out/sneaky", "/home/notes.txt");
        fake.dir("/work");
        fake.file("/work/a.txt", b"shared");
        let ctx = ctx!(index, owner, fake, w);
        let s = summary(&ctx, &name);
        let m = s["mounts"].as_array().unwrap();
        assert_eq!(m[0], json!({"host": "<host>", "guest": "/home", "read_only": true, "denied": true}));
        assert_eq!(m[1]["host"], "<secret>");
        assert_eq!(m[1]["denied"], true);
        assert_eq!(m[2], json!({"host": "<work>/out", "guest": "/work", "read_only": false}));
        assert_eq!(m[3], json!({"host": "volume:data", "guest": "/data", "read_only": false}));
        assert!(!s.to_string().contains("someone"));
        assert_eq!(list_dir(&ctx, &name, "/home", "", &ticket())["reason"], "outside the mounted folders");
        assert_eq!(read_file(&ctx, &name, "/out/sneaky", &ticket())["kind"], "denied");
        assert_eq!(read_file(&ctx, &name, "/work/a.txt", &ticket())["text"], "shared");
        assert_eq!(fake.called("read /home"), 0);
        assert_eq!(fake.called("stat /home"), 0);
        let _ = std::fs::remove_dir_all(&w);
    }

    #[test]
    fn a_new_selection_cancels_the_old_read() {
        let (index, owner, name) = setup(Kind::Box);
        let sel = Arc::new(Selections::default());
        let w = work_dir();
        let mut fake = Fake::new(&name, true);
        fake.file("/out/a.txt", b"a");
        // Cancelled before it starts: the engine is never asked.
        let old = sel.select("k");
        let _new = sel.select("k");
        assert!(old.cancelled());
        assert_eq!(read_file(&ctx!(index, owner, fake, w), &name, "/out/a.txt", &old), json!({"cancelled": true}));
        assert_eq!(fake.called("read"), 0);
        // Selection changes while the engine reads: the late reply is dropped.
        let sel2 = Arc::clone(&sel);
        fake.on_read = Some(Box::new(move || {
            sel2.select("k");
        }));
        let t = sel.select("k");
        let ctx = ctx!(index, owner, fake, w);
        assert_eq!(read_file(&ctx, &name, "/out/a.txt", &t), json!({"cancelled": true}));
        let t = sel.select("k");
        assert_eq!(copy_out(&ctx, &name, "/out/a.txt", false, &t), json!({"cancelled": true}));
        assert!(!w.join(COPY_FOLDER).join("server-a.txt").exists());
        // Other keys are untouched.
        let other = sel.select("other");
        assert!(!other.cancelled());
        let _ = std::fs::remove_dir_all(&w);
    }

    #[test]
    fn copy_out_makes_one_new_file_in_the_work_folder() {
        let (index, owner, name) = setup(Kind::Box);
        let w = work_dir();
        let mut fake = Fake::new(&name, false);
        fake.file("/out/report.txt", b"result 42");
        fake.put("/out/huge.bin", NodeKind::File, vec![], COPY_LIMIT + 1, None);
        let ctx = ctx!(index, owner, fake, w);
        let dry = copy_out(&ctx, &name, "/out/report.txt", true, &ticket());
        assert_eq!(dry, json!({"work_path": "inspected/server-report.txt", "size_bytes": 9}));
        assert!(!w.join(COPY_FOLDER).exists());
        assert_eq!(fake.called("read"), 0);
        let done = copy_out(&ctx, &name, "/out/report.txt", false, &ticket());
        assert_eq!(done, json!({"work_path": "inspected/server-report.txt", "size_bytes": 9}));
        assert!(!done.to_string().contains("result 42"));
        let dest = w.join(COPY_FOLDER).join("server-report.txt");
        assert_eq!(std::fs::read(&dest).unwrap(), b"result 42");
        // Never overwrites, dry run or not.
        std::fs::write(&dest, b"mine").unwrap();
        assert_eq!(copy_out(&ctx, &name, "/out/report.txt", true, &ticket()), json!({"refused": "exists"}));
        assert_eq!(copy_out(&ctx, &name, "/out/report.txt", false, &ticket()), json!({"refused": "exists"}));
        assert_eq!(std::fs::read(&dest).unwrap(), b"mine");
        assert_eq!(copy_out(&ctx, &name, "/out/huge.bin", false, &ticket()), json!({"refused": "too_large"}));
        assert_eq!(copy_out(&ctx, &name, "/proc/1/environ", false, &ticket()), json!({"refused": "denied"}));
        assert_eq!(copy_out(&ctx, &name, "/out", false, &ticket()), json!({"refused": "denied"}));
        let _ = std::fs::remove_dir_all(&w);
    }

    #[test]
    fn a_copy_in_lands_only_where_it_may() {
        let (index, owner, name) = setup(Kind::Box);
        let mut fake = Fake::new(&name, false);
        fake.file("/etc/app.conf", b"old");
        fake.link("/conf", "/etc");
        fake.dir("/ro");
        fake.dir("/host");
        fake.dir("/app/in");
        fake.mount(json!({"Type": "volume", "Name": "v", "Source": "/v", "Destination": "/ro", "RW": false}));
        fake.mount(json!({"Type": "bind", "Source": "/home/me", "Destination": "/host", "RW": true}));
        fake.mount(json!({"Type": "bind", "Source": "/home/me", "Destination": "/app/in/secret", "RW": true}));
        let w = work_dir();
        let ctx = ctx!(index, owner, fake, w);
        let at = |path: &str| landing(&ctx, &name, path);
        let there = |dir: &str, name: &str, existing| Ok(Landing { id: ID.into(), dir: dir.into(), name: name.into(), existing });
        assert_eq!(at("/etc/new.conf"), there("/etc", "new.conf", None), "a stopped container takes a copy too");
        assert_eq!(at("/conf/app.conf"), there("/etc", "app.conf", Some(NodeKind::File)), "the folder's link is resolved");
        for (path, code) in [("etc/app.conf", "invalid"), ("/", "invalid"), ("/gone/a", "invalid"), ("/etc/app.conf/a", "invalid"), ("/proc/a", "invalid"), ("/dev", "forbidden"), ("/ro/a", "forbidden"), ("/host/a", "invalid"), ("/app/in", "forbidden")] {
            assert_eq!(at(path).unwrap_err().0, code, "{path}");
        }
        let _ = std::fs::remove_dir_all(&w);
    }

    #[test]
    fn environment_and_argument_canaries_never_leave() {
        let (index, owner, name) = setup(Kind::Box);
        let w = work_dir();
        let mut fake = Fake::new(&name, true);
        fake.procs = vec![
            RawProcess { pid: 7, command: "/app/server --password CANARY_PS".into(), memory_mb: Some(20.5), cpu_percent: Some(1.0) },
            RawProcess { pid: 1, command: "[kthreadd] CANARY_K".into(), memory_mb: None, cpu_percent: Some(f64::NAN) },
        ];
        fake.file("/out/ok.txt", b"fine");
        let ctx = ctx!(index, owner, fake, w);
        let p = processes(&ctx, &name, "");
        assert_eq!(p["items"][0], json!({"pid": 1, "name": "[kthreadd]"}));
        assert_eq!(p["items"][1], json!({"pid": 7, "name": "server", "memory_mb": 20.5, "cpu_percent": 1.0}));
        let all = [
            summary(&ctx, &name),
            p.clone(),
            list_dir(&ctx, &name, "/", "", &ticket()),
            read_file(&ctx, &name, "/out/ok.txt", &ticket()),
            copy_out(&ctx, &name, "/out/ok.txt", true, &ticket()),
        ];
        for reply in all {
            let text = reply.to_string();
            assert!(!text.contains("CANARY_ENV") && !text.contains("CANARY_ARG") && !text.contains("CANARY_LABEL"), "{text}");
            assert!(!text.contains("CANARY_PS") && !text.contains("CANARY_K") && !text.contains("CANARY_PORT"), "{text}");
        }
        let _ = std::fs::remove_dir_all(&w);
    }

    #[test]
    fn processes_page_by_pid() {
        let (index, owner, name) = setup(Kind::Box);
        let w = work_dir();
        let mut fake = Fake::new(&name, true);
        fake.procs = (1..=250).rev().map(|pid| RawProcess { pid, command: format!("w{pid}"), memory_mb: None, cpu_percent: None }).collect();
        let ctx = ctx!(index, owner, fake, w);
        let a = processes(&ctx, &name, "");
        assert_eq!(a["items"].as_array().unwrap().len(), PROC_PAGE);
        assert_eq!(a["next_cursor"], "100");
        let c = processes(&ctx, &name, "200");
        assert_eq!(c["items"].as_array().unwrap().len(), 50);
        assert_eq!(c["next_cursor"], Value::Null);
        assert!(processes(&ctx, &name, "x")["unavailable"].is_string());
        let _ = std::fs::remove_dir_all(&w);
    }

    #[test]
    fn unconfined_engine_answers_unavailable_for_files() {
        let (index, owner, name) = setup(Kind::Box);
        let w = work_dir();
        let mut fake = Fake::new(&name, true);
        fake.confined = false;
        fake.file("/bin/sh", b"x");
        let ctx = ctx!(index, owner, fake, w);
        assert!(list_dir(&ctx, &name, "/", "", &ticket())["unavailable"].is_string());
        assert!(read_file(&ctx, &name, "/bin/sh", &ticket())["unavailable"].is_string());
        assert_eq!(copy_out(&ctx, &name, "/bin/sh", true, &ticket()), json!({"refused": "denied"}));
        assert_eq!(summary(&ctx, &name)["has_shell"], false);
        assert_eq!(fake.called("stat"), 0);
        let _ = std::fs::remove_dir_all(&w);
    }

    #[test]
    fn names_are_reduced_to_the_program() {
        assert_eq!(process_name("/usr/local/bin/node /app/index.js --key=s3cr3t"), "node");
        assert_eq!(process_name("  "), "?");
        assert_eq!(process_name("[kworker/0:1] extra"), "[kworker/0:1]");
        assert_eq!(copy_name("my box", "/out/../x y.txt"), "my_box-x_y.txt");
        assert_eq!(copy_name("", "/out/.hidden"), "hidden");
    }
}
