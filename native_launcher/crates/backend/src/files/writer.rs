//! The write pipeline (`backend/workspace/writer.py`): the only code that changes files
//! in the person's projects. [`apply`] is its one public write; everything that touches
//! the disk below it is private to this module (`no_direct_writes` checks the crate).
//!
//! Stages: resolve (confine the path to its project) → ask (a coding agent under "Ask
//! before changes") → lock (a thread lock and an OS sidecar lock per path, shared with
//! the Python backend's) → ignore rules (agents) → policy (lanes, …; a denial changes
//! nothing) → read the old text → write (temp file + rename) → journal → observers.
//!
//! A `.verse` entry moved or deleted on the island UEFN has open goes through Epic's
//! VerseToolset ([`editor`]), else file by file, so UEFN's Verse build follows it.
//!
//! ponytail: the guard events Python emits on a denial (`events.FileGuardEvent`) wait for
//! the event push; the denial itself is enforced here.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, LazyLock, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use super::diff::{line_delta, splitlines};
use super::editor::{self, Editor};
use super::ignore::{self, IgnorePolicy};
use super::paths::{content_hash, island_root, is_content_root, is_sandbox_path, normalize_rel, normcase, posix_full_path, pyrepr, real_path, rel_from_root, require_inside_project};

/// Larger files are never read for a restore point.
pub const TEXT_READ_MAX_BYTES: u64 = 8 * 1024 * 1024;
pub const SOURCE_AGENT: &str = "agent";
pub const SOURCE_USER: &str = "user";
pub const JOURNAL_UNAVAILABLE: &str = "Change journal unavailable: this edit was applied but not ledgered.";
pub const NOT_APPROVED: &str = "The person did not approve this change (the chat is set to Ask before changes).";

/// Who is writing (`identity.RunContext`).
#[derive(Clone, Debug, Default)]
pub struct Ctx {
    pub source: String,
    pub conv_id: String,
    pub run_id: String,
    /// The member's write lane, resolved from its group roster; None = unrestricted.
    pub lane: Option<Vec<String>>,
    pub leader_conv_id: String,
    pub coding_agent: String,
    /// The chat's permission mode is "Ask before changes".
    pub ask_before_changes: bool,
}

impl Ctx {
    pub fn agent(conv_id: &str) -> Self {
        Ctx { source: SOURCE_AGENT.into(), conv_id: conv_id.into(), ..Ctx::default() }
    }

    pub fn user() -> Self {
        Ctx { source: SOURCE_USER.into(), ..Ctx::default() }
    }

    fn is_agent(&self) -> bool {
        self.source == SOURCE_AGENT
    }
}

/// What a policy is asked about (`policy.WriteRequest`). `paths` are project-relative;
/// the destination is last for a rename or move.
#[derive(Clone, Debug, Default)]
pub struct Request {
    pub op: String,
    pub paths: Vec<String>,
    pub tool: String,
    pub ctx: Option<Ctx>,
    /// The root of another of the person's projects the paths are in; "" = the open one.
    pub other_project: String,
}

/// A policy's answer (`policy.Decision`).
#[derive(Clone, Debug, PartialEq)]
pub struct Decision {
    pub allow: bool,
    pub reason: String,
    pub hint: String,
    /// A shadow-mode policy would have refused: the write goes on and is flagged.
    pub shadow_violation: bool,
    pub policy: String,
    pub details: Map<String, Value>,
}

impl Decision {
    pub fn allow() -> Self {
        Decision { allow: true, reason: String::new(), hint: String::new(), shadow_violation: false, policy: String::new(), details: Map::new() }
    }

    pub fn in_lane(&self) -> bool {
        self.allow && !self.shadow_violation
    }
}

pub trait Policy: Send + Sync {
    fn name(&self) -> &str;
    fn check(&self, request: &Request) -> Decision;
}

/// `evaluate`: the first denial wins, then the first shadow violation, then the first
/// policy that applied and passed.
pub fn evaluate(policies: &[Arc<dyn Policy>], request: &Request) -> Decision {
    let (mut shadow, mut applied) = (None, None);
    for policy in policies {
        let decision = policy.check(request);
        if !decision.allow {
            return decision;
        }
        if decision.shadow_violation {
            shadow.get_or_insert(decision);
        } else if !decision.policy.is_empty() {
            applied.get_or_insert(decision);
        }
    }
    shadow.or(applied).unwrap_or_else(Decision::allow)
}

/// One change. Paths are project-relative or full; `from` of an import or a restore is
/// outside the project (another disk, the undo trash).
#[derive(Clone, Debug)]
pub enum Op {
    Write { content: String, expected_hash: Option<String> },
    Create { content: String },
    Rename { from: String },
    Move { from: String },
    Copy { from: String },
    Import { from: PathBuf },
    /// An import of one file that replaces the file already there (`ducky_storage_get
    /// save_to`), journaled as `import` as Python does; [`Op::Import`] refuses it.
    ImportOver { from: PathBuf },
    Restore { from: PathBuf },
    /// `to_trash`: where the entry is moved so it can be brought back; None removes it.
    Delete { to_trash: Option<PathBuf>, trash_token: String },
}

impl Op {
    pub fn name(&self) -> &'static str {
        match self {
            Op::Write { .. } => "write",
            Op::Create { .. } => "create",
            Op::Rename { .. } => "rename",
            Op::Move { .. } => "move",
            Op::Copy { .. } => "copy",
            Op::Import { .. } | Op::ImportOver { .. } => "import",
            Op::Restore { .. } => "restore",
            Op::Delete { .. } => "delete",
        }
    }

    fn source(&self) -> Option<&str> {
        match self {
            Op::Rename { from } | Op::Move { from } | Op::Copy { from } => Some(from),
            _ => None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Change {
    pub op: Op,
    pub path: String,
    pub tool: String,
    pub ctx: Option<Ctx>,
    /// Who wrote it, as the journal keeps it; empty = taken from `ctx`.
    pub writer: Map<String, Value>,
}

/// One applied change, as the journal and the observers get it (`WriteRecord`).
#[derive(Clone, Debug)]
pub struct WriteRecord {
    pub op: String,
    pub path: String,
    pub from_path: String,
    pub before: String,
    pub after: String,
    pub before_hash: String,
    pub after_hash: String,
    pub existed_before: bool,
    pub tool: String,
    pub writer: Map<String, Value>,
    pub ctx: Option<Ctx>,
    pub ts: f64,
    pub lines_added: usize,
    pub lines_removed: usize,
    pub decision: Decision,
    pub project_root: PathBuf,
    pub abs_path: PathBuf,
    pub trash_token: String,
    /// ok | blocked | failed: anything but ok changed nothing.
    pub outcome: String,
    pub reason: String,
    /// An editor change's command, targets and how to undo it (`editor_record::payload`);
    /// null for a file.
    pub editor: Value,
}

impl WriteRecord {
    /// True/False when a lane applied, None when no lane governs this writer.
    pub fn in_lane(&self) -> Option<bool> {
        (!self.decision.policy.is_empty()).then(|| self.decision.in_lane())
    }
}

#[derive(Clone, Debug, Default)]
pub struct WriteResult {
    pub op: String,
    pub path: String,
    pub from_path: String,
    pub before_hash: String,
    pub after_hash: String,
    pub bytes_written: usize,
    pub lines_added: usize,
    pub lines_removed: usize,
    pub before_content: String,
    pub warning: String,
    pub changeset: Map<String, Value>,
    pub in_lane: Option<bool>,
    pub trash_token: String,
    pub abs_path: PathBuf,
    /// A path op on Verse files: "uefn" (Epic's VerseToolset did it) or "disk"; else "".
    pub via: String,
}

impl WriteResult {
    pub fn to_payload(&self) -> Value {
        let mut out = Map::new();
        out.insert("relative_path".into(), json!(self.path));
        out.insert("bytes_written".into(), json!(self.bytes_written));
        out.insert("lines_added".into(), json!(self.lines_added));
        out.insert("lines_removed".into(), json!(self.lines_removed));
        if !self.from_path.is_empty() {
            out.insert("from_path".into(), json!(self.from_path));
        }
        if !self.changeset.is_empty() {
            out.insert("changeset".into(), Value::Object(self.changeset.clone()));
        }
        if let Some(in_lane) = self.in_lane {
            out.insert("in_lane".into(), json!(in_lane));
        }
        if !self.warning.is_empty() {
            out.insert("warning".into(), json!(self.warning));
        }
        if !self.trash_token.is_empty() {
            out.insert("trash_token".into(), json!(self.trash_token));
        }
        Value::Object(out)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum WriteError {
    /// A policy refused it, before any disk change.
    Denied(Decision),
    /// `expected_hash` did not match the file on disk, before any disk change.
    Stale { path: String, expected: String, found: String },
    Refused(String),
}

impl std::fmt::Display for WriteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WriteError::Denied(decision) if decision.reason.is_empty() => f.write_str("Write denied by policy."),
            WriteError::Denied(decision) => f.write_str(&decision.reason),
            WriteError::Stale { path, expected, found } => {
                let or = |hash: &str| if hash.is_empty() { "no file".to_string() } else { hash.to_string() };
                write!(f, "{path} changed on disk since it was read (expected {}, found {}). Re-read the file and apply your change again.", or(expected), or(found))
            }
            WriteError::Refused(text) => f.write_str(text),
        }
    }
}

impl From<String> for WriteError {
    fn from(text: String) -> Self {
        WriteError::Refused(text)
    }
}

impl From<std::io::Error> for WriteError {
    fn from(err: std::io::Error) -> Self {
        WriteError::Refused(err.to_string())
    }
}

/// The change journal (R3.2). A failure never undoes a landed write.
pub trait Journal: Send + Sync {
    fn record(&self, record: &WriteRecord) -> Result<Map<String, Value>, String>;
    fn note_read(&self, _path: &str, _hash: &str, _project_root: &Path, _run_id: &str) {}
}

/// File history, editor sync, the file list: UI glue that never fails a write.
pub trait Observer: Send + Sync {
    fn on_write(&self, record: &WriteRecord, result: &WriteResult) -> Result<(), String>;
}

/// The pipeline for one open project.
#[derive(Clone, Default)]
pub struct Writer {
    /// The open project; empty when none is open (a full path still reaches its project).
    pub root: PathBuf,
    /// The person's other Ducky projects: a path in one is written and journaled there.
    pub other_roots: Vec<PathBuf>,
    pub policies: Vec<Arc<dyn Policy>>,
    pub observers: Vec<Arc<dyn Observer>>,
    pub journal: Option<Arc<dyn Journal>>,
    pub ignore: IgnorePolicy,
    /// What strict protection keeps out of an AI's reach ([`ignore::protected_roots`]).
    pub protected: Vec<PathBuf>,
    /// Where the OS sidecar locks live: `<app data>/locks`, the Python backend's folder.
    pub locks_dir: PathBuf,
    /// UEFN, for `.verse` moves and deletes on the island it has open; None is UEFN closed.
    pub editor: Option<Arc<dyn Editor>>,
    /// The app whose Verse workflow server builds after a revert; None builds nothing.
    pub app: Option<Arc<crate::api::Api>>,
}

/// How the refusal of a full path outside every folder the caller may use begins.
pub const OUTSIDE: &str = "Path is outside allowed workspace folders: ";

/// That refusal (`resolve_workspace_path`): the path as it was asked for, why it stays out
/// and the folders the file tools do reach ([`Writer::reach`]).
pub fn outside_refusal(asked: &str, why: &str, reach: &str) -> String {
    format!("{OUTSIDE}{}. {why} Ducky's file tools reach: {reach}. Do not retry this path in any spelling.", pyrepr(asked))
}

/// Apply one change. Blocking work runs off the async workers.
pub async fn apply(writer: Arc<Writer>, change: Change) -> Result<WriteResult, WriteError> {
    crate::bridge::stuck_watch::blocking(move || writer.apply_now(change)).await.map_err(|stopped| WriteError::Refused(stopped.to_string()))?
}

fn now() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

impl Writer {
    pub fn for_root(root: &Path) -> Self {
        Writer { root: real_path(root), locks_dir: crate::app_data_dir().join("locks"), protected: ignore::protected_roots(), ..Writer::default() }
    }

    /// (canonical project-relative path, full path, project root): the resolve stage.
    pub fn resolve(&self, rel_in: &str) -> Result<(String, PathBuf, PathBuf), String> {
        let full_posix = posix_full_path(rel_in);
        let mut rel = if full_posix.is_empty() { normalize_rel(rel_in) } else { full_posix };
        if rel.is_empty() {
            return Err("Path must not be empty.".into());
        }
        let root = self.root.clone();
        let content = is_content_root(&root);
        if content && rel.to_lowercase().starts_with("content/") {
            rel = rel[8..].to_string();
        }
        // UEFN submits everything in Content: Ducky's own notes go beside it.
        if content && (rel == ".ducky" || rel.starts_with(".ducky/")) {
            rel = island_root(&root).join(&rel).to_string_lossy().into_owned();
        }
        let full = self.locate(&rel)?;
        let root = self.owning_root(&full, &root);
        require_inside_project(&full, &root)?;
        let canonical = rel_from_root(&full, &root).filter(|rel| rel != ".").ok_or_else(|| format!("Path is outside the active project: '{rel_in}'"))?;
        Ok((canonical, full, root))
    }

    /// The folders this writer reaches, named for a refusal: a model told only "outside"
    /// retries the same path for turns.
    pub fn reach(&self) -> String {
        let mut allowed: Vec<String> = Vec::new();
        for root in [&self.root].into_iter().chain(&self.other_roots).filter(|r| !r.as_os_str().is_empty()) {
            let shown = root.to_string_lossy().into_owned();
            if !allowed.contains(&shown) {
                allowed.push(shown);
            }
        }
        let mut named = allowed.iter().take(12).cloned().collect::<Vec<_>>().join("; ");
        if allowed.len() > 12 {
            named.push_str(&format!("; and {} more projects", allowed.len() - 12));
        }
        named
    }

    /// `bridge.client.resolve_workspace_path`: the full path, confined to the open project
    /// (a relative path) or to a folder the caller may use (a full one: the person's
    /// projects, the chat's sandbox and the folders lent to it), and never a file the AI
    /// ignore rules name, whoever writes. A full path outside them is refused here; an
    /// agent's file tool asks the person to lend that folder before it gets this far
    /// (`tools::core::lend`).
    fn locate(&self, rel: &str) -> Result<PathBuf, String> {
        let p = rel.trim();
        let absolute = !p.is_empty() && (Path::new(p).is_absolute() || (p.len() > 2 && p.as_bytes()[1] == b':'));
        if self.root.as_os_str().is_empty() && !absolute {
            return Err("No project is selected, so a relative path has nowhere to go. Pass a full path (ducky_list_projects gives every project's folder).".into());
        }
        if p.is_empty() {
            return Err("Path must not be empty.".into());
        }
        let lexical = if Path::new(p).is_absolute() { PathBuf::from(p) } else { self.root.join(p) };
        self.ignore.require(&lexical)?;
        let under = |full: &Path, root: &Path| !root.as_os_str().is_empty() && rel_from_root(full, root).is_some();
        let full = if absolute {
            let full = real_path(Path::new(p));
            let island = island_root(&self.root);
            if !under(&full, &self.root) && !under(&full, &island) && !self.other_roots.iter().any(|other| under(&full, other)) {
                return Err(outside_refusal(rel, "The person did not lend this folder.", &self.reach()));
            }
            full
        } else {
            let full = real_path(&self.root.join(p));
            if !under(&full, &self.root) {
                return Err(format!("Path escapes workspace root: {}", pyrepr(rel)));
            }
            // "Content/Verse" when the root IS …\Content: unless that doubled folder exists,
            // the prefix is the root itself.
            let root_name = self.root.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
            let normalized = p.replace('\\', "/");
            match normalized.split_once('/') {
                Some((first, rest)) if !rest.is_empty() && first.to_lowercase() == root_name && !self.root.join(first).is_dir() => {
                    let alt = real_path(&self.root.join(rest));
                    if under(&alt, &self.root) { alt } else { full }
                }
                _ => full,
            }
        };
        self.ignore.require(&full)?;
        Ok(full)
    }

    /// The innermost Ducky project holding `full`: the open one, the island beside its
    /// Content, or another of the person's projects (ties keep the earlier one).
    fn owning_root(&self, full: &Path, active: &Path) -> PathBuf {
        let island = if active.as_os_str().is_empty() { PathBuf::new() } else { island_root(active) };
        let mut best: Option<(&Path, usize)> = None;
        for candidate in [active, island.as_path()].into_iter().chain(self.other_roots.iter().map(PathBuf::as_path)) {
            if candidate.as_os_str().is_empty() || rel_from_root(full, candidate).is_none() {
                continue;
            }
            let size = real_path(candidate).as_os_str().len();
            if best.is_none_or(|(_, longest)| size > longest) {
                best = Some((candidate, size));
            }
        }
        best.map_or_else(|| active.to_path_buf(), |(root, _)| root.to_path_buf())
    }

    fn other_project(&self, root: &Path) -> String {
        if !self.root.as_os_str().is_empty() && normcase(&root.to_string_lossy()) == normcase(&self.root.to_string_lossy()) {
            String::new()
        } else {
            root.to_string_lossy().into_owned()
        }
    }

    /// Tell the journal which text this run saw (conflict detection). Never fails.
    pub fn note_read(&self, rel: &str, content: &str, ctx: Option<&Ctx>) {
        let Some(ctx) = ctx.filter(|ctx| !ctx.run_id.is_empty()) else { return };
        if let (Some(journal), Ok((canonical, _, root))) = (&self.journal, self.resolve(rel)) {
            journal.note_read(&canonical, &content_hash(content), &root, &ctx.run_id);
        }
    }

    /// `verse_cleanup.prune_empty_parents`: the empty folders a reverted creation left,
    /// up to `Content/` (or the island), never `Content/Verse` or `Content/Python`.
    #[allow(clippy::disallowed_methods)]
    pub(super) fn prune_empty_parents(full: &Path, root: &Path) {
        let island = real_path(&island_root(root));
        let content = real_path(&island.join("Content"));
        let stop = if content.is_dir() { content } else { island.clone() };
        let mut parent = real_path(full).parent().map(Path::to_path_buf);
        while let Some(dir) = parent {
            let here = real_path(&dir);
            if here == stop || here == island {
                break;
            }
            let kept = here.file_name().is_some_and(|name| ["verse", "python"].contains(&name.to_string_lossy().to_lowercase().as_str()));
            if here.parent() == Some(stop.as_path()) && kept {
                break;
            }
            if !fs::read_dir(&dir).is_ok_and(|mut entries| entries.next().is_none()) || fs::remove_dir(&dir).is_err() {
                break;
            }
            parent = dir.parent().map(Path::to_path_buf);
        }
    }

    /// Check every path before a composite operation. Reserves nothing.
    pub fn preflight(&self, op: &str, paths: &[String], tool: &str, ctx: Option<Ctx>) -> Result<Decision, WriteError> {
        let resolved = paths.iter().map(|p| self.resolve(p)).collect::<Result<Vec<_>, _>>()?;
        let Some((_, _, root)) = resolved.first() else { return Err(WriteError::Refused("At least one path is required.".into())) };
        if resolved.iter().any(|(_, _, other)| normcase(&other.to_string_lossy()) != normcase(&root.to_string_lossy())) {
            return Err(WriteError::Refused("One operation stays inside one project.".into()));
        }
        let request = Request { op: op.into(), paths: resolved.iter().map(|(c, _, _)| c.clone()).collect(), tool: tool.into(), ctx, other_project: self.other_project(root) };
        self.decide(&request)
    }

    fn decide(&self, request: &Request) -> Result<Decision, WriteError> {
        let decision = evaluate(&self.policies, request);
        if decision.allow { Ok(decision) } else { Err(WriteError::Denied(decision)) }
    }

    /// "Ask before changes" for a coding agent changing files through Ducky's tools: it waits
    /// for the person's OK on a card in its chat, before the file lock so nothing else waits
    /// on the person. Ducky's own agent asks before it calls the tool, so never twice here.
    fn ask_first(request: &Request, full_paths: &[&Path]) -> Result<(), WriteError> {
        let Some(ctx) = request.ctx.as_ref().filter(|ctx| ctx.is_agent() && !ctx.conv_id.is_empty()) else { return Ok(()) };
        if full_paths.iter().all(|p| is_sandbox_path(p, &ctx.conv_id)) {
            return Ok(());
        }
        let agent = if ctx.coding_agent.trim().is_empty() { "ducky".to_string() } else { ctx.coding_agent.trim().to_lowercase() };
        if agent == "ducky" || !ctx.ask_before_changes {
            return Ok(());
        }
        let paths: Vec<String> = full_paths.iter().map(|p| p.to_string_lossy().into_owned()).collect();
        if crate::tools::panel::ask::approve_agent_change(&ctx.conv_id, &request.op, &paths) {
            return Ok(());
        }
        let decision = Decision { allow: false, reason: NOT_APPROVED.into(), policy: "ask_before_changes".into(), ..Decision::allow() };
        Err(WriteError::Denied(decision))
    }

    fn writer_meta(change: &Change) -> Map<String, Value> {
        if !change.writer.is_empty() {
            return change.writer.clone();
        }
        let ctx = change.ctx.clone().unwrap_or_else(Ctx::user);
        let mut meta = Map::new();
        meta.insert("source".into(), json!(if ctx.source.is_empty() { SOURCE_USER } else { &ctx.source }));
        meta.insert("tool".into(), json!(change.tool));
        for (key, value) in [("conv_id", &ctx.conv_id), ("run_id", &ctx.run_id), ("coding_agent", &ctx.coding_agent)] {
            if !value.is_empty() {
                meta.insert(key.into(), json!(value));
            }
        }
        meta
    }

    /// [`apply`] on this thread: for blocking callers (a revert) already off the async workers.
    #[allow(clippy::disallowed_methods)] // only ever off the async workers
    pub(super) fn apply_now(&self, change: Change) -> Result<WriteResult, WriteError> {
        let ai = change.tool.starts_with("workspace_") || change.ctx.as_ref().is_some_and(Ctx::is_agent);
        let (canonical, full, root) = self.resolve(&change.path)?;
        let source = change.op.source().map(|from| self.resolve(from)).transpose()?;
        if let Some((_, _, src_root)) = &source {
            if normcase(&src_root.to_string_lossy()) != normcase(&root.to_string_lossy()) {
                return Err(WriteError::Refused("Moving or copying between projects is not supported: both paths must be in one project.".into()));
            }
        }
        let mutated_source = matches!(change.op, Op::Rename { .. } | Op::Move { .. });
        let paths = match (&source, mutated_source) {
            (Some((src, _, _)), true) => vec![src.clone(), canonical.clone()],
            _ => vec![canonical.clone()],
        };
        let request = Request { op: change.op.name().into(), paths, tool: change.tool.clone(), ctx: change.ctx.clone(), other_project: self.other_project(&root) };
        let mut lock_paths: Vec<&Path> = source.iter().map(|(_, src_full, _)| src_full.as_path()).collect();
        lock_paths.push(&full);
        Self::ask_first(&request, &lock_paths)?;
        let _held = self.lock_many(&lock_paths)?;
        if ai {
            let lexical = |rel: &str| root.join(if posix_full_path(rel).is_empty() { normalize_rel(rel) } else { rel.to_string() });
            ignore::require_ai_mutation(&self.ignore, &self.protected, &lexical(&change.path))?;
            ignore::require_ai_mutation(&self.ignore, &self.protected, &full)?;
            if let (Some((_, src_full, _)), Some(from)) = (&source, change.op.source()) {
                ignore::require_ai_mutation(&self.ignore, &self.protected, &lexical(from))?;
                ignore::require_ai_path_operation(&self.ignore, &self.protected, src_full, Some(&full))?;
            } else if !matches!(change.op, Op::Write { .. } | Op::Create { .. }) {
                ignore::require_ai_path_operation(&self.ignore, &self.protected, &full, None)?;
            }
            // Stricter than Python: what an import brings in is read, so it is checked too.
            if let Op::Import { from } | Op::ImportOver { from } = &change.op {
                self.ignore.require(from)?;
            }
        }
        let decision = self.decide(&request)?;
        let writer = Self::writer_meta(&change);
        let record = |op: &str, before: String, existed: bool| WriteRecord {
            op: op.into(),
            path: canonical.clone(),
            from_path: String::new(),
            before_hash: if existed { content_hash(&before) } else { String::new() },
            before,
            after: String::new(),
            after_hash: String::new(),
            existed_before: existed,
            tool: change.tool.clone(),
            writer: writer.clone(),
            ctx: change.ctx.clone(),
            ts: now(),
            lines_added: 0,
            lines_removed: 0,
            decision: decision.clone(),
            project_root: root.clone(),
            abs_path: full.clone(),
            trash_token: String::new(),
            outcome: "ok".into(),
            reason: String::new(),
            editor: Value::Null,
        };
        match &change.op {
            Op::Write { content, .. } | Op::Create { content } => {
                let (before, existed) = read_text(&full);
                if matches!(change.op, Op::Create { .. }) && existed {
                    return Err(WriteError::Refused(format!("Already exists: {canonical}")));
                }
                // Over the cap the old text is never read: its hash is never the empty file's, so
                // an undo answers "too large" instead of writing "" over it (`journal` revert).
                let over_cap = existed && full.metadata().is_ok_and(|m| m.len() > TEXT_READ_MAX_BYTES);
                // Bytes that are not UTF-8 read as U+FFFD: that text is no restore point either.
                let not_text = existed && !over_cap && fs::read(&full).is_ok_and(|bytes| std::str::from_utf8(&bytes).is_err());
                let editing = matches!(change.op, Op::Write { expected_hash: Some(_), .. });
                if over_cap && editing {
                    return Err(WriteError::Refused(format!("{canonical} is over {} MB: too large to edit here. Write the whole file, or use your shell.", TEXT_READ_MAX_BYTES >> 20)));
                }
                if not_text && editing {
                    return Err(WriteError::Refused(format!("{canonical} is not UTF-8 text: an edit here would change its other bytes. Write the whole file, or use your shell.")));
                }
                let before_hash = if over_cap || not_text { over_cap_hash(&full) } else if existed { content_hash(&before) } else { String::new() };
                let before = if not_text { String::new() } else { before };
                if let Op::Write { expected_hash: Some(expected), .. } = &change.op {
                    if *expected != before_hash {
                        return Err(WriteError::Stale { path: canonical.clone(), expected: expected.clone(), found: before_hash });
                    }
                }
                let (added, removed) = line_delta(&before, content);
                self.atomic_write(&full, content, ai)?;
                if change.tool == "panel_save" {
                    // The follow-code diff baseline (`io.write_file`): the person's own save.
                    let key = rel_from_root(&full, &island_root(&root)).unwrap_or_else(|| canonical.clone());
                    crate::verse_editor::agent_sync::seed_cache(&key, content);
                }
                let rec = WriteRecord {
                    after: content.clone(),
                    after_hash: content_hash(content),
                    before_hash: before_hash.clone(),
                    lines_added: added,
                    lines_removed: removed,
                    ..record(change.op.name(), before.clone(), existed)
                };
                let mut result = WriteResult {
                    op: rec.op.clone(),
                    path: canonical.clone(),
                    before_hash: rec.before_hash.clone(),
                    after_hash: rec.after_hash.clone(),
                    bytes_written: content.len(),
                    lines_added: added,
                    lines_removed: removed,
                    before_content: before,
                    in_lane: rec.in_lane(),
                    abs_path: full.clone(),
                    ..WriteResult::default()
                };
                self.journal_and_notify(&rec, &mut result);
                Ok(result)
            }
            op => {
                let existed = full.symlink_metadata().is_ok();
                let before = if matches!(op, Op::Delete { .. }) && full.is_file() { read_text(&full).0 } else { String::new() };
                let mut via = "";
                let mut rec = record(op.name(), before.clone(), !before.is_empty());
                rec.existed_before = existed;
                rec.from_path = source.as_ref().map(|(src, _, _)| src.clone()).unwrap_or_default();
                rec.lines_removed = splitlines(&before).len();
                if matches!(op, Op::Delete { .. }) && !existed {
                    (rec.outcome, rec.reason) = ("failed".into(), "nothing on disk".into());
                } else {
                    (rec.trash_token, via) = self.move_entries(op, source.as_ref().map(|(_, src_full, _)| src_full.as_path()), &full, &root)?;
                }
                let mut result = WriteResult {
                    op: rec.op.clone(),
                    path: rec.path.clone(),
                    from_path: rec.from_path.clone(),
                    before_hash: rec.before_hash.clone(),
                    lines_removed: rec.lines_removed,
                    before_content: before,
                    in_lane: rec.in_lane(),
                    trash_token: rec.trash_token.clone(),
                    abs_path: full.clone(),
                    via: via.into(),
                    ..WriteResult::default()
                };
                self.journal_and_notify(&rec, &mut result);
                Ok(result)
            }
        }
    }

    /// The filesystem step of a rename, move, copy, import, restore or delete. Answers
    /// the trash token of a delete and how Verse files went (`via`).
    #[allow(clippy::disallowed_methods)]
    fn move_entries(&self, op: &Op, source: Option<&Path>, full: &Path, root: &Path) -> Result<(String, &'static str), WriteError> {
        let by_files = |from: &Path, to: &Path| editor::move_entry(from, to, move_across, |dir: &Path| fs::create_dir_all(dir), |dir: &Path| fs::remove_dir_all(dir));
        let uefn = self.editor.as_deref();
        let fresh = |to: &Path| -> Result<(), WriteError> {
            if to.symlink_metadata().is_ok() {
                return Err(WriteError::Refused(format!("Already exists: {}", to.display())));
            }
            if let Some(parent) = to.parent() {
                fs::create_dir_all(parent)?;
            }
            Ok(())
        };
        match op {
            Op::Rename { .. } | Op::Move { .. } => {
                let from = source.unwrap_or(full);
                fresh(full)?;
                if !editor::holds_verse(from) {
                    fs::rename(from, full)?;
                } else {
                    // UEFN stopping partway (both paths there) is an error, never moved over.
                    if let Some(ed) = uefn {
                        if editor::move_verse(ed, root, from, full)? {
                            return Ok((String::new(), "uefn"));
                        }
                    }
                    by_files(from, full)?;
                    return Ok((String::new(), "disk"));
                }
            }
            Op::Copy { .. } => {
                fresh(full)?;
                copy_tree(source.unwrap_or(full), full)?;
            }
            Op::Import { from } => {
                fresh(full)?;
                Self::copy_in(from, full)?;
            }
            Op::ImportOver { from } => {
                if full.is_dir() || from.is_dir() {
                    return Err(WriteError::Refused(format!("Only a file can be saved over a file: {}", full.display())));
                }
                if let Some(parent) = full.parent() {
                    fs::create_dir_all(parent)?;
                }
                Self::replace_with(from, full)?;
            }
            Op::Restore { from } => {
                fresh(full)?;
                by_files(from, full)?;
            }
            Op::Delete { to_trash: Some(trash), trash_token } => {
                fresh(trash)?;
                // Stopped before anything moved: the token's folder goes too, the entry stays as it was.
                let untouched = |err: std::io::Error| -> WriteError {
                    if let Some(slot) = trash.parent() {
                        let _ = fs::remove_dir(slot);
                    }
                    err.into()
                };
                if !editor::holds_verse(full) {
                    move_across(full, trash).map_err(untouched)?;
                    return Ok((trash_token.clone(), ""));
                }
                let package = uefn.map(|ed| editor::delete_package(ed, root, full)).unwrap_or_default();
                let Some(ed) = uefn.filter(|_| !package.is_empty()) else {
                    // File by file: a file in use halfway would leave the folder half deleted.
                    if let Some(busy) = held_open(full, PROBE_LIMIT) {
                        return Err(untouched(in_use(full, &busy)));
                    }
                    by_files(full, trash)?;
                    return Ok((trash_token.clone(), "disk"));
                };
                copy_tree(full, trash)?; // the undo copy; UEFN deletes the original
                if editor::delete(ed, &package, root, full) {
                    return Ok((trash_token.clone(), "uefn"));
                }
                if full.is_dir() { fs::remove_dir_all(full)? } else { fs::remove_file(full)? }
                return Ok((trash_token.clone(), "disk"));
            }
            Op::Delete { to_trash: None, .. } => {
                if full.is_dir() && !full.symlink_metadata()?.file_type().is_symlink() {
                    fs::remove_dir_all(full)?;
                } else {
                    fs::remove_file(full)?;
                }
            }
            Op::Write { .. } | Op::Create { .. } => {}
        }
        Ok((String::new(), ""))
    }

    /// [`copy_tree`] of files from outside: each shows up under its name only when it is whole.
    /// UEFN watches its Content folder and would import half a model.
    #[allow(clippy::disallowed_methods)]
    fn copy_in(from: &Path, to: &Path) -> Result<(), WriteError> {
        if !from.is_dir() {
            return Self::replace_with(from, to);
        }
        fs::create_dir_all(to)?;
        for entry in fs::read_dir(from)? {
            let entry = entry?;
            if !entry.file_type()?.is_symlink() {
                Self::copy_in(&entry.path(), &to.join(entry.file_name()))?;
            }
        }
        Ok(())
    }

    /// `from`'s bytes copied to a temp file beside `full`, then renamed over it.
    #[allow(clippy::disallowed_methods)]
    fn replace_with(from: &Path, full: &Path) -> Result<(), WriteError> {
        let parent = full.parent().unwrap_or(Path::new(""));
        // Cut short: a name near the limit still leaves room for the rest of the temp name.
        let name: String = full.file_name().map(|n| n.to_string_lossy().chars().take(40).collect()).unwrap_or_default();
        let tmp = parent.join(format!(".{name}.{}.tmp", crate::api::uuid4().replace('-', "")));
        let replaced = fs::copy(from, &tmp).and_then(|_| {
            let deadline = Instant::now() + Duration::from_secs(1);
            loop {
                match fs::rename(&tmp, full) {
                    Ok(()) => return Ok(()),
                    Err(err) if cfg!(windows) && matches!(err.raw_os_error(), Some(5 | 32 | 33)) && Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
                    Err(err) => return Err(err),
                }
            }
        });
        replaced.map_err(|err| {
            let _ = fs::remove_file(&tmp);
            Self::denied_hint(err, full, super::access::blocks)
        })
    }

    /// Temp file beside the target, then a rename over it.
    #[allow(clippy::disallowed_methods)]
    fn atomic_write(&self, full: &Path, content: &str, ai: bool) -> Result<(), WriteError> {
        use std::io::Write;
        let parent = full.parent().unwrap_or(Path::new(""));
        let name = full.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let tmp = parent.join(format!(".{name}.{}.tmp", crate::api::uuid4().replace('-', "")));
        if ai {
            ignore::require_ai_mutation(&self.ignore, &self.protected, &tmp)?;
        }
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        // A new file gets 0o666 less the umask, as any editor's would.
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o666);
        let written = (|| -> std::io::Result<()> {
            let mut file = options.open(&tmp)?;
            file.write_all(content.as_bytes())?;
            file.flush()?;
            drop(file);
            // An edited file keeps its mode: a script stays executable, a shared file stays shared.
            #[cfg(unix)]
            if let Ok(meta) = fs::metadata(full) {
                fs::set_permissions(&tmp, meta.permissions())?;
            }
            // Windows scanners can briefly deny the replace: retry for up to a second,
            // still holding the locks, so the bytes checked are the bytes replaced.
            let deadline = Instant::now() + Duration::from_secs(1);
            loop {
                match fs::rename(&tmp, full) {
                    Ok(()) => return Ok(()),
                    Err(err) if cfg!(windows) && matches!(err.raw_os_error(), Some(5 | 32 | 33)) && Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
                    Err(err) => return Err(err),
                }
            }
        })();
        match written {
            Ok(()) => Ok(()),
            Err(err) => {
                let _ = fs::remove_file(&tmp);
                Err(Self::denied_hint(err, full, super::access::blocks))
            }
        }
    }

    /// Windows Controlled folder access answers a bare "Access is denied": say what it was.
    fn denied_hint(err: std::io::Error, full: &Path, blocks: impl Fn(u64) -> Vec<(String, String, String)>) -> WriteError {
        let hint = if err.kind() == std::io::ErrorKind::PermissionDenied { super::access::refusal_hint(full, blocks) } else { "" };
        if hint.is_empty() {
            return err.into();
        }
        WriteError::Refused(format!("Access is denied: {}. {hint}", full.display()))
    }

    /// A dragged-in file outside every project, saved in place: atomic, not journaled.
    pub(super) fn write_outside(&self, full: &Path, content: &str) -> Result<(), WriteError> {
        self.atomic_write(full, content, false)
    }

    /// Ducky's own scratch (the undo trash), removed whole; a failure leaves it.
    #[allow(clippy::disallowed_methods)]
    pub(super) fn remove_scratch(dir: &Path) {
        let _ = fs::remove_dir_all(dir);
    }

    /// A scratch folder that holds nothing any more, removed; one with entries stays.
    #[allow(clippy::disallowed_methods)]
    pub(super) fn remove_empty_scratch(dir: &Path) {
        let _ = fs::remove_dir(dir);
    }

    /// `preferred` made when it can be (the undo trash on a folder's own drive), else `fallback`.
    #[allow(clippy::disallowed_methods)]
    pub(super) fn scratch_dir_or(preferred: &Path, fallback: PathBuf) -> PathBuf {
        if fs::create_dir_all(preferred).is_ok() { preferred.to_path_buf() } else { fallback }
    }

    /// Ducky's own folder at the top of a person's drive, out of sight in Explorer.
    #[cfg_attr(not(windows), allow(unused_variables))]
    pub(super) fn hide_scratch(dir: &Path) {
        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStrExt;
            use windows_sys::Win32::Storage::FileSystem::{SetFileAttributesW, FILE_ATTRIBUTE_HIDDEN};
            let name: Vec<u16> = dir.as_os_str().encode_wide().chain(Some(0)).collect();
            // SAFETY: a NUL-ended path; a folder that is not there answers false.
            unsafe { SetFileAttributesW(name.as_ptr(), FILE_ATTRIBUTE_HIDDEN) };
        }
    }

    fn journal_and_notify(&self, record: &WriteRecord, result: &mut WriteResult) {
        let target = if record.abs_path.as_os_str().is_empty() { &record.project_root } else { &record.abs_path };
        if is_sandbox_path(target, "") {
            return; // sandbox scratch is not a project change
        }
        if let Some(journal) = &self.journal {
            match journal.record(record) {
                Ok(mut info) => {
                    let warning = info.remove("warning").and_then(|w| w.as_str().map(str::to_string)).unwrap_or_default();
                    result.changeset = info;
                    if !warning.is_empty() {
                        result.warning = warning;
                    }
                }
                Err(err) => {
                    eprintln!("workspace journal failed for {}: {err}", record.path);
                    result.warning = if result.warning.is_empty() { JOURNAL_UNAVAILABLE.into() } else { format!("{} {JOURNAL_UNAVAILABLE}", result.warning) };
                }
            }
        }
        for observer in &self.observers {
            if let Err(err) = observer.on_write(record, result) {
                eprintln!("workspace observer failed for {}: {err}", record.path);
            }
        }
    }

    /// Thread and OS locks on every path, in one order so two writers never deadlock.
    fn lock_many(&self, paths: &[&Path]) -> Result<Vec<Held>, WriteError> {
        let mut keys: Vec<String> = paths.iter().map(|p| normcase(&real_path(p).to_string_lossy())).collect();
        keys.sort();
        keys.dedup();
        let mut held = Vec::new();
        for key in keys {
            held.push(Held::take(key, &self.locks_dir)?);
        }
        Ok(held)
    }
}

static TAKEN: LazyLock<(Mutex<HashSet<String>>, Condvar)> = LazyLock::new(Default::default);

/// How long a change waits for another change to the same path, thread lock and OS lock together.
const LOCK_WAIT: Duration = Duration::from_secs(60);

/// One path's thread lock and its sidecar's OS lock (`process_file_lock`): the sidecar
/// is named by the path's SHA-256, as Python names it, so both backends exclude each
/// other. Sidecars stay on disk; dropping the handle frees the OS lock.
struct Held {
    key: String,
    _file: fs::File,
}

impl Held {
    fn take(key: String, locks_dir: &Path) -> Result<Held, WriteError> {
        Self::take_within(key, locks_dir, LOCK_WAIT)
    }

    /// A change still holding the path after `limit` refuses this one, never a wait without end.
    #[allow(clippy::disallowed_methods)]
    fn take_within(key: String, locks_dir: &Path, limit: Duration) -> Result<Held, WriteError> {
        let timed_out = |key: &str| WriteError::Refused(format!("Write refused: timed out waiting for file lock: {key}"));
        let deadline = Instant::now() + limit;
        let (taken, freed) = &*TAKEN;
        let mut set = taken.lock().unwrap_or_else(|e| e.into_inner());
        while set.contains(&key) {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(timed_out(&key));
            }
            set = freed.wait_timeout(set, left).unwrap_or_else(|e| e.into_inner()).0;
        }
        set.insert(key.clone());
        drop(set);
        let release = |key: &str| {
            taken.lock().unwrap_or_else(|e| e.into_inner()).remove(key);
            freed.notify_all();
        };
        let opened = (|| -> Result<fs::File, WriteError> {
            fs::create_dir_all(locks_dir)?;
            let name: String = Sha256::digest(key.as_bytes()).iter().map(|b| format!("{b:02x}")).collect();
            let file = fs::OpenOptions::new().read(true).append(true).create(true).open(locks_dir.join(format!("{name}.lock")))?;
            loop {
                match file.try_lock() {
                    Ok(()) => return Ok(file),
                    Err(fs::TryLockError::WouldBlock) if Instant::now() >= deadline => return Err(timed_out(&key)),
                    Err(fs::TryLockError::WouldBlock) => std::thread::sleep(Duration::from_millis(10)),
                    Err(fs::TryLockError::Error(err)) => return Err(WriteError::Refused(format!("Cannot acquire write lock for {key}: {err}"))),
                }
            }
        })();
        match opened {
            Ok(file) => Ok(Held { key, _file: file }),
            Err(err) => {
                release(&key);
                Err(err)
            }
        }
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        let (taken, freed) = &*TAKEN;
        taken.lock().unwrap_or_else(|e| e.into_inner()).remove(&self.key);
        freed.notify_all();
    }
}

/// The `before_hash` of a file over [`TEXT_READ_MAX_BYTES`] or not UTF-8: never
/// `content_hash("")`, so the journal knows its text was not kept (`writer.py` `_over_cap_hash`).
pub fn over_cap_hash(full: &Path) -> String {
    content_hash(&format!("\0over the text cap: {} bytes", full.metadata().map_or(0, |m| m.len())))
}

/// The old text as Python's text mode reads it: invalid bytes replaced, line ends `\n`.
/// A file over the cap reads as "" (it exists, but no restore point is kept).
#[allow(clippy::disallowed_methods)]
fn read_text(full: &Path) -> (String, bool) {
    if !full.is_file() {
        return (String::new(), false);
    }
    match full.metadata() {
        Ok(meta) if meta.len() <= TEXT_READ_MAX_BYTES => {}
        _ => return (String::new(), true),
    }
    let bytes = fs::read(full).unwrap_or_default();
    (String::from_utf8_lossy(&bytes).replace("\r\n", "\n").replace('\r', "\n"), true)
}

#[allow(clippy::disallowed_methods)]
fn copy_tree(from: &Path, to: &Path) -> std::io::Result<()> {
    if !from.is_dir() {
        fs::copy(from, to)?;
        return Ok(());
    }
    fs::create_dir_all(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        if entry.file_type()?.is_symlink() {
            continue; // never follow a link out of the folder
        }
        copy_tree(&entry.path(), &to.join(entry.file_name()))?;
    }
    Ok(())
}

/// How long a failed move looks for the file another program holds open.
const PROBE_LIMIT: Duration = Duration::from_millis(1500);

/// A rename, or a copy and delete when the two are on different disks. A file in use
/// stops it before anything changes and is named: a copy would end in a delete that
/// stops halfway on it.
#[allow(clippy::disallowed_methods)]
fn move_across(from: &Path, to: &Path) -> std::io::Result<()> {
    let Err(err) = fs::rename(from, to) else { return Ok(()) };
    if let Some(busy) = held_open(from, PROBE_LIMIT) {
        return Err(in_use(from, &busy));
    }
    if !crosses_devices(&err) {
        return Err(err);
    }
    copy_tree(from, to)?;
    if from.is_dir() { fs::remove_dir_all(from) } else { fs::remove_file(from) }
}

fn crosses_devices(err: &std::io::Error) -> bool {
    #[cfg(windows)]
    const NOT_SAME_DEVICE: i32 = 17; // ERROR_NOT_SAME_DEVICE
    #[cfg(not(windows))]
    const NOT_SAME_DEVICE: i32 = 18; // EXDEV
    err.raw_os_error() == Some(NOT_SAME_DEVICE)
}

fn in_use(entry: &Path, busy: &Path) -> std::io::Error {
    let name = entry.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    std::io::Error::other(format!("{} is in use by another program, so {name} was left as it was. Close it and try again.", busy.display()))
}

/// The first file or folder under `entry` another program holds open, looked for until
/// `limit`. Links are not followed.
#[cfg(windows)]
#[allow(clippy::disallowed_methods)]
fn held_open(entry: &Path, limit: Duration) -> Option<PathBuf> {
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    const SHARING_VIOLATION: i32 = 32;
    const LOCK_VIOLATION: i32 = 33;
    const BACKUP_SEMANTICS: u32 = 0x0200_0000; // a folder opens only with it
    const REPARSE_POINT: u32 = 0x400;
    let deadline = Instant::now() + limit;
    let mut todo = vec![entry.to_path_buf()];
    while let Some(path) = todo.pop() {
        if Instant::now() >= deadline {
            return None;
        }
        let Ok(meta) = path.symlink_metadata() else { continue };
        if meta.file_type().is_symlink() || meta.file_attributes() & REPARSE_POINT != 0 {
            continue;
        }
        // Opened sharing nothing: any other handle that reads or writes it refuses this one.
        let flags = if meta.is_dir() { BACKUP_SEMANTICS } else { 0 };
        if let Err(err) = fs::OpenOptions::new().read(true).share_mode(0).custom_flags(flags).open(&path) {
            if matches!(err.raw_os_error(), Some(SHARING_VIOLATION | LOCK_VIOLATION)) {
                return Some(path);
            }
        }
        if meta.is_dir() {
            todo.extend(fs::read_dir(&path).into_iter().flatten().flatten().map(|child| child.path()));
        }
    }
    None
}

/// ponytail: elsewhere an open file never stops a rename.
#[cfg(not(windows))]
fn held_open(_entry: &Path, _limit: Duration) -> Option<PathBuf> {
    None
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;
    use crate::files::lanes::{Env, LanePolicy, MODE_ENFORCE};
    use crate::files::paths::WRITE_OUTSIDE_PROJECT_FORBIDDEN;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn project(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("ducky-writer-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("Content/Verse")).unwrap();
        real_path(&root)
    }

    fn writer(root: &Path) -> Writer {
        Writer { locks_dir: root.with_extension("locks"), ..Writer::for_root(root) }
    }

    fn write(path: &str, content: &str) -> Change {
        Change { op: Op::Write { content: content.into(), expected_hash: None }, path: path.into(), tool: String::new(), ctx: None, writer: Map::new() }
    }

    #[cfg(unix)]
    #[test]
    fn an_edited_file_keeps_its_mode() {
        use std::os::unix::fs::PermissionsExt;
        let root = project("mode");
        let script = root.join("Content/build.sh");
        fs::write(&script, "echo one\n").unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        writer(&root).apply_now(write("Content/build.sh", "echo two\n")).unwrap();
        assert_eq!(fs::metadata(&script).unwrap().permissions().mode() & 0o777, 0o755);
        let _ = fs::remove_dir_all(&root);
    }

    #[derive(Default)]
    struct Recording(Mutex<Vec<WriteRecord>>, bool);

    impl Journal for Recording {
        fn record(&self, record: &WriteRecord) -> Result<Map<String, Value>, String> {
            if self.1 {
                return Err("disk full".into());
            }
            self.0.lock().unwrap().push(record.clone());
            Ok(json!({"run_id": "r1", "warning": "conflict"}).as_object().unwrap().clone())
        }
    }

    #[test]
    fn a_write_outside_the_project_is_refused_with_pythons_message() {
        let root = project("outside");
        let err = writer(&root).apply_now(write("../outside.txt", "x")).unwrap_err();
        assert_eq!(err.to_string(), "Path escapes workspace root: '../outside.txt'");
        let elsewhere = root.parent().unwrap().join("elsewhere.txt").to_string_lossy().into_owned();
        let err = writer(&root).apply_now(write(&elsewhere, "x")).unwrap_err().to_string();
        assert!(err.starts_with("Path is outside allowed workspace folders: "), "{err}");
        let none = Writer { root: PathBuf::new(), ..writer(&root) };
        assert!(none.apply_now(write("a.verse", "x")).unwrap_err().to_string().starts_with("No project is selected"));
        assert_eq!(require_inside_project(&root, &root).unwrap_err(), WRITE_OUTSIDE_PROJECT_FORBIDDEN);
        assert!(!root.parent().unwrap().join("outside.txt").exists());
        assert_eq!(writer(&root).apply_now(write("  ", "x")).unwrap_err().to_string(), "Path must not be empty.");
    }

    #[test]
    fn a_write_lands_atomically_and_is_journaled() {
        let root = project("write");
        let journal = Arc::new(Recording::default());
        let w = Writer { journal: Some(journal.clone()), ..writer(&root) };
        let first = w.apply_now(Change { op: Op::Create { content: "a\nb\n".into() }, ..write("Content/Verse/a.verse", "") }).unwrap();
        assert_eq!((first.lines_added, first.lines_removed, first.bytes_written), (2, 0, 4));
        let second = w.apply_now(write("Content/Verse/a.verse", "a\nc\n")).unwrap();
        assert_eq!((second.lines_added, second.lines_removed), (1, 1));
        assert_eq!(second.before_content, "a\nb\n");
        assert_eq!(second.warning, "conflict");
        assert_eq!(second.changeset, json!({"run_id": "r1"}).as_object().unwrap().clone());
        assert_eq!(fs::read_to_string(root.join("Content/Verse/a.verse")).unwrap(), "a\nc\n");
        let records = journal.0.lock().unwrap();
        assert_eq!(records.len(), 2);
        assert_eq!((records[1].path.as_str(), records[1].before_hash.as_str()), ("Content/Verse/a.verse", content_hash("a\nb\n").as_str()));
        assert!(!records[0].existed_before && records[1].existed_before);
        // No temp file is left beside it.
        assert_eq!(fs::read_dir(root.join("Content/Verse")).unwrap().count(), 1);
        let again = w.apply_now(Change { op: Op::Create { content: "x".into() }, ..write("Content/Verse/a.verse", "") }).unwrap_err();
        assert_eq!(again.to_string(), "Already exists: Content/Verse/a.verse");
    }

    #[test]
    fn a_stale_write_changes_nothing() {
        let root = project("stale");
        let w = writer(&root);
        w.apply_now(write("Content/a.verse", "one")).unwrap();
        let stale = Change { op: Op::Write { content: "two".into(), expected_hash: Some("0000".into()) }, ..write("Content/a.verse", "") };
        let err = w.apply_now(stale).unwrap_err();
        assert!(matches!(err, WriteError::Stale { .. }));
        assert!(err.to_string().starts_with("Content/a.verse changed on disk since it was read (expected 0000, found "));
        assert_eq!(fs::read_to_string(root.join("Content/a.verse")).unwrap(), "one");
    }

    #[test]
    fn a_lane_denial_changes_nothing() {
        let root = project("lane");
        let env = Env::new([root.to_string_lossy().into_owned()], "");
        let w = Writer { policies: vec![Arc::new(LanePolicy { mode: MODE_ENFORCE.into(), env })], ..writer(&root) };
        let ctx = Ctx { lane: Some(vec!["Content/Verse/**".into()]), ..Ctx::agent("c1") };
        let outside = Change { ctx: Some(ctx.clone()), ..write("Content/b.verse", "x") };
        assert!(matches!(w.apply_now(outside).unwrap_err(), WriteError::Denied(d) if d.policy == "lane"));
        assert!(!root.join("Content/b.verse").exists());
        let inside = w.apply_now(Change { ctx: Some(ctx), ..write("Content/Verse/b.verse", "x") }).unwrap();
        assert_eq!(inside.in_lane, Some(true));
    }

    #[test]
    fn agents_cannot_write_ignored_files() {
        let root = project("ignored");
        let w = Writer { ignore: IgnorePolicy::new(vec![".env".into()], vec![root.clone()], false), ..writer(&root) };
        let err = w.apply_now(Change { tool: "workspace_write_file".into(), ..write(".env", "KEY=1") }).unwrap_err();
        assert_eq!(err.to_string(), ignore::DENIED);
        assert!(!root.join(".env").exists());
        // The resolver checks the rules for every writer, as Python's does.
        assert_eq!(w.apply_now(write(".env", "KEY=1")).unwrap_err().to_string(), ignore::DENIED);
    }

    #[test]
    fn ask_before_changes_refuses_a_coding_agent() {
        let root = project("ask");
        let ctx = Ctx { coding_agent: "codex".into(), ask_before_changes: true, ..Ctx::agent("c1") };
        let err = writer(&root).apply_now(Change { ctx: Some(ctx), ..write("Content/a.verse", "x") }).unwrap_err();
        assert_eq!(err.to_string(), NOT_APPROVED);
    }

    #[test]
    fn a_failing_journal_is_a_warning_and_observers_still_run() {
        struct Count(AtomicUsize);
        impl Observer for Count {
            fn on_write(&self, _: &WriteRecord, _: &WriteResult) -> Result<(), String> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Err("ui exploded".into())
            }
        }
        let root = project("journalfail");
        let count = Arc::new(Count(AtomicUsize::new(0)));
        let w = Writer { journal: Some(Arc::new(Recording(Mutex::default(), true))), observers: vec![count.clone(), count.clone()], ..writer(&root) };
        let result = w.apply_now(write("Content/a.verse", "x")).unwrap();
        assert!(result.warning.contains("not ledgered"));
        assert_eq!(count.0.load(Ordering::SeqCst), 2);
        assert!(root.join("Content/a.verse").is_file());
    }

    #[test]
    fn path_ops_move_copy_and_delete() {
        let root = project("pathops");
        let w = writer(&root);
        w.apply_now(write("Content/a.verse", "a\nb")).unwrap();
        let rename = Change { op: Op::Rename { from: "Content/a.verse".into() }, ..write("Content/b.verse", "") };
        assert_eq!(w.apply_now(rename).unwrap().from_path, "Content/a.verse");
        assert!(root.join("Content/b.verse").is_file() && !root.join("Content/a.verse").exists());
        w.apply_now(Change { op: Op::Copy { from: "Content/b.verse".into() }, ..write("Content/Verse/c.verse", "") }).unwrap();
        let trash = root.with_extension("trash").join("t1");
        let delete = Change { op: Op::Delete { to_trash: Some(trash.clone()), trash_token: "t1".into() }, ..write("Content/b.verse", "") };
        let deleted = w.apply_now(delete).unwrap();
        assert_eq!((deleted.trash_token.as_str(), deleted.lines_removed), ("t1", 2));
        assert!(trash.is_file() && !root.join("Content/b.verse").exists());
        w.apply_now(Change { op: Op::Restore { from: trash.clone() }, ..write("Content/b.verse", "") }).unwrap();
        assert!(root.join("Content/b.verse").is_file());
        let gone = Change { op: Op::Delete { to_trash: None, trash_token: String::new() }, ..write("Content/Verse", "") };
        w.apply_now(gone).unwrap();
        assert!(!root.join("Content/Verse").exists());
    }

    #[test]
    fn an_import_over_a_file_replaces_it_only_when_asked() {
        let root = project("importover");
        let journal = Arc::new(Recording::default());
        let w = Writer { journal: Some(journal.clone()), ..writer(&root) };
        w.apply_now(write("Content/cover.png", "old")).unwrap();
        let staged = root.with_extension("stage");
        fs::create_dir_all(&staged).unwrap();
        fs::write(staged.join("cover.png"), b"\x89PNG new").unwrap();
        let import = |op: Op| Change { op, ..write("Content/cover.png", "") };
        let refused = w.apply_now(import(Op::Import { from: staged.join("cover.png") })).unwrap_err();
        assert!(refused.to_string().starts_with("Already exists"));
        let done = w.apply_now(import(Op::ImportOver { from: staged.join("cover.png") })).unwrap();
        assert_eq!((done.op.as_str(), done.path.as_str()), ("import", "Content/cover.png"));
        assert_eq!(fs::read(root.join("Content/cover.png")).unwrap(), b"\x89PNG new");
        // Journaled as Python's path_op journals it: an import onto a path that existed.
        let last = journal.0.lock().unwrap().last().cloned().unwrap();
        assert_eq!((last.op.as_str(), last.existed_before, last.before.as_str(), last.before_hash.as_str()), ("import", true, "", ""));
        assert!(fs::read_dir(root.join("Content")).unwrap().flatten().all(|e| !e.file_name().to_string_lossy().ends_with(".tmp")));
        // A new path works too, and a folder is never saved over.
        w.apply_now(Change { op: Op::ImportOver { from: staged.join("cover.png") }, ..write("Content/New/c.png", "") }).unwrap();
        assert!(root.join("Content/New/c.png").is_file());
        assert!(w.apply_now(Change { op: Op::ImportOver { from: staged.join("cover.png") }, ..write("Content/New", "") }).is_err());
    }

    #[test]
    fn ducky_notes_go_beside_content() {
        let root = project("beside");
        let w = writer(&root.join("Content"));
        let result = w.apply_now(Change { op: Op::Create { content: "{}".into() }, ..write(".ducky/swarms/s1/swarm.json", "") }).unwrap();
        assert_eq!(result.path, ".ducky/swarms/s1/swarm.json");
        assert!(root.join(".ducky/swarms/s1/swarm.json").is_file());
        assert!(!root.join("Content/.ducky").exists());
        // `Content/` is stripped when the root is Content itself.
        assert_eq!(w.apply_now(write("Content/Verse/x.verse", "x")).unwrap().path, "Verse/x.verse");
    }

    #[test]
    fn a_panel_save_is_the_follow_code_baseline_and_an_agents_write_is_not() {
        use crate::verse_editor::agent_sync::get_cached;
        let root = project("seed");
        let w = writer(&root);
        let rel = format!("Content/Verse/seed{}.verse", std::process::id());
        w.apply_now(Change { tool: "panel_save".into(), ..write(&rel, "mine\n") }).unwrap();
        assert_eq!(get_cached(&rel).as_deref(), Some("mine\n"));
        w.apply_now(Change { tool: "workspace_write_file".into(), ..write(&rel, "agent\n") }).unwrap();
        assert_eq!(get_cached(&rel).as_deref(), Some("mine\n"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn access_denied_says_controlled_folder_access_only_when_defender_refused_there() {
        let full = Path::new("C:\\Docs\\Isle\\a.verse");
        let denied = || std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        let refused = |_: u64| vec![(String::new(), "C:\\Tools\\agent.exe".to_string(), "C:\\Docs\\Isle\\.a.verse.tmp".to_string())];
        let text = Writer::denied_hint(denied(), full, refused).to_string();
        if cfg!(windows) {
            assert_eq!(text, format!("Access is denied: C:\\Docs\\Isle\\a.verse. {}", crate::files::access::REFUSED_HINT));
        } else {
            assert_eq!(text, denied().to_string());
        }
        assert_eq!(Writer::denied_hint(denied(), full, |_| Vec::new()).to_string(), denied().to_string());
        let missing = std::io::Error::from(std::io::ErrorKind::NotFound);
        assert_eq!(Writer::denied_hint(missing, full, refused).to_string(), std::io::Error::from(std::io::ErrorKind::NotFound).to_string());
    }

    #[test]
    fn concurrent_writes_to_one_file_queue() {
        let root = project("locks");
        let w = Arc::new(writer(&root));
        let threads: Vec<_> = (0..8)
            .map(|i| {
                let w = Arc::clone(&w);
                std::thread::spawn(move || w.apply_now(write("Content/a.verse", &format!("{i}\n"))).unwrap())
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        assert_eq!(fs::read_dir(root.join("Content")).unwrap().count(), 2); // a.verse and Verse/
    }

    #[test]
    fn a_change_waiting_on_a_held_path_gives_up_at_its_limit() {
        let root = project("held");
        let locks = root.with_extension("locks");
        let key = normcase(&root.join("Content/held.verse").to_string_lossy());
        let first = Held::take(key.clone(), &locks).unwrap();
        let started = Instant::now();
        let Err(err) = Held::take_within(key.clone(), &locks, Duration::from_millis(200)) else { panic!("the path is held") };
        assert!(started.elapsed() < Duration::from_secs(2), "{:?}", started.elapsed());
        assert_eq!(err.to_string(), format!("Write refused: timed out waiting for file lock: {key}"));
        drop(first);
        assert!(Held::take_within(key, &locks, Duration::from_millis(200)).is_ok());
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&locks);
    }

    #[test]
    fn evaluate_orders_denial_shadow_and_applied() {
        struct Fixed(Decision);
        impl Policy for Fixed {
            fn name(&self) -> &str {
                "fixed"
            }
            fn check(&self, _: &Request) -> Decision {
                self.0.clone()
            }
        }
        let named = Decision { policy: "named".into(), ..Decision::allow() };
        let shadow = Decision { policy: "shadow".into(), shadow_violation: true, ..Decision::allow() };
        let deny = Decision { allow: false, policy: "deny".into(), ..Decision::allow() };
        let all = |ds: Vec<Decision>| -> Vec<Arc<dyn Policy>> { ds.into_iter().map(|d| Arc::new(Fixed(d)) as Arc<dyn Policy>).collect() };
        assert_eq!(evaluate(&all(vec![named.clone(), shadow.clone()]), &Request::default()), shadow);
        assert_eq!(evaluate(&all(vec![named.clone(), shadow, deny.clone()]), &Request::default()), deny);
        assert_eq!(evaluate(&all(vec![Decision::allow(), named.clone()]), &Request::default()), named);
        assert_eq!(evaluate(&[], &Request::default()), Decision::allow());
    }
}
