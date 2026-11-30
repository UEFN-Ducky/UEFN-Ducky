//! What an outside coding agent changed on disk in one turn (`coding_agents/file_changes.py`),
//! seen without owning its writes: git repos it names are diffed against their state when
//! the turn found them, a project folder outside git is snapshotted at the turn's start,
//! and a lone file is read before and after. Each tool call is credited only with what it
//! could have written (a shell anything, an edit tool the files it names), never with what
//! another chat's journaled write left, and every edit lands in the change journal.
//!
//! Everything here blocks (git, the disk, the journal's `block_on`): run it in
//! `spawn_blocking`; [`TurnFileChanges::wrap`] does it for a turn's event push.
//!
//! ponytail: the team-folder attribution (`team_folders.note_ai_edit`) belongs to a Store
//! plugin's Python; it is not called here.

use std::collections::{BTreeSet, HashMap};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant, UNIX_EPOCH};

use regex::Regex;
use serde_json::{json, Map, Value};

use super::stall::Push;
use crate::files::diff::line_delta;
use crate::files::journal::Ledger;
use crate::files::paths::{content_hash, normcase, real_path};
use crate::files::writer::{Ctx, Decision, Journal, WriteRecord};
use crate::store::pyjson::{float, pystr, truthy};

pub const MAX_BYTES: u64 = 2 * 1024 * 1024;
pub const SOURCE_UNKNOWN: &str = "unknown";
const PATH_KEYS: &[&str] = &["path", "paths", "file_path", "filePath", "target_file", "relative_path", "cwd", "workdir", "directory", "root"];
const FOLDER_KEYS: &[&str] = &["cwd", "workdir", "directory", "root"];
const SHELL_KEYS: &[&str] = &["command", "cmd", "script"];
/// Each agent's own file tools (Codex, Claude Code, Cursor): they write files by definition.
const NATIVE_EDIT_TOOLS: &[&str] = &["file_change", "apply_patch", "Edit", "Write", "MultiEdit", "NotebookEdit", "edit", "write", "edit_file", "write_file", "delete_file"];
/// Hidden folders are never walked either (a UEFN island's `.lore` holds ~20,000 binaries).
const FOLDER_SKIP_DIRS: &[&str] = &["node_modules", "__pycache__", "venv", "Intermediate", "Saved", "DerivedDataCache", "Binaries", "__ExternalActors__", "__ExternalObjects__"];
const BINARY_SUFFIXES: &[&str] = &[
    ".uasset", ".umap", ".ubulk", ".uexp", ".upk", ".pak", ".utoc", ".ucas", ".png", ".jpg", ".jpeg", ".gif", ".bmp", ".tga", ".dds", ".exr", ".hdr", ".psd", ".ico", ".webp", ".wav", ".mp3", ".ogg", ".flac", ".mp4",
    ".mov", ".avi", ".webm", ".fbx", ".obj", ".glb", ".blend", ".abc", ".zip", ".7z", ".rar", ".gz", ".exe", ".dll", ".pdb", ".lib", ".so", ".dylib", ".ttf", ".otf", ".woff", ".woff2", ".bin", ".db", ".sqlite", ".pyc",
];
pub const FOLDER_MAX_FILES: usize = 20_000;
pub const FOLDER_MAX_TEXT_BYTES: u64 = 64 * 1024 * 1024;
const GIT_TIMEOUT: Duration = Duration::from_secs(15);

static PATCH_FILE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?m)^\*\*\* (?:(?:Add|Update|Delete) File|Move to): (.+)$").expect("patch"));
static QUOTED_OR_ABS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"['"]([^'"\r\n]+)['"]|((?:[A-Za-z]:[\\/]|/)[^\s;'"]+)"#).expect("quoted"));
static CODE_CHARS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[;(){}=]").expect("code"));
static WORD_RUN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[\w./\\-]+").expect("run"));
static TAIL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[\w-]+$").expect("tail"));
static CD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"(?:^|[;&]\s*)(?:cd|Set-Location)\s+([^\s;'"]+)"#).expect("cd"));

/// A file's text when it was read; `exists` false = no file.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Snapshot {
    pub text: String,
    pub exists: bool,
    pub digest: String,
}

impl Snapshot {
    fn of(text: String) -> Snapshot {
        Snapshot { digest: content_hash(&text), text, exists: true }
    }
}

fn decode(data: Vec<u8>) -> Option<Snapshot> {
    if data.len() as u64 > MAX_BYTES || data.contains(&0) {
        return None;
    }
    String::from_utf8(data).ok().map(Snapshot::of)
}

/// `_read`: None when it can't be told (a link, too big, binary, unreadable).
#[allow(clippy::disallowed_methods)] // blocking by design: see the module doc
fn read(path: &Path) -> Option<Snapshot> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Some(Snapshot::default()),
        Err(_) => return None,
    };
    if meta.file_type().is_symlink() || meta.len() > MAX_BYTES {
        return None;
    }
    let mut data = Vec::new();
    match std::fs::File::open(path) {
        Ok(file) => file.take(MAX_BYTES + 1).read_to_end(&mut data).ok()?,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Some(Snapshot::default()),
        Err(_) => return None,
    };
    decode(data)
}

/// `git --no-optional-locks -C <root> <args>`: stdout, Err when it fails or takes over 15 s.
/// `check`: a non-zero exit is an error (`check=True`).
#[allow(clippy::disallowed_methods)] // blocking by design: see the module doc
fn git_raw(root: &Path, args: &[&str], stdin: Option<Vec<u8>>, check: bool, optional_locks: bool) -> Result<Vec<u8>, String> {
    let mut command = Command::new("git");
    if !optional_locks {
        command.arg("--no-optional-locks");
    }
    command.arg("-C").arg(root).args(args).stdout(Stdio::piped()).stderr(Stdio::null());
    command.stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() });
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let mut child = command.spawn().map_err(|err| err.to_string())?;
    if let (Some(input), Some(mut pipe)) = (stdin, child.stdin.take()) {
        std::thread::spawn(move || {
            let _ = pipe.write_all(&input);
        });
    }
    let mut pipe = child.stdout.take().ok_or("no stdout")?;
    let reader = std::thread::spawn(move || {
        let mut out = Vec::new();
        let _ = pipe.read_to_end(&mut out);
        out
    });
    let began = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().map_err(|err| err.to_string())? {
            break status;
        }
        if began.elapsed() > GIT_TIMEOUT {
            let _ = child.kill();
            let _ = child.wait();
            return Err("git timed out".into());
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    let out = reader.join().unwrap_or_default();
    if check && !status.success() {
        return Err(format!("git exited {status}"));
    }
    Ok(out)
}

fn git(root: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
    git_raw(root, args, None, true, false)
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// `_dirty`: every path `git status` names, both names of a rename or copy.
fn dirty(root: &Path) -> Result<BTreeSet<String>, String> {
    let out = git(root, &["status", "--porcelain=v1", "-z", "--untracked-files=all"])?;
    let mut parts = out.split(|b| *b == 0);
    let mut paths = BTreeSet::new();
    while let Some(part) = parts.next() {
        if part.is_empty() {
            continue;
        }
        paths.insert(text(part.get(3..).unwrap_or_default()));
        let code = &part[..part.len().min(2)];
        if code.contains(&b'R') || code.contains(&b'C') {
            if let Some(source) = parts.next() {
                paths.insert(text(source));
            }
        }
    }
    Ok(paths)
}

fn ignored(root: &Path, names: &BTreeSet<String>) -> BTreeSet<String> {
    if names.is_empty() {
        return BTreeSet::new();
    }
    let mut input = names.iter().map(String::as_str).collect::<Vec<_>>().join("\0").into_bytes();
    input.push(0);
    let out = git_raw(root, &["check-ignore", "--stdin", "-z"], Some(input), false, true).unwrap_or_default();
    out.split(|b| *b == 0).filter(|p| !p.is_empty()).map(text).collect()
}

/// `a` at or below `b`, both resolved, compared as the OS compares names (`is_relative_to`).
fn under(a: &Path, b: &Path) -> bool {
    let parts = |p: &Path| p.components().map(|c| normcase(&c.as_os_str().to_string_lossy())).collect::<Vec<_>>();
    let (a, b) = (parts(a), parts(b));
    a.len() >= b.len() && a[..b.len()] == b[..]
}

fn same(a: &Path, b: &Path) -> bool {
    normcase(&a.to_string_lossy()) == normcase(&b.to_string_lossy())
}

fn posix(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

fn key(path: &Path) -> String {
    normcase(&real_path(path).to_string_lossy())
}

fn rel(path: &Path, root: &Path) -> String {
    let (p, r) = (path.components().collect::<Vec<_>>(), root.components().count());
    p[r.min(p.len())..].iter().map(|c| c.as_os_str().to_string_lossy()).collect::<Vec<_>>().join("/")
}

type Edits = Vec<(PathBuf, Snapshot, Snapshot)>;

struct Repository {
    root: PathBuf,
    head: String,
    previous: HashMap<String, Option<Snapshot>>,
}

impl Repository {
    fn new(root: PathBuf) -> Repository {
        let head = git(&root, &["rev-parse", "HEAD"]).map(|out| text(&out).trim().to_string()).unwrap_or_default();
        let previous = dirty(&root).unwrap_or_default().into_iter().map(|name| (name.clone(), read(&root.join(&name)))).collect();
        Repository { root, head, previous }
    }

    fn baseline(&self, name: &str) -> Option<Snapshot> {
        if let Some(previous) = self.previous.get(name) {
            return previous.clone();
        }
        if self.head.is_empty() {
            return Some(Snapshot::default());
        }
        let spec = format!("{}:{name}", self.head);
        // Checkout filters keep CRLF just as the clean working tree did.
        let Ok(size) = git(&self.root, &["cat-file", "-s", &spec]) else { return Some(Snapshot::default()) };
        if text(&size).trim().parse::<u64>().unwrap_or(0) > MAX_BYTES {
            return None;
        }
        match git(&self.root, &["cat-file", "--filters", &spec]) {
            Ok(data) => decode(data),
            Err(_) => Some(Snapshot::default()),
        }
    }

    fn changes(&mut self) -> Result<Edits, String> {
        let mut names = dirty(&self.root)?;
        names.extend(self.previous.keys().cloned());
        if !self.head.is_empty() {
            // A shell tool may edit AND commit; status alone would miss it.
            let moved = git(&self.root, &["diff", "--name-only", "-z", &self.head, "HEAD"])?;
            names.extend(moved.split(|b| *b == 0).filter(|p| !p.is_empty()).map(text));
        }
        for name in ignored(&self.root, &names) {
            names.remove(&name);
        }
        let mut edits = Vec::new();
        for name in names {
            let path = self.root.join(&name);
            if !under(&real_path(&path), &self.root) || Path::new(&name).components().any(|c| c.as_os_str() == ".git") {
                continue;
            }
            let (before, after) = (self.baseline(&name), read(&path));
            if let (Some(before), Some(after)) = (&before, &after) {
                if before.digest != after.digest {
                    edits.push((path, before.clone(), after.clone()));
                }
            }
            self.previous.insert(name, after);
        }
        Ok(edits)
    }
}

/// Python's `PurePath.suffix`: from the last dot of the last name, not a leading dot, not
/// a trailing one.
fn suffix(path: &str) -> String {
    let name = path.rsplit(['/', '\\']).next().unwrap_or_default();
    match name.rfind('.') {
        Some(i) if i > 0 && i < name.len() - 1 => name[i..].to_string(),
        _ => String::new(),
    }
}

/// Text files of a folder outside git, as they were when the turn started.
struct Folder {
    root: PathBuf,
    stats: HashMap<String, (u128, u64)>,
    texts: HashMap<String, Snapshot>,
}

impl Folder {
    fn new(root: PathBuf) -> Folder {
        let mut folder = Folder { root, stats: HashMap::new(), texts: HashMap::new() };
        let mut budget = FOLDER_MAX_TEXT_BYTES;
        for (rel, stat) in folder.walk() {
            folder.stats.insert(rel.clone(), stat);
            if stat.1 <= MAX_BYTES && stat.1 <= budget {
                if let Some(snapshot) = read(&folder.root.join(&rel)) {
                    folder.texts.insert(rel, snapshot);
                    budget -= stat.1;
                }
            }
        }
        folder
    }

    #[allow(clippy::disallowed_methods)] // blocking by design: see the module doc
    fn walk(&self) -> Vec<(String, (u128, u64))> {
        let (mut out, mut stack) = (Vec::new(), vec![self.root.clone()]);
        while let Some(dir) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else { continue };
            for entry in entries.flatten() {
                let Ok(kind) = entry.file_type() else { continue };
                if kind.is_symlink() {
                    continue;
                }
                let name = entry.file_name().to_string_lossy().into_owned();
                if kind.is_dir() {
                    if !FOLDER_SKIP_DIRS.contains(&name.as_str()) && !name.starts_with('.') {
                        stack.push(entry.path());
                    }
                    continue;
                }
                if BINARY_SUFFIXES.contains(&suffix(&name).to_lowercase().as_str()) {
                    continue;
                }
                let Ok(meta) = entry.metadata() else { continue };
                let mtime = meta.modified().ok().and_then(|at| at.duration_since(UNIX_EPOCH).ok()).map_or(0, |d| d.as_nanos());
                if out.len() >= FOLDER_MAX_FILES {
                    return out;
                }
                out.push((rel(&entry.path(), &self.root), (mtime, meta.len())));
            }
        }
        out
    }

    fn changes(&mut self) -> Edits {
        let now: HashMap<String, (u128, u64)> = self.walk().into_iter().collect();
        let names: BTreeSet<String> = now.keys().chain(self.stats.keys()).cloned().collect();
        let mut edits = Vec::new();
        for rel in names {
            let (old, new) = (self.stats.get(&rel).copied(), now.get(&rel).copied());
            if old == new {
                continue;
            }
            let path = self.root.join(&rel);
            let before = match self.texts.get(&rel) {
                Some(text) => Some(text.clone()),
                None if old.is_none() => Some(Snapshot::default()),
                None => None,
            };
            let after = if new.is_some() { read(&path) } else { Some(Snapshot::default()) };
            match new {
                None => {
                    self.stats.remove(&rel);
                    self.texts.remove(&rel);
                }
                Some(stat) => {
                    self.stats.insert(rel.clone(), stat);
                    if let Some(after) = &after {
                        self.texts.insert(rel.clone(), after.clone());
                    }
                }
            }
            if let (Some(before), Some(after)) = (before, after) {
                if before.digest != after.digest {
                    edits.push((path, before, after));
                }
            }
        }
        edits
    }
}

/// `_folder_worth_snapshotting`: a project folder, not a drive root or the user profile.
fn worth_snapshotting(path: &Path) -> bool {
    let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(|home| real_path(Path::new(&home)));
    path.is_dir() && path.parent().is_some() && !home.is_some_and(|home| same(&home, path))
}

/// `_named_paths`: every path a tool call's arguments name, in their order.
fn named_paths(value: &Value, key: &str, out: &mut Vec<String>) {
    match value {
        Value::Object(map) => map.iter().for_each(|(child_key, child)| named_paths(child, child_key, out)),
        Value::Array(items) => items.iter().for_each(|child| named_paths(child, key, out)),
        Value::String(text) if PATH_KEYS.contains(&key) => out.push(text.clone()),
        Value::String(text) if key == "patch" || key == "input" => out.extend(PATCH_FILE.captures_iter(text).map(|c| c[1].to_string())),
        Value::String(text) if SHELL_KEYS.contains(&key) => {
            // Quoted paths (Windows spaces too), absolute tokens, and a literal `cd` /
            // `Set-Location`, without running anything.
            for caps in QUOTED_OR_ABS.captures_iter(text) {
                let candidate = caps.get(1).or(caps.get(2)).map_or("", |m| m.as_str());
                if Path::new(candidate).is_absolute() || (!suffix(candidate).is_empty() && !CODE_CHARS.is_match(candidate)) {
                    out.push(candidate.to_string());
                }
            }
            // Plain relative file names (`Set-Content note.txt`): Python's
            // `(?<![\w/\\])([\w./\\-]+\.[\w-]+)(?=\s|$)`, one per run of path characters.
            for run in WORD_RUN.find_iter(text) {
                let ends_clear = text[run.end()..].chars().next().is_none_or(char::is_whitespace);
                let word = run.as_str();
                let dot = word.rfind('.').unwrap_or(0);
                if ends_clear && dot > 0 && TAIL.is_match(&word[dot + 1..]) {
                    out.push(word.to_string());
                }
            }
            out.extend(CD.captures_iter(text).map(|c| c[1].to_string()));
        }
        _ => {}
    }
}

fn names_of(arguments: &Value, skip_folders: bool) -> Vec<String> {
    let mut out = Vec::new();
    match arguments.as_object() {
        Some(map) if skip_folders => map.iter().filter(|(k, _)| !FOLDER_KEYS.contains(&k.as_str())).for_each(|(k, v)| named_paths(v, k, &mut out)),
        _ => named_paths(arguments, "", &mut out),
    }
    out
}

fn is_shell(arguments: &Value) -> bool {
    SHELL_KEYS.iter().any(|k| arguments.get(*k).and_then(Value::as_str).is_some_and(|v| !v.trim().is_empty()))
}

/// Per-turn baselines, tool-row metadata and the change journal (`TurnFileChanges`).
pub struct TurnFileChanges {
    cwd: PathBuf,
    ctx: Ctx,
    /// `ctx.as_writer()`: who the journal credits (the tool is added per call).
    writer: Map<String, Value>,
    journal: Arc<Ledger>,
    /// Every Ducky project root, each with its own ledger (`lanes.project_roots`).
    ledger_roots: Vec<PathBuf>,
    repos: Vec<Repository>,
    folders: Vec<Folder>,
    files: Vec<(PathBuf, Option<Snapshot>)>,
    pub roots: BTreeSet<String>,
    pub completed: Vec<Value>,
    started: f64,
    /// Per running shell call: digest of each changed repo file when the call started.
    pre_call: HashMap<String, HashMap<String, String>>,
}

impl TurnFileChanges {
    pub fn new(cwd: &str, ctx: Ctx, writer: Map<String, Value>, journal: Arc<Ledger>, ledger_roots: &[String]) -> TurnFileChanges {
        let cwd = real_path(Path::new(cwd));
        let ledger_roots = ledger_roots.iter().map(|root| real_path(Path::new(root))).collect();
        let mut turn = TurnFileChanges {
            cwd: cwd.clone(),
            ctx,
            writer,
            journal,
            ledger_roots,
            repos: Vec::new(),
            folders: Vec::new(),
            files: Vec::new(),
            roots: BTreeSet::new(),
            completed: Vec::new(),
            started: crate::store::now(),
            pre_call: HashMap::new(),
        };
        turn.discover(&json!({"cwd": cwd.to_string_lossy()}));
        if !turn.repos.iter().any(|repo| under(&cwd, &repo.root)) && worth_snapshotting(&cwd) {
            turn.folders.push(Folder::new(cwd));
        }
        turn
    }

    fn base(&self, arguments: &Value) -> PathBuf {
        let given = ["cwd", "workdir"].iter().map(|k| &arguments[*k]).find(|v| truthy(v)).map(pystr);
        let base = given.map_or_else(|| self.cwd.clone(), PathBuf::from);
        if base.is_absolute() { base } else { self.cwd.join(base) }
    }

    /// `discover`: the repos, and the lone files, a tool call's arguments name.
    pub fn discover(&mut self, arguments: &Value) {
        let base = self.base(arguments);
        for name in names_of(arguments, false) {
            let path = if Path::new(&name).is_absolute() { PathBuf::from(&name) } else { base.join(&name) };
            if path.is_symlink() {
                continue;
            }
            let path = real_path(&path);
            if self.folders.iter().any(|folder| under(&path, &folder.root)) {
                continue; // the turn-start folder snapshot already covers it
            }
            // Nested repositories stay distinct from an already found parent.
            let known = self.repos.iter().any(|repo| {
                under(&path, &repo.root) && !path.ancestors().filter(|p| !same(p, &repo.root) && under(p, &repo.root)).any(|p| p.join(".git").exists())
            });
            if known {
                continue;
            }
            let mut parent = if path.is_dir() { path.clone() } else { path.parent().map_or_else(|| path.clone(), Path::to_path_buf) };
            while !parent.exists() {
                match parent.parent() {
                    Some(up) => parent = up.to_path_buf(),
                    None => break,
                }
            }
            match git(&parent, &["rev-parse", "--show-toplevel"]) {
                Ok(out) => {
                    let root = real_path(Path::new(text(&out).trim()));
                    if !self.repos.iter().any(|repo| same(&repo.root, &root)) {
                        self.repos.push(Repository::new(root));
                    }
                }
                Err(_) => {
                    if !path.is_dir() && !self.files.iter().any(|(known, _)| same(known, &path)) {
                        let snapshot = read(&path);
                        self.files.push((path, snapshot));
                    }
                }
            }
        }
    }

    /// `_absolute`: the files a tool call names (no folder keys), full.
    fn absolute(&self, arguments: &Value) -> Vec<PathBuf> {
        if !arguments.is_object() {
            return Vec::new();
        }
        let base = self.base(arguments);
        names_of(arguments, true).into_iter().map(|n| if Path::new(&n).is_absolute() { PathBuf::from(n) } else { base.join(n) }).collect()
    }

    /// `_reach`: which changed files one tool call may claim. A shell command can write
    /// anything; an edit tool claims the files it names (a folder it names claims nothing);
    /// an agent's own edit tool reported without its paths claims everything.
    fn reach(&self, tool_name: &str, arguments: &Value) -> Option<BTreeSet<String>> {
        if is_shell(arguments) {
            return None;
        }
        let named: BTreeSet<String> = self.absolute(arguments).iter().map(|p| key(p)).collect();
        if named.is_empty() && NATIVE_EDIT_TOOLS.contains(&tool_name) {
            return None;
        }
        Some(named)
    }

    fn stamp(&self, path: &Path, root: &Path) -> Map<String, Value> {
        self.journal.index_stamp(&rel(path, root), root).ok().flatten().and_then(|v| v.as_object().cloned()).unwrap_or_default()
    }

    /// `_theirs`: another run's journaled write left this exact content.
    fn theirs(&self, root: &Path, path: &Path, after: &Snapshot) -> bool {
        let stamp = self.stamp(path, root);
        let run = stamp.get("run_id").filter(|v| truthy(v)).map(pystr);
        run.is_some_and(|run| run != self.ctx.run_id) && stamp.get("hash").map_or(String::new(), pystr) == after.digest
    }

    fn changed_now(&self) -> HashMap<String, String> {
        let mut out = HashMap::new();
        for repo in &self.repos {
            for name in dirty(&repo.root).unwrap_or_default() {
                if let Some(snapshot) = read(&repo.root.join(&name)) {
                    out.insert(key(&repo.root.join(&name)), snapshot.digest);
                }
            }
        }
        out
    }

    /// `_not_this_call`: a shell call saw this change but nothing ties it to this chat.
    fn not_this_call(&self, root: &Path, path: &Path, after: &Snapshot, pre: &HashMap<String, String>) -> bool {
        let stamp = self.stamp(path, root);
        let has = |k: &str| stamp.get(k).is_some_and(truthy);
        if has("run_id") || has("conv_id") || (!stamp.is_empty() && stamp.get("source").map(pystr).as_deref() != Some(SOURCE_UNKNOWN)) {
            return false;
        }
        let full = real_path(path);
        if pre.get(&key(&full)) == Some(&after.digest) {
            return true;
        }
        for other in &self.ledger_roots {
            if same(other, root) || !under(&full, other) {
                continue;
            }
            let theirs = self.stamp(&full, other);
            let who = theirs.get("conv_id").filter(|v| truthy(v)).map(pystr).unwrap_or_default();
            let fresh = theirs.get("hash").map(pystr).as_deref() == Some(after.digest.as_str()) || float(theirs.get("ts").unwrap_or(&Value::Null)).unwrap_or(0.0) >= self.started;
            if !who.is_empty() && who != self.ctx.conv_id && !theirs.get("deleted").is_some_and(truthy) && fresh {
                return true;
            }
        }
        false
    }

    fn write_record(&self, root: &Path, path: &Path, before: &Snapshot, after: &Snapshot, tool: &str, writer: Map<String, Value>, ctx: Option<Ctx>) -> Result<(), String> {
        let (added, removed) = line_delta(&before.text, &after.text);
        self.journal
            .record(&WriteRecord {
                op: if after.exists { "write" } else { "delete" }.into(),
                path: rel(path, root),
                from_path: String::new(),
                before: before.text.clone(),
                after: after.text.clone(),
                before_hash: before.digest.clone(),
                after_hash: after.digest.clone(),
                existed_before: before.exists,
                tool: tool.into(),
                writer,
                ctx,
                ts: crate::store::now(),
                lines_added: added,
                lines_removed: removed,
                decision: Decision::allow(),
                project_root: root.to_path_buf(),
                abs_path: path.to_path_buf(),
                trash_token: String::new(),
                outcome: "ok".into(),
                reason: String::new(),
            })
            .map(|_| ())
    }

    /// `_record_unknown`: the last-writer stamp moves to nobody.
    fn record_unknown(&self, root: &Path, path: &Path, before: &Snapshot, after: &Snapshot, tool: &str) -> Result<(), String> {
        let writer = json!({"source": SOURCE_UNKNOWN, "run_id": "", "conv_id": "", "ducky_name": "", "tool": tool});
        self.write_record(root, path, before, after, tool, writer.as_object().cloned().unwrap_or_default(), None)
    }

    fn record(&mut self, root: &Path, path: &Path, before: &Snapshot, after: &Snapshot, tool: &str) -> Result<Value, String> {
        let stamp = self.stamp(path, root);
        // MCP writes already went through the writer: never journaled twice.
        if stamp.get("run_id").map(pystr) != Some(self.ctx.run_id.clone()) || stamp.get("hash").map(pystr) != Some(after.digest.clone()) {
            let mut writer = self.writer.clone();
            writer.insert("tool".into(), json!(tool));
            // ponytail: a run id belongs to one project in the ledger, so a turn's second
            // project is refused there; its edit still shows. Per-project run ids if that matters.
            if let Err(err) = self.write_record(root, path, before, after, tool, writer, Some(self.ctx.clone())) {
                eprintln!("[file_changes] could not journal {} in {}: {err}", rel(path, root), root.display());
            }
        }
        self.roots.insert(root.to_string_lossy().into_owned());
        let (added, removed) = line_delta(&before.text, &after.text);
        // A full editor key works even when this repo is not the open project.
        Ok(json!({"path": format!("abs:{}", posix(path)), "before": before.text, "after": after.text,
                  "linesAdded": added, "linesRemoved": removed, "kind": if before.exists { "write" } else { "create" }}))
    }

    /// `process`: a `tool` event takes its baselines; its `tool_done` gets `fileEdits`.
    pub fn process(&mut self, event: &mut Value) -> Result<(), String> {
        let kind = event["type"].as_str().unwrap_or_default().to_string();
        if kind != "tool" && kind != "tool_done" || !event["tool"].is_object() {
            return Ok(());
        }
        let tool = &event["tool"];
        let arguments = if truthy(&tool["arguments"]) { tool["arguments"].clone() } else { json!({}) };
        let call_key = ["id", "name"].iter().map(|k| &tool[*k]).find(|v| truthy(v)).map(pystr).unwrap_or_default();
        let name = tool.get("name").filter(|v| truthy(v)).map(pystr);
        self.discover(&arguments);
        if kind != "tool_done" {
            if !name.as_deref().is_some_and(|n| NATIVE_EDIT_TOOLS.contains(&n)) && is_shell(&arguments) {
                let now = self.changed_now();
                self.pre_call.insert(call_key, now);
            }
            return Ok(());
        }
        // Snapshots always advance; only what this call could have written is its edit.
        let reach = self.reach(name.as_deref().unwrap_or_default(), &arguments);
        let reaches = |path: &Path| reach.as_ref().is_none_or(|named| named.contains(&key(path)));
        let shell = is_shell(&arguments);
        let pre = self.pre_call.remove(&call_key).unwrap_or_default();
        let label = name.clone().unwrap_or_else(|| "tool".into());
        // A call with no command, not an edit tool, naming no file claims nothing: no scan.
        // ponytail: a pathless native edit after such calls also sees changes made during
        // them; scan reads too if that attribution ever matters.
        let can_write = shell || NATIVE_EDIT_TOOLS.contains(&label.as_str()) || !self.absolute(&arguments).is_empty();
        let mut edits = Vec::new();
        if can_write {
            let mut repos = std::mem::take(&mut self.repos);
            let mut seen = Vec::new();
            for repo in &mut repos {
                seen.push((repo.root.clone(), repo.changes()));
            }
            self.repos = repos;
            for (root, changes) in seen {
                for (path, before, after) in changes? {
                    if !reaches(&path) || self.theirs(&root, &path, &after) {
                        continue;
                    }
                    if shell && self.not_this_call(&root, &path, &after, &pre) {
                        self.record_unknown(&root, &path, &before, &after, &label)?;
                        continue;
                    }
                    edits.push(self.record(&root, &path, &before, &after, &label)?);
                }
            }
            let mut folders = std::mem::take(&mut self.folders);
            let seen: Vec<(PathBuf, Edits)> = folders.iter_mut().map(|folder| (folder.root.clone(), folder.changes())).collect();
            self.folders = folders;
            for (root, changes) in seen {
                for (path, before, after) in changes {
                    if reaches(&path) && !self.theirs(&root, &path, &after) {
                        edits.push(self.record(&root, &path, &before, &after, &label)?);
                    }
                }
            }
            for index in 0..self.files.len() {
                let (path, before) = self.files[index].clone();
                let after = read(&path);
                if let (Some(before), Some(after)) = (&before, &after) {
                    let parent = path.parent().map_or_else(|| path.clone(), Path::to_path_buf);
                    if before.digest != after.digest && reaches(&path) && !self.theirs(&parent, &path, after) {
                        edits.push(self.record(&parent, &path, before, after, &label)?);
                    }
                }
                self.files[index].1 = after;
            }
        }
        // These snapshots are authoritative, the no-change and skip cases too.
        let tool = event["tool"].as_object_mut().expect("checked above");
        tool.shift_remove("fileEdit");
        tool.insert("fileEdits".into(), json!(edits));
        if let Some(first) = edits.first() {
            tool.insert("fileEdit".into(), first.clone());
        }
        self.completed.push(json!({"name": tool.get("name").cloned().unwrap_or(Value::Null), "id": tool.get("id").cloned().unwrap_or(Value::Null), "edits": edits}));
        Ok(())
    }

    /// `wrap`: every event is read here before it is pushed on.
    pub fn wrap(this: Arc<Mutex<TurnFileChanges>>, push: Push) -> Push {
        Arc::new(move |mut event: Value| {
            let mut work = || this.lock().unwrap_or_else(std::sync::PoisonError::into_inner).process(&mut event);
            let done = match tokio::runtime::Handle::try_current() {
                Ok(handle) if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => tokio::task::block_in_place(work),
                _ => work(),
            };
            if let Err(err) = done {
                eprintln!("[file_changes] could not capture coding-agent file changes: {err}");
            }
            push(event);
        })
    }

    /// `enrich_blocks`: each finished call's edits on its reply block.
    pub fn enrich_blocks(&self, blocks: &mut [Value]) {
        let mut pending = self.completed.clone();
        for block in blocks.iter_mut().filter(|b| b["type"] == "tool_call") {
            let found = pending.iter().position(|row| if truthy(&row["id"]) { row["id"] == block["id"] } else { row["name"] == block["name"] });
            let Some(found) = found else { continue };
            let row = pending.remove(found);
            let Some(block) = block.as_object_mut() else { continue };
            block.shift_remove("file_edit");
            block.insert("file_edits".into(), row["edits"].clone());
            if let Some(first) = row["edits"].as_array().and_then(|e| e.first()) {
                block.insert("file_edit".into(), first.clone());
            }
        }
    }

    /// `close`: the turn's Changes runs end with its status.
    pub fn close(&self, status: &str) {
        for root in &self.roots {
            if let Err(err) = self.journal.end_run(Path::new(root), &self.ctx.run_id, status) {
                eprintln!("[file_changes] could not close coding-agent Changes run for {root}: {err}");
            }
        }
    }
}

static PROBES: LazyLock<Mutex<HashMap<String, Arc<Mutex<TurnFileChanges>>>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

/// `/__rs/cli/file_changes`: `{op: start, key, cwd, run_id, conv_id, ledger_roots}`,
/// `{op: event, key, event}` → `{event}`, `{op: close, key, status, blocks}` →
/// `{blocks, entries: {root: [{op, path, tool, source}]}}`.
pub async fn probe(api: &crate::api::Api, body: &Value) -> Value {
    let probe_key = pystr(&body["key"]);
    let op = body["op"].as_str().unwrap_or_default().to_string();
    if op == "start" {
        let Ok(store) = api.repos.store().await else { return json!({"ok": false, "error": "no store"}) };
        let ledger = Ledger::new(store.clone(), tokio::runtime::Handle::current());
        let (run_id, conv_id) = (pystr(&body["run_id"]), pystr(&body["conv_id"]));
        let ctx = Ctx { run_id: run_id.clone(), ..Ctx::agent(&conv_id) };
        let writer = json!({"source": "agent", "run_id": run_id, "conv_id": conv_id, "profile_id": "", "ducky_name": "", "model": "", "group_id": "", "coding_agent": ""});
        let (cwd, roots): (String, Vec<String>) = (pystr(&body["cwd"]), body["ledger_roots"].as_array().into_iter().flatten().map(pystr).collect());
        let writer = writer.as_object().cloned().unwrap_or_default();
        let turn = tokio::task::spawn_blocking(move || TurnFileChanges::new(&cwd, ctx, writer, ledger, &roots)).await;
        return match turn {
            Ok(turn) => {
                PROBES.lock().unwrap_or_else(std::sync::PoisonError::into_inner).insert(probe_key, Arc::new(Mutex::new(turn)));
                json!({"ok": true})
            }
            Err(err) => json!({"ok": false, "error": err.to_string()}),
        };
    }
    let Some(turn) = PROBES.lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(&probe_key).cloned() else {
        return json!({"ok": false, "error": "no such probe"});
    };
    let (body, closing) = (body.clone(), op != "event");
    let work = move || {
        let mut turn = turn.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if op == "event" {
            let mut event = body["event"].clone();
            return match turn.process(&mut event) {
                Ok(()) => json!({"ok": true, "event": event}),
                Err(err) => json!({"ok": false, "error": err}),
            };
        }
        let mut blocks = body["blocks"].as_array().cloned().unwrap_or_default();
        turn.enrich_blocks(&mut blocks);
        turn.close(body["status"].as_str().unwrap_or("done"));
        let mut entries = Map::new();
        for root in &turn.roots {
            let run = turn.journal.get_run(Path::new(root), &turn.ctx.run_id).unwrap_or(Value::Null);
            let rows: Vec<Value> = run["entries"].as_array().into_iter().flatten().map(|e| json!({"op": e["op"], "path": e["path"], "tool": e["tool"], "status": run["status"]})).collect();
            entries.insert(posix(Path::new(root)), json!(rows));
        }
        json!({"ok": true, "blocks": blocks, "entries": entries})
    };
    let reply = tokio::task::spawn_blocking(work).await.unwrap_or_else(|err| json!({"ok": false, "error": err.to_string()}));
    if closing {
        PROBES.lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(&probe_key);
    }
    reply
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_file_names_follow_pythons_lookarounds() {
        let found = |command: &str| {
            let mut out = Vec::new();
            named_paths(&json!(command), "command", &mut out);
            out
        };
        assert_eq!(found("Set-Content note.txt"), vec!["note.txt"]);
        assert_eq!(found("cat .gitignore; echo a.b\\c"), Vec::<String>::new());
        assert_eq!(found("type x.md;"), Vec::<String>::new());
        assert_eq!(found("cd sub && echo 'C:/a b/c.txt'"), vec!["C:/a b/c.txt", "sub"]);
    }

    #[test]
    fn suffix_is_pythons() {
        assert_eq!((suffix("a.txt"), suffix(".bashrc"), suffix("a."), suffix("dir.d/name")), (".txt".into(), String::new(), String::new(), String::new()));
    }
}
