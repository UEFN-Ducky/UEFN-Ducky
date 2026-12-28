//! The Verse digest tools (`tools/verse/verse.py` on `verse_digests.py`): the project's
//! `*.digest.verse` files read from disk, a declaration index per file, and the listener's
//! copies of the same tools when no digest is found.
//!
//! ponytail: no trigram index in `ducky.db` (Python's `_use_db` accelerator) and no 30 s
//! discovery memo: every call walks the two roots and scans the lines; the answers are
//! the same. Add the memo if digest calls show up in a profile.
#![allow(clippy::disallowed_methods)] // the file work runs inside spawn_blocking

use std::collections::{HashMap, HashSet};
use std::ops::{Deref, Range};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::UNIX_EPOCH;

use regex::Regex;
use serde_json::{json, Map, Value};
use sha2::{Digest as _, Sha256};

use crate::store::pyjson::{pystr, truthy};
use crate::tools::core::{arg_bool, arg_int, arg_str, error, text, tool_json, REPOS};
use crate::tools::Run;

static DECL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(\s*)([A-Za-z_][A-Za-z0-9_]*)\s*(?:<[^>]*>\s*)*:=\s*(class|module|interface|enum|struct)\b").expect("a fixed pattern"));
static CLASS_PARENT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(\s*)([A-Za-z_][A-Za-z0-9_]*)\s*(?:<[^>]*>\s*)*:=\s*class\s*\(([^)]*)\)").expect("a fixed pattern"));
static EXT_METHOD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\s*\(\s*[A-Za-z_][A-Za-z0-9_]*\s*:\s*(?:\([^)]*\)|[^()])*\)\.([A-Za-z_][A-Za-z0-9_]*)\s*<").expect("a fixed pattern"));
static QUAL_FUNC: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\s*\(/[^)]*:\)([A-Za-z_][A-Za-z0-9_]*)\s*(?:<[^>]*>\s*)*\(").expect("a fixed pattern"));
static FUNC: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(\s*)([A-Za-z_][A-Za-z0-9_]*)\s*(?:<[^>]*>\s*)*\(").expect("a fixed pattern"));
static FUNC_SIG_TAIL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\)\s*(?:<[^>]*>\s*)*:").expect("a fixed pattern"));

const KEYWORDS: [&str; 26] = [
    "if", "for", "loop", "case", "set", "var", "return", "using", "block", "race", "spawn", "branch", "defer", "then", "else", "not", "and", "or", "option", "array", "map", "tuple", "sync", "rush", "do",
    "profile",
];
const GET_API_MAX_CHARS: i64 = 24000;

const PURPOSES: [(&str, &str); 4] = [
    ("Fortnite.digest.verse", "Epic Fortnite / Creative gameplay API — devices, agents, playspace, items, characters, and related modules under /Fortnite.com."),
    ("Verse.digest.verse", "Core Verse language + SceneGraph / Simulation / SpatialMath under /Verse.org."),
    ("UnrealEngine.digest.verse", "Unreal Engine APIs exposed to Verse (math, meshes, materials helpers) under /UnrealEngine.com."),
    ("Assets.digest.verse", "This project's custom assets as Verse identifiers — materials, meshes, prefabs (P_*), and asset-generated component classes. Regenerated after a Verse build / import."),
];
const DIGESTS_HINT: &str = "Fortnite = Epic devices/gameplay; Verse = language + SceneGraph; UnrealEngine = engine APIs; Assets = this project's custom Verse-visible assets. Weapon/item *definitions* in the Content Browser use search_assets; digests are the Verse API + Verse-visible asset identifiers.";
const TYPES_HINT: &str = "Use get_verse_api(name) for full members/signatures. Weapon/item Content Browser assets → search_assets; digests cover Verse API + Verse-visible custom assets (Assets.digest).";
const NOT_FOUND_HINT: &str = "No declaration found — one search_verse_digest for free-text, or list_verse_types(name_filter=…). Two misses = the API does not exist; use the closest alternative instead of retrying variants.";

pub fn tools() -> HashMap<&'static str, Run> {
    HashMap::from([
        ("list_verse_digests", (|args, who| Box::pin(list_verse_digests(args, who))) as Run),
        ("list_verse_types", |args, who| Box::pin(list_verse_types(args, who))),
        ("list_verse_devices", |args, who| Box::pin(list_verse_devices(args, who))),
        ("search_verse_digest", |args, who| Box::pin(search_verse_digest(args, who))),
        ("get_verse_api", |args, who| Box::pin(get_verse_api(args, who))),
        ("list_verse_modules", |args, who| Box::pin(list_verse_modules(args, who))),
    ])
}

// ------------------------------------------------------------------ the index

/// `DeclEntry`: one declaration, its 1-based line and the modules around it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Decl<'a> {
    pub name: &'a str,
    pub kind: &'static str,
    pub line: usize,
    pub module: &'a str,
    pub parents: &'a str,
}

const KINDS: [&str; 7] = ["class", "module", "interface", "enum", "struct", "function", "extension_function"];

/// A [`Decl`] as it is kept: a digest has up to 40,000 of them.
struct Row {
    /// Where its name stands in the digest's text.
    name: u32,
    name_len: u32,
    line: u32,
    /// Into `Parsed::texts`.
    module: u32,
    parents: u32,
    /// Into [`KINDS`].
    kind: u8,
}

/// `DigestFile`: a digest's text (every line ends with `\n`), where its lines start, and its
/// declarations. Whichever islands hold an equal file share one of these.
pub struct Parsed {
    text: String,
    starts: Vec<u32>,
    rows: Vec<Row>,
    /// The different module paths and parents.
    texts: Vec<Box<str>>,
    /// Every declaration, by its lower-case name; equal names in the order they appear.
    by_name: Vec<u32>,
}

impl Parsed {
    fn decl(&self, i: usize) -> Decl<'_> {
        let row = &self.rows[i];
        let name = row.name as usize;
        Decl {
            name: &self.text[name..name + row.name_len as usize],
            kind: KINDS[row.kind as usize],
            line: row.line as usize,
            module: &self.texts[row.module as usize],
            parents: &self.texts[row.parents as usize],
        }
    }
    pub fn decls(&self) -> impl Iterator<Item = Decl<'_>> {
        (0..self.rows.len()).map(|i| self.decl(i))
    }
    /// The declarations with this lower-case name.
    fn named(&self, lower: &str) -> &[u32] {
        let name = |i: &u32| self.decl(*i as usize).name.to_lowercase();
        let from = self.by_name.partition_point(|i| name(i).as_str() < lower);
        let count = self.by_name[from..].iter().take_while(|i| name(i) == lower).count();
        &self.by_name[from..from + count]
    }
    fn line_count(&self) -> usize {
        self.starts.len()
    }
    /// The lines `range` as one text, line ends and all.
    fn between(&self, range: Range<usize>) -> &str {
        let at = |line: usize| self.starts.get(line).map_or(self.text.len(), |at| *at as usize);
        &self.text[at(range.start)..at(range.end)]
    }
    fn line(&self, i: usize) -> &str {
        self.between(i..i + 1)
    }
    /// About what it takes in memory.
    fn bytes(&self) -> usize {
        let texts: usize = self.texts.iter().map(|text| text.len() + 32).sum();
        self.text.capacity() + 4 * (self.starts.capacity() + self.by_name.capacity()) + self.rows.capacity() * std::mem::size_of::<Row>() + texts
    }
}

/// One island's digest: where it is, and what it holds.
pub struct Digest {
    pub path: String,
    pub mtime: f64,
    parsed: Arc<Parsed>,
}

impl Deref for Digest {
    type Target = Parsed;
    fn deref(&self) -> &Parsed {
        &self.parsed
    }
}

impl Digest {
    fn file_name(&self) -> String {
        base_name(&self.path)
    }
}

fn base_name(path: &str) -> String {
    Path::new(path).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

fn indent_of(line: &str) -> usize {
    line.chars().count() - line.trim_start().chars().count()
}

/// Python's text-mode read: universal newlines.
fn plain_text(raw: &[u8]) -> String {
    let mut text = String::with_capacity(raw.len());
    let read = String::from_utf8_lossy(raw);
    let mut chars = read.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\r' {
            text.push(c);
        } else if chars.peek() != Some(&'\n') {
            text.push('\n');
        }
    }
    text.shrink_to_fit();
    text
}

/// `_build_index`.
fn parse(text: String) -> Parsed {
    let mut starts: Vec<u32> = Vec::new();
    let mut end = 0;
    for line in text.split_inclusive('\n') {
        starts.push(end as u32); // a digest has a few MB
        end += line.len();
    }
    starts.shrink_to_fit();
    let mut texts: Vec<Box<str>> = Vec::new();
    let mut known: HashMap<Box<str>, u32> = HashMap::new();
    let mut kept = |text: String| {
        *known.entry(text.into_boxed_str()).or_insert_with_key(|text| {
            texts.push(text.clone());
            texts.len() as u32 - 1
        })
    };
    let mut rows: Vec<Row> = Vec::new();
    let mut stack: Vec<(usize, &str)> = Vec::new();
    for (i, line) in text.split_inclusive('\n').enumerate() {
        let mut parents = String::new();
        let (indent, name, kind) = if let Some(m) = DECL.captures(line) {
            let kind = m.get(3).map_or("", |kind| kind.as_str());
            if kind == "class" {
                parents = CLASS_PARENT.captures(line).map(|p| p[3].trim().to_string()).unwrap_or_default();
            }
            (m[1].chars().count(), m.get(2), kind)
        } else if let Some(m) = EXT_METHOD.captures(line) {
            (indent_of(line), m.get(1), "extension_function")
        } else if let Some(m) = QUAL_FUNC.captures(line) {
            (indent_of(line), m.get(1), "function")
        } else if let Some(m) = FUNC.captures(line).filter(|m| !KEYWORDS.contains(&&m[2]) && FUNC_SIG_TAIL.is_match(line)) {
            (indent_of(line), m.get(2), "function")
        } else {
            continue;
        };
        let (Some(name), Some(kind_at)) = (name, KINDS.iter().position(|k| *k == kind)) else { continue };
        while stack.last().is_some_and(|(at, _)| *at >= indent) {
            stack.pop();
        }
        let module = stack.iter().map(|(_, name)| *name).collect::<Vec<_>>().join(".");
        rows.push(Row {
            name: starts[i] + name.start() as u32,
            name_len: name.len() as u32,
            line: i as u32 + 1,
            module: kept(module),
            parents: kept(parents),
            kind: kind_at as u8,
        });
        if kind == "module" {
            stack.push((indent, name.as_str()));
        }
    }
    rows.shrink_to_fit();
    let mut by_name: Vec<u32> = (0..rows.len() as u32).collect();
    // Stable: equal names stay in the order they appear.
    by_name.sort_by_cached_key(|i| {
        let row = &rows[*i as usize];
        text[row.name as usize..(row.name + row.name_len) as usize].to_lowercase()
    });
    Parsed { text, starts, rows, texts, by_name }
}

/// One island's parsed digest, and the hash of its file.
struct Kept {
    digest: Arc<Digest>,
    hash: [u8; 32],
}

/// Parsed digests, least recently used first. Every island has its own files, but three of
/// the four are equal in all of them: an equal file is parsed and held once.
/// ponytail: a scan of at most [`PATHS_KEPT`] entries.
static CACHE: LazyLock<Mutex<Vec<Kept>>> = LazyLock::new(Mutex::default);
/// Different files kept: Verse, UnrealEngine, Fortnite and the newest islands' own.
const DIGESTS_KEPT: usize = 12;
/// And together at most this much (some islands' own digest has 7 MB).
const DIGESTS_MAX_BYTES: usize = 32 * 1024 * 1024;
const PATHS_KEPT: usize = 512;

/// Drop what is over the limits, the least recently used first; the newest always stays.
fn trim(kept: &mut Vec<Kept>, max_bytes: usize) {
    let (mut files, mut bytes) = (HashSet::new(), 0);
    let mut keep = vec![false; kept.len()];
    for (at, entry) in kept.iter().enumerate().rev().take(PATHS_KEPT) {
        if !files.contains(&entry.hash) {
            let size = entry.digest.bytes();
            if !files.is_empty() && (files.len() >= DIGESTS_KEPT || bytes + size > max_bytes) {
                break;
            }
            files.insert(entry.hash);
            bytes += size;
        }
        keep[at] = true;
    }
    let mut keep = keep.into_iter();
    kept.retain(|_| keep.next().unwrap_or(false));
}

/// The memory the kept digests take, for `ducky_memory_report`.
pub fn kept_bytes() -> usize {
    let Ok(kept) = CACHE.lock() else { return 0 };
    let mut seen = HashSet::new();
    kept.iter().filter(|entry| seen.insert(entry.hash)).map(|entry| entry.digest.bytes()).sum()
}

fn mtime_of(path: &Path) -> Option<f64> {
    Some(std::fs::metadata(path).ok()?.modified().ok()?.duration_since(UNIX_EPOCH).ok()?.as_secs_f64())
}

/// `load_digest`: the cached index while the file keeps its mtime.
fn load_digest(path: &str) -> Option<Arc<Digest>> {
    let p = Path::new(path);
    if !p.is_file() {
        return None;
    }
    let mtime = mtime_of(p)?;
    {
        let mut kept = CACHE.lock().ok()?;
        if let Some(at) = kept.iter().position(|entry| entry.digest.path == path && entry.digest.mtime == mtime) {
            let hit = kept.remove(at);
            let found = Arc::clone(&hit.digest);
            kept.push(hit);
            return Some(found);
        }
    }
    let raw = std::fs::read(p).ok()?;
    let hash: [u8; 32] = Sha256::digest(&raw).into();
    let equal = CACHE.lock().ok()?.iter().find(|entry| entry.hash == hash).map(|entry| Arc::clone(&entry.digest.parsed));
    let parsed = equal.unwrap_or_else(|| Arc::new(parse(plain_text(&raw))));
    drop(raw);
    let digest = Arc::new(Digest { path: path.to_string(), mtime, parsed });
    let mut kept = CACHE.lock().ok()?;
    kept.retain(|entry| entry.digest.path != path);
    kept.push(Kept { digest: Arc::clone(&digest), hash });
    trim(&mut kept, DIGESTS_MAX_BYTES);
    Some(digest)
}

// ------------------------------------------------------------------ where digests are

/// Where to look: the calling agent's project (or the open one), as resolved before the
/// blocking work.
#[derive(Clone, Default)]
pub struct Place {
    pub project_root: String,
    pub digest_path: String,
}

/// `frontend.project_kind.island_mount_name`, the part `_saved_verse_names` needs: the
/// `.uefnproject`'s root plugin, else a `.uplugin`'s stem, else the folder's name.
fn island_mount_name(root: &Path) -> String {
    let files = |dir: &Path, ext: &str| -> Vec<PathBuf> {
        let mut found: Vec<PathBuf> = std::fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| p.is_file() && p.extension().is_some_and(|x| x.eq_ignore_ascii_case(ext))).collect();
        found.sort();
        found
    };
    let project: Value = files(root, "uefnproject").first().and_then(|f| std::fs::read(f).ok()).and_then(|b| serde_json::from_slice(b.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&b)).ok()).unwrap_or_default();
    let named = || project["plugins"].as_array().into_iter().flatten().filter(|p| truthy(&p["name"]) && !pystr(&p["name"]).trim().is_empty());
    if let Some(p) = named().find(|p| truthy(&p["bIsRoot"])).or_else(|| named().next()) {
        return pystr(&p["name"]).trim().to_string();
    }
    let mut plugin_dirs: Vec<PathBuf> = std::fs::read_dir(root.join("Plugins")).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect();
    plugin_dirs.sort();
    let uplugin = files(root, "uplugin").into_iter().chain(plugin_dirs.iter().flat_map(|d| files(d, "uplugin"))).next();
    uplugin.and_then(|f| f.file_stem().map(|s| s.to_string_lossy().into_owned())).unwrap_or_else(|| base_name(&root.to_string_lossy()))
}

/// `_saved_verse_names`: the island's content mount first, then its folder's name.
fn saved_verse_names(root: &str) -> Vec<String> {
    if root.is_empty() {
        return Vec::new();
    }
    let mut names = Vec::new();
    let path = Path::new(root);
    if path.is_dir() {
        let mount = island_mount_name(path);
        if !mount.is_empty() {
            names.push(mount);
        }
    }
    let folder = base_name(root.trim_end_matches(['\\', '/']));
    if !folder.is_empty() && !names.iter().any(|n| n.to_lowercase() == folder.to_lowercase()) {
        names.push(folder);
    }
    names
}

/// `%LOCALAPPDATA%` as UEFN sees it: Wine/Proton keeps it inside its prefix on Linux.
fn local_appdata_dirs() -> Vec<PathBuf> {
    if cfg!(target_os = "linux") {
        let Ok(prefix) = crate::verse_editor::proton::find_prefix(&crate::verse_editor::proton::home()) else { return Vec::new() };
        let mut dirs: Vec<PathBuf> = std::fs::read_dir(prefix.pfx.join("drive_c").join("users"))
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.file_name() != "Public")
            .map(|e| e.path().join("AppData").join("Local"))
            .filter(|p| p.is_dir())
            .collect();
        dirs.sort();
        return dirs;
    }
    std::env::var_os("LOCALAPPDATA").or_else(|| std::env::var_os("USERPROFILE")).filter(|v| !v.is_empty()).map(PathBuf::from).into_iter().collect()
}

/// `_verse_project_dir`: `Saved/VerseProject/<name>` for the first name UEFN used.
fn verse_project_dir(root: &str) -> Option<PathBuf> {
    let names = saved_verse_names(root);
    local_appdata_dirs().into_iter().flat_map(|base| names.iter().map(move |n| base.join("UnrealEditorFortnite").join("Saved").join("VerseProject").join(n))).find(|p| p.is_dir())
}

/// Every digest-looking file under `base`, at most 6 folders below it.
fn walk(base: &Path, depth: usize, out: &mut Vec<String>) {
    let Ok(read) = std::fs::read_dir(base) else { return };
    for entry in read.flatten() {
        let Ok(kind) = entry.file_type() else { continue };
        if kind.is_dir() {
            if depth < 6 {
                walk(&entry.path(), depth + 1, out);
            }
            continue;
        }
        let low = entry.file_name().to_string_lossy().to_lowercase();
        if low.ends_with(".digest.verse") || (low.ends_with(".verse") && low.contains("digest")) {
            out.push(entry.path().to_string_lossy().into_owned());
        }
    }
}

/// `discover_digest_files`.
pub fn discover(place: &Place) -> Vec<String> {
    let dp = place.digest_path.as_str();
    if !dp.is_empty() {
        if Path::new(dp).is_file() {
            return vec![dp.to_string()];
        }
        // A bare name ("Fortnite.digest.verse") is that digest of this project.
        let want = base_name(dp.replace('\\', "/").trim_end_matches('/')).to_lowercase();
        let all = discover(&Place { project_root: place.project_root.clone(), digest_path: String::new() });
        return all.into_iter().filter(|p| base_name(p).to_lowercase() == want).collect();
    }
    let mut roots: Vec<PathBuf> = verse_project_dir(&place.project_root).into_iter().collect();
    if !place.project_root.is_empty() && Path::new(&place.project_root).is_dir() {
        let content = Path::new(&place.project_root).join("Content");
        roots.push(if content.is_dir() { content } else { PathBuf::from(&place.project_root) });
    }
    let mut found = Vec::new();
    for root in roots.iter().filter(|r| r.is_dir()) {
        walk(root, 0, &mut found);
    }
    found.sort();
    found.dedup();
    found
}

fn load_all(place: &Place) -> Vec<Arc<Digest>> {
    discover(place).iter().filter_map(|p| load_digest(p)).collect()
}

/// `_purpose_for`.
fn purpose_for(name: &str) -> &'static str {
    let low = name.to_lowercase();
    if let Some((_, blurb)) = PURPOSES.iter().find(|(k, _)| k.to_lowercase() == low) {
        return blurb;
    }
    if low.ends_with("assets.digest.verse") || low.contains("assets") {
        return PURPOSES[3].1;
    }
    "Verse digest file for this UEFN project."
}

/// `time.strftime("%Y-%m-%dT%H:%M:%S", time.localtime(at))`, by SQLite's local clock.
fn local_iso(at: f64) -> String {
    let at = at.floor() as i64;
    rusqlite::Connection::open_in_memory()
        .and_then(|c| c.query_row("SELECT strftime('%Y-%m-%dT%H:%M:%S', ?1, 'unixepoch', 'localtime')", [at], |r| r.get::<_, String>(0)))
        .unwrap_or_default()
}

// ------------------------------------------------------------------ the answers

pub fn digests_listing(place: &Place) -> Value {
    let items: Vec<Value> = load_all(place)
        .iter()
        .map(|d| {
            let mut counts = Map::new();
            for decl in d.decls() {
                let n = counts.get(decl.kind).and_then(Value::as_i64).unwrap_or(0);
                counts.insert(decl.kind.to_string(), json!(n + 1));
            }
            let name = d.file_name();
            json!({"path": d.path, "name": name, "mtime": d.mtime, "mtime_iso": local_iso(d.mtime), "purpose": purpose_for(&name),
                   "decl_counts": counts, "decl_total": d.rows.len()})
        })
        .collect();
    let count = items.len();
    json!({"digests": items, "count": count, "hint": DIGESTS_HINT})
}

pub fn search(place: &Place, query: &str, max_results: i64) -> Result<Value, String> {
    if query.trim().is_empty() {
        return Err("query must not be empty".into());
    }
    let q = query.trim().to_lowercase();
    let max = max_results.clamp(1, 500) as usize;
    let mut ranked: Vec<(u8, String, usize, Value)> = Vec::new();
    for d in load_all(place) {
        let digest = d.file_name();
        let (mut cursor, mut next) = (String::new(), 0);
        for (i, line) in d.text.split_inclusive('\n').enumerate() {
            let lineno = i + 1;
            while next < d.rows.len() && d.rows[next].line as usize <= lineno {
                let decl = d.decl(next);
                if decl.kind == "module" {
                    cursor = qualified(&decl);
                } else if !decl.module.is_empty() {
                    cursor = decl.module.to_string();
                }
                next += 1;
            }
            if !line.to_lowercase().contains(&q) {
                continue;
            }
            let name = DECL.captures(line).map(|m| m[2].to_lowercase());
            let rank = match name {
                Some(n) if n == q => 0,
                Some(n) if n.contains(&q) => 1,
                _ if line.trim_start().starts_with('#') => 2,
                _ => 3,
            };
            let item = json!({"path": d.path, "digest": digest, "line": lineno, "text": line.trim().chars().take(300).collect::<String>(), "module": cursor, "rank": rank});
            ranked.push((rank, digest.clone(), lineno, item));
        }
    }
    ranked.sort_by(|a, b| (a.0, &a.1, a.2).cmp(&(b.0, &b.1, b.2)));
    let truncated = ranked.len() > max;
    let matches: Vec<Value> = ranked.into_iter().take(max).map(|r| r.3).collect();
    let count = matches.len();
    Ok(json!({"query": query, "matches": matches, "count": count, "truncated": truncated}))
}

fn chars_take(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

pub fn api(place: &Place, name: &str, max_chars: i64) -> Result<Value, String> {
    let q = name.trim();
    if q.is_empty() {
        return Err("name must not be empty".into());
    }
    let max = max_chars.clamp(1000, GET_API_MAX_CHARS) as usize;
    let digests = load_all(place);
    let lower = q.to_lowercase();
    let (mut blocks, mut total) = (Vec::new(), 0usize);
    for d in &digests {
        for &idx in d.named(&lower) {
            let decl = d.decl(idx as usize);
            let i = decl.line - 1;
            let indent = indent_of(d.line(i));
            let mut start = i;
            while start > 0 {
                let prev = d.line(start - 1).trim();
                if prev.starts_with('#') || prev.starts_with('@') {
                    start -= 1;
                } else {
                    break;
                }
            }
            let mut end = i + 1;
            if !matches!(decl.kind, "extension_function" | "function") {
                while end < d.line_count() {
                    let next = d.line(end);
                    if !next.trim().is_empty() && indent_of(next) <= indent {
                        break;
                    }
                    end += 1;
                }
            }
            let mut body = d.between(start..end).trim_end().to_string();
            if total + body.chars().count() > max {
                body = chars_take(&body, max.saturating_sub(total)) + "\n# ... (truncated)";
            }
            total += body.chars().count();
            blocks.push(json!({"digest": d.file_name(), "path": d.path, "line": decl.line, "kind": decl.kind, "module": decl.module, "definition": body}));
            if total >= max {
                let count = blocks.len();
                return Ok(json!({"name": q, "matches": blocks, "count": count, "truncated": true}));
            }
        }
    }
    if !blocks.is_empty() {
        let count = blocks.len();
        return Ok(json!({"name": q, "matches": blocks, "count": count, "truncated": false}));
    }
    let mut suggestions: Vec<String> = Vec::new();
    if lower.chars().count() >= 3 {
        for d in &digests {
            let mut seen: HashSet<String> = HashSet::new();
            for decl in d.decls() {
                let key = decl.name.to_lowercase();
                if !(lower.contains(&key) && key.chars().count() >= 3 || key.contains(&lower)) || !seen.insert(key) {
                    continue; // not near, or a name (in any case) this digest had before
                }
                if !suggestions.iter().any(|have| have == decl.name) {
                    suggestions.push(decl.name.to_string());
                }
            }
        }
        suggestions.sort_by_key(|a| (a.chars().count(), a.to_lowercase()));
    }
    let mut out = Map::new();
    out.insert("name".into(), json!(q));
    out.insert("matches".into(), json!([]));
    out.insert("count".into(), json!(0));
    if suggestions.is_empty() {
        out.insert("hint".into(), json!(NOT_FOUND_HINT));
    } else {
        suggestions.truncate(10);
        let hint = format!("No exact declaration for '{q}'. Closest digest names: {}. Re-call get_verse_api with ONE exact name from this list — do not free-text search these.", suggestions.join(", "));
        out.insert("suggestions".into(), json!(suggestions));
        out.insert("hint".into(), json!(hint));
    }
    Ok(Value::Object(out))
}

fn qualified(decl: &Decl) -> String {
    if decl.module.is_empty() {
        decl.name.to_string()
    } else {
        format!("{}.{}", decl.module, decl.name)
    }
}

pub fn modules(place: &Place) -> Value {
    let rows: Vec<Value> = load_all(place)
        .iter()
        .flat_map(|d| {
            let digest = d.file_name();
            d.decls().filter(|x| x.kind == "module").map(move |x| json!({"module": qualified(&x), "line": x.line, "digest": digest})).collect::<Vec<_>>()
        })
        .collect();
    let count = rows.len();
    json!({"modules": rows, "count": count})
}

pub fn types(place: &Place, kind: &str, digest: &str, name_filter: &str, offset: i64, limit: i64) -> Value {
    let (kind, digest, filt) = (kind.trim().to_lowercase(), digest.trim().to_lowercase(), name_filter.trim().to_lowercase());
    let (offset, limit) = (offset.max(0) as usize, limit.clamp(1, 1000) as usize);
    let mut rows: Vec<Value> = Vec::new();
    for d in load_all(place) {
        let base = d.file_name();
        if !digest.is_empty() && !base.to_lowercase().contains(&digest) {
            continue;
        }
        for decl in d.decls().filter(|x| (kind.is_empty() || x.kind == kind) && (filt.is_empty() || x.name.to_lowercase().contains(&filt))) {
            rows.push(json!({"name": decl.name, "kind": decl.kind, "module": decl.module, "parents": decl.parents, "line": decl.line, "digest": base, "path": d.path}));
        }
    }
    let total = rows.len();
    let page: Vec<Value> = rows.into_iter().skip(offset).take(limit).collect();
    let count = page.len();
    let mut out = Map::new();
    out.insert("types".into(), Value::Array(page));
    out.insert("count".into(), json!(count));
    out.insert("total".into(), json!(total));
    out.insert("offset".into(), json!(offset));
    out.insert("limit".into(), json!(limit));
    out.insert("truncated".into(), json!(offset + count < total));
    out.insert("hint".into(), json!(TYPES_HINT));
    Value::Object(out)
}

pub fn devices(place: &Place) -> Value {
    let mut details: Vec<(String, Value)> = Vec::new();
    let mut paths = Vec::new();
    for d in load_all(place) {
        paths.push(d.path.clone());
        for decl in d.decls().filter(|x| x.kind == "class") {
            let parents = decl.parents.to_lowercase();
            if decl.name.to_lowercase().ends_with("_device") || parents.contains("device") {
                details.push((decl.name.to_lowercase(), json!({"name": decl.name, "module": decl.module, "parents": decl.parents, "line": decl.line, "digest": d.file_name()})));
            }
        }
    }
    details.sort_by(|a, b| a.0.cmp(&b.0));
    let names: Vec<Value> = details.iter().map(|(_, v)| v["name"].clone()).collect();
    let count = names.len();
    json!({"devices": names, "details": details.into_iter().map(|(_, v)| v).collect::<Vec<_>>(), "count": count, "digest_paths": paths})
}

// ------------------------------------------------------------------ the tools

/// `current_project_root`: the calling agent's project, else the one open in Ducky.
async fn place_of(who: &Value, args: &Value) -> Place {
    let mut root = who["project_root"].as_str().map(str::trim).unwrap_or_default().to_string();
    if root.is_empty() {
        if let Ok(repo) = REPOS.settings().await {
            root = repo.load_fields().await.unwrap_or_default().get("uefn_project_root").map(pystr).unwrap_or_default().trim().to_string();
        }
    }
    if !root.is_empty() {
        root = crate::files::paths::real_path(Path::new(&root)).to_string_lossy().into_owned();
    }
    Place { project_root: root, digest_path: arg_str(args, "digest_path") }
}

fn int_or(args: &Value, name: &str, default: i64) -> Result<i64, String> {
    if args.get(name).is_some_and(|v| !v.is_null()) {
        arg_int(args, name)
    } else {
        Ok(default)
    }
}

async fn blocking<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> Result<T, String> {
    tokio::task::spawn_blocking(work).await.map_err(|_| "the digest work stopped".to_string())
}

fn answer(tool: &str, out: Result<Value, String>, args: &Value) -> Value {
    match out {
        Ok(v) => text(tool_json(&v, arg_bool(args, "pretty"))),
        Err(e) => error(tool, e),
    }
}

/// `_local_or_listener`: the digests on disk; with none (or when reading them failed) the
/// UEFN listener's copy of the tool.
async fn local_or_listener(tool: &'static str, args: Value, who: Value, params: Value, work: fn(&Place, &Value) -> Result<Value, String>) -> Value {
    let place = place_of(&who, &args).await;
    let a = args.clone();
    let local = blocking(move || if discover(&place).is_empty() { None } else { work(&place, &a).ok() }).await.ok().flatten();
    if let Some(v) = local {
        return text(tool_json(&v, arg_bool(&args, "pretty")));
    }
    let sent = crate::bridge::listener::listener().send(&arg_str(&who, "conv_id"), tool, &params, crate::bridge::listener::REQUEST_TIMEOUT_S).await;
    answer(tool, sent.map_err(|e| e.message().to_string()), &args)
}

async fn list_verse_digests(args: Value, who: Value) -> Value {
    let place = Place { digest_path: String::new(), ..place_of(&who, &args).await };
    answer("list_verse_digests", blocking(move || digests_listing(&place)).await, &args)
}

async fn list_verse_types(args: Value, who: Value) -> Value {
    let place = place_of(&who, &args).await;
    let out = async {
        let (offset, limit) = (int_or(&args, "offset", 0)?, int_or(&args, "limit", 200)?);
        let (kind, digest, filt) = (arg_str(&args, "kind"), arg_str(&args, "digest"), arg_str(&args, "name_filter"));
        blocking(move || types(&place, &kind, &digest, &filt, offset, limit)).await
    };
    answer("list_verse_types", out.await, &args)
}

async fn list_verse_devices(args: Value, who: Value) -> Value {
    let params = json!({"digest_path": arg_str(&args, "digest_path")});
    local_or_listener("list_verse_devices", args, who, params, |place, _| Ok(devices(place))).await
}

async fn search_verse_digest(args: Value, who: Value) -> Value {
    let max = match int_or(&args, "max_results", 50) {
        Ok(n) => n,
        Err(e) => return error("search_verse_digest", e),
    };
    let params = json!({"query": arg_str(&args, "query"), "digest_path": arg_str(&args, "digest_path"), "max_results": max});
    local_or_listener("search_verse_digest", args, who, params, |place, a| search(place, &arg_str(a, "query"), int_or(a, "max_results", 50)?)).await
}

async fn get_verse_api(args: Value, who: Value) -> Value {
    let max = match int_or(&args, "max_chars", GET_API_MAX_CHARS) {
        Ok(n) => n,
        Err(e) => return error("get_verse_api", e),
    };
    let params = json!({"name": arg_str(&args, "name"), "digest_path": arg_str(&args, "digest_path"), "max_chars": max});
    local_or_listener("get_verse_api", args, who, params, |place, a| api(place, &arg_str(a, "name"), int_or(a, "max_chars", GET_API_MAX_CHARS)?)).await
}

async fn list_verse_modules(args: Value, who: Value) -> Value {
    let params = json!({"digest_path": arg_str(&args, "digest_path")});
    local_or_listener("list_verse_modules", args, who, params, |place, _| Ok(modules(place))).await
}

#[cfg(test)]
mod tests {
    use super::*;

    const DIGEST: &str = concat!(
        "# The Fortnite module.\n",
        "Fortnite := module:\n",
        "    # A device that does things.\n",
        "    @editable\n",
        "    button_device<public> := class<concrete>(creative_device):\n",
        "        # Fires when pressed.\n",
        "        InteractedWithEvent<public>:listenable(agent) = external {}\n",
        "        Enable<public>():void = external {}\n",
        "\n",
        "    Devices := module:\n",
        "        timer_thing<public> := class(device_base):\n",
        "            Start<public>(Agent:agent)<transacts>:void = external {}\n",
        "    (Agent:agent).GetFortCharacter<public>()<transacts><decides>:fort_character = external {}\n",
        "    (/UnrealEngine.com/Temporary/SpatialMath:)Distance<public>(V1:vector3, V2:vector3)<reads>:float = external {}\n",
        "    if (X):\n",
        "color := enum:\n",
        "    Red\n",
    );

    fn digest() -> Parsed {
        parse(plain_text(DIGEST.as_bytes()))
    }

    #[test]
    fn declarations_and_their_modules() {
        let d = digest();
        let seen: Vec<(&str, &str, usize, &str, &str)> = d.decls().map(|x| (x.name, x.kind, x.line, x.module, x.parents)).collect();
        assert_eq!(
            seen,
            vec![
                ("Fortnite", "module", 2, "", ""),
                // `class<concrete>(...)`: Python's parent pattern wants `class(` right away.
                ("button_device", "class", 5, "Fortnite", ""),
                ("Enable", "function", 8, "Fortnite", ""),
                ("Devices", "module", 10, "Fortnite", ""),
                ("timer_thing", "class", 11, "Fortnite.Devices", "device_base"),
                ("Start", "function", 12, "Fortnite.Devices", ""),
                ("GetFortCharacter", "extension_function", 13, "Fortnite", ""),
                ("Distance", "function", 14, "Fortnite", ""),
                ("color", "enum", 16, "", ""),
            ]
        );
    }

    #[test]
    fn names_are_found_in_any_case_and_in_their_order() {
        let d = parse(plain_text(b"b := class:\nThing := class:\na := class:\nthing := struct:\nTHING(X:int):void\nz\xc3\xa4 := 1\n"));
        let lines = |lower: &str| d.named(lower).iter().map(|i| d.decl(*i as usize).line).collect::<Vec<_>>();
        assert_eq!((lines("thing"), lines("a"), lines("b")), (vec![2, 4, 5], vec![3], vec![1]));
        assert!(lines("").is_empty() && lines("thin").is_empty() && lines("zz").is_empty());
    }

    #[test]
    fn search_api_and_devices_on_a_file() {
        let dir = std::env::temp_dir().join(format!("ducky-digest-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("a temp dir");
        let path = dir.join("Fortnite.digest.verse");
        std::fs::write(&path, DIGEST).expect("written");
        let place = Place { project_root: String::new(), digest_path: path.to_string_lossy().into_owned() };

        let found = search(&place, "Timer_Thing", 50).expect("searched");
        assert_eq!(found["count"], json!(1));
        assert_eq!(found["matches"][0]["rank"], json!(0));
        assert_eq!(found["matches"][0]["module"], json!("Fortnite.Devices"));
        let docs = search(&place, "device", 2).expect("searched");
        assert_eq!(docs["truncated"], json!(true));
        assert_eq!(docs["matches"][0]["line"], json!(5));
        assert!(search(&place, "  ", 5).is_err());

        let block = api(&place, "button_device", 24000).expect("found");
        let def = block["matches"][0]["definition"].as_str().unwrap_or_default().to_string();
        assert!(def.starts_with("    # A device that does things.\n    @editable\n    button_device"));
        assert!(def.ends_with("Enable<public>():void = external {}"));
        let near = api(&place, "timer", 24000).expect("answered");
        assert_eq!(near["suggestions"], json!(["timer_thing"]));
        assert_eq!(api(&place, "zz", 24000).expect("answered")["hint"], json!(NOT_FOUND_HINT));

        assert_eq!(devices(&place)["devices"], json!(["button_device", "timer_thing"]));
        assert_eq!(modules(&place)["modules"][1], json!({"module": "Fortnite.Devices", "line": 10, "digest": "Fortnite.digest.verse"}));
        let page = types(&place, "CLASS", "fort", "", 1, 1);
        assert_eq!((page["total"].clone(), page["truncated"].clone(), page["types"][0]["name"].clone()), (json!(2), json!(false), json!("timer_thing")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_the_newest_islands_digests_stay_parsed() {
        let dir = std::env::temp_dir().join(format!("ducky-digest-cap-{}", std::process::id()));
        let paths: Vec<String> = (0..DIGESTS_KEPT + 3)
            .map(|n| {
                let island = dir.join(format!("island{n}"));
                std::fs::create_dir_all(&island).expect("a temp dir");
                let path = island.join("Assets.digest.verse");
                std::fs::write(&path, format!("{DIGEST}# island {n}\n")).expect("written");
                path.to_string_lossy().into_owned()
            })
            .collect();
        for path in &paths[..DIGESTS_KEPT + 2] {
            assert!(load_digest(path).is_some());
        }
        // The oldest one kept, read again, is the newest: the next island pushes out the one after it.
        // (Other tests load digests at the same time: they only push out more of the oldest.)
        assert!(load_digest(&paths[2]).is_some());
        assert!(load_digest(&paths[DIGESTS_KEPT + 2]).is_some());
        let kept: Vec<String> = CACHE.lock().expect("the cache").iter().map(|entry| entry.digest.path.clone()).collect();
        assert!(kept.contains(&paths[2]));
        assert!(!kept.contains(&paths[0]) && !kept.contains(&paths[1]) && !kept.contains(&paths[3]));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn lines_keep_python_newlines() {
        let d = parse(plain_text(b"a\r\nb\rc"));
        assert_eq!((0..d.line_count()).map(|i| d.line(i)).collect::<Vec<_>>(), ["a\n", "b\n", "c"]);
        assert_eq!((d.between(1..3), d.between(3..3)), ("b\nc", ""));
        assert_eq!(parse(String::new()).line_count(), 0);
    }

    #[test]
    fn equal_files_of_many_islands_are_held_once() {
        let dir = std::env::temp_dir().join(format!("ducky-digest-equal-{}", std::process::id()));
        let text = format!("{DIGEST}# equal in every island\n");
        let digests: Vec<Arc<Digest>> = (0..64)
            .map(|n| {
                let island = dir.join(format!("island{n}"));
                std::fs::create_dir_all(&island).expect("a temp dir");
                let path = island.join("Fortnite.digest.verse");
                std::fs::write(&path, &text).expect("written");
                load_digest(&path.to_string_lossy()).expect("loaded")
            })
            .collect();
        let shared = digests.windows(2).filter(|pair| Arc::ptr_eq(&pair[0].parsed, &pair[1].parsed)).count();
        // Another test may push the file out in between: then it is parsed once more.
        assert!(shared >= 60, "{shared} of 63 shared");
        assert!(digests[0].path != digests[63].path && digests[0].file_name() == digests[63].file_name());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_kept_digests_stay_under_their_bytes() {
        let entry = |n: u8, lines: usize| {
            let parsed = Arc::new(parse(format!("thing_{n}<public> := class:\n").repeat(lines)));
            Kept { digest: Arc::new(Digest { path: format!("{n}"), mtime: 0.0, parsed }), hash: [n; 32] }
        };
        let one = entry(0, 1000).digest.bytes();
        let mut kept: Vec<Kept> = (0..6).map(|n| entry(n, 1000)).collect();
        trim(&mut kept, 3 * one + one / 2);
        assert_eq!(kept.iter().map(|entry| entry.digest.path.as_str()).collect::<Vec<_>>(), ["3", "4", "5"]);
        kept.push(entry(9, 9000));
        trim(&mut kept, one);
        assert_eq!(kept.len(), 1, "one over the limit alone still answers");
    }

    #[test]
    fn a_digest_takes_less_than_half_of_a_text_per_line() {
        let text: String = (0..20_000).map(|n| format!("        Property{n}<public>:?float = external {{}}\n        SetValue{n}<public>(Value:float):void = external {{}}\n")).collect();
        // What it was: a String per line (24 bytes, its text, about 16 of the heap's own), four per
        // declaration, and the lower-case name twice.
        let before: usize = text.split_inclusive('\n').map(|line| 40 + line.len()).sum::<usize>()
            + parse(text.clone()).decls().map(|d| 3 * 24 + 16 + 40 + 2 * (40 + d.name.len()) + 48 + d.module.len()).sum::<usize>();
        let now = parse(text).bytes();
        assert!(now * 2 < before, "{now} of {before}");
    }

    #[test]
    fn purposes_by_name() {
        assert!(purpose_for("fortnite.digest.verse").starts_with("Epic Fortnite"));
        assert!(purpose_for("Smash-Assets.digest.verse").starts_with("This project's"));
        assert_eq!(purpose_for("Other.digest.verse"), "Verse digest file for this UEFN project.");
    }
}
