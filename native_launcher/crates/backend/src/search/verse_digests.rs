//! The Verse digest tools (`tools/verse/verse.py` on `verse_digests.py`): the project's
//! `*.digest.verse` files read from disk, a declaration index per file, and the listener's
//! copies of the same tools when no digest is found.
//!
//! ponytail: no trigram index in `ducky.db` (Python's `_use_db` accelerator) and no 30 s
//! discovery memo: every call walks the two roots and scans the lines; the answers are
//! the same. Add the memo if digest calls show up in a profile.
#![allow(clippy::disallowed_methods)] // the file work runs inside spawn_blocking

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::UNIX_EPOCH;

use regex::Regex;
use serde_json::{json, Map, Value};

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
#[derive(Clone, Debug, PartialEq)]
pub struct Decl {
    pub name: String,
    pub kind: &'static str,
    pub line: usize,
    pub module: String,
    pub parents: String,
}

/// `DigestFile`: a digest's lines (with their `\n`) and its declarations.
pub struct Digest {
    pub path: String,
    pub mtime: f64,
    pub lines: Vec<String>,
    pub decls: Vec<Decl>,
    /// lower-case name → indices into `decls`, names in the order they first appear.
    pub by_name: Vec<(String, Vec<usize>)>,
    at: HashMap<String, usize>,
}

impl Digest {
    fn named(&self, lower: &str) -> &[usize] {
        self.at.get(lower).map_or(&[][..], |&i| self.by_name[i].1.as_slice())
    }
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

/// Python's text-mode `readlines()`: universal newlines, each line keeps its `\n`.
pub fn split_lines(raw: &[u8]) -> Vec<String> {
    let text = String::from_utf8_lossy(raw).replace("\r\n", "\n").replace('\r', "\n");
    text.split_inclusive('\n').map(str::to_string).collect()
}

/// `_build_index`.
pub fn build_index(path: &str, mtime: f64, lines: Vec<String>) -> Digest {
    let mut decls: Vec<Decl> = Vec::new();
    let mut stack: Vec<(usize, String)> = Vec::new();
    let push = |decls: &mut Vec<Decl>, stack: &mut Vec<(usize, String)>, indent: usize, name: &str, kind: &'static str, line: usize, parents: String| {
        while stack.last().is_some_and(|(i, _)| *i >= indent) {
            stack.pop();
        }
        let module = stack.iter().map(|(_, n)| n.as_str()).collect::<Vec<_>>().join(".");
        decls.push(Decl { name: name.to_string(), kind, line, module, parents });
        if kind == "module" {
            stack.push((indent, name.to_string()));
        }
    };
    for (i, line) in lines.iter().enumerate() {
        if let Some(m) = DECL.captures(line) {
            let kind: &'static str = match &m[3] {
                "class" => "class",
                "module" => "module",
                "interface" => "interface",
                "enum" => "enum",
                _ => "struct",
            };
            let parents = if kind == "class" { CLASS_PARENT.captures(line).map(|p| p[3].trim().to_string()).unwrap_or_default() } else { String::new() };
            push(&mut decls, &mut stack, m[1].chars().count(), &m[2], kind, i + 1, parents);
            continue;
        }
        let found = if let Some(em) = EXT_METHOD.captures(line) {
            Some((em[1].to_string(), "extension_function"))
        } else if let Some(qm) = QUAL_FUNC.captures(line) {
            Some((qm[1].to_string(), "function"))
        } else {
            FUNC.captures(line).filter(|fm| !KEYWORDS.contains(&&fm[2]) && FUNC_SIG_TAIL.is_match(line)).map(|fm| (fm[2].to_string(), "function"))
        };
        if let Some((name, kind)) = found {
            push(&mut decls, &mut stack, indent_of(line), &name, kind, i + 1, String::new());
        }
    }
    let (mut by_name, mut at): (Vec<(String, Vec<usize>)>, HashMap<String, usize>) = (Vec::new(), HashMap::new());
    for (idx, d) in decls.iter().enumerate() {
        let key = d.name.to_lowercase();
        match at.get(&key) {
            Some(&slot) => by_name[slot].1.push(idx),
            None => {
                at.insert(key.clone(), by_name.len());
                by_name.push((key, vec![idx]));
            }
        }
    }
    Digest { path: path.to_string(), mtime, lines, decls, by_name, at }
}

/// Parsed digests, least recently used first. Each holds its whole file as lines plus its
/// declarations, and every island has its own copies: until Dec 10 2026 every island an
/// agent looked up stayed for the whole run.
/// ponytail: a scan of at most [`DIGESTS_KEPT`] entries.
static CACHE: LazyLock<Mutex<Vec<(String, Arc<Digest>)>>> = LazyLock::new(Mutex::default);
/// Two islands' digests (Verse, UnrealEngine, Fortnite and each island's own).
const DIGESTS_KEPT: usize = 12;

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
        if let Some(at) = kept.iter().position(|(key, d)| key == path && d.mtime == mtime) {
            let hit = kept.remove(at);
            let found = Arc::clone(&hit.1);
            kept.push(hit);
            return Some(found);
        }
    }
    let built = Arc::new(build_index(path, mtime, split_lines(&std::fs::read(p).ok()?)));
    let mut kept = CACHE.lock().ok()?;
    kept.retain(|(key, _)| key != path);
    kept.push((path.to_string(), Arc::clone(&built)));
    let over = kept.len().saturating_sub(DIGESTS_KEPT);
    kept.drain(..over);
    Some(built)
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
            for decl in &d.decls {
                let n = counts.get(decl.kind).and_then(Value::as_i64).unwrap_or(0);
                counts.insert(decl.kind.to_string(), json!(n + 1));
            }
            let name = d.file_name();
            json!({"path": d.path, "name": name, "mtime": d.mtime, "mtime_iso": local_iso(d.mtime), "purpose": purpose_for(&name),
                   "decl_counts": counts, "decl_total": d.decls.len()})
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
        for (i, line) in d.lines.iter().enumerate() {
            let lineno = i + 1;
            while next < d.decls.len() && d.decls[next].line <= lineno {
                let decl = &d.decls[next];
                if decl.kind == "module" {
                    cursor = if decl.module.is_empty() { decl.name.clone() } else { format!("{}.{}", decl.module, decl.name) };
                } else if !decl.module.is_empty() {
                    cursor = decl.module.clone();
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
            let decl = &d.decls[idx];
            let i = decl.line - 1;
            let indent = indent_of(&d.lines[i]);
            let mut start = i;
            while start > 0 {
                let prev = d.lines[start - 1].trim();
                if prev.starts_with('#') || prev.starts_with('@') {
                    start -= 1;
                } else {
                    break;
                }
            }
            let mut end = i + 1;
            if !matches!(decl.kind, "extension_function" | "function") {
                while end < d.lines.len() {
                    let next = &d.lines[end];
                    if !next.trim().is_empty() && indent_of(next) <= indent {
                        break;
                    }
                    end += 1;
                }
            }
            let mut body = d.lines[start..end].concat().trim_end().to_string();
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
            for (key, idxs) in &d.by_name {
                if lower.contains(key.as_str()) && key.chars().count() >= 3 || key.contains(&lower) {
                    let nm = &d.decls[idxs[0]].name;
                    if !suggestions.contains(nm) {
                        suggestions.push(nm.clone());
                    }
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
        decl.name.clone()
    } else {
        format!("{}.{}", decl.module, decl.name)
    }
}

pub fn modules(place: &Place) -> Value {
    let rows: Vec<Value> = load_all(place)
        .iter()
        .flat_map(|d| {
            let digest = d.file_name();
            d.decls.iter().filter(|x| x.kind == "module").map(move |x| json!({"module": qualified(x), "line": x.line, "digest": digest})).collect::<Vec<_>>()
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
        for decl in d.decls.iter().filter(|x| (kind.is_empty() || x.kind == kind) && (filt.is_empty() || x.name.to_lowercase().contains(&filt))) {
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
        for decl in d.decls.iter().filter(|x| x.kind == "class") {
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

    fn digest() -> Digest {
        build_index("Fortnite.digest.verse", 1.0, split_lines(DIGEST.as_bytes()))
    }

    #[test]
    fn declarations_and_their_modules() {
        let d = digest();
        let seen: Vec<(&str, &str, usize, &str, &str)> = d.decls.iter().map(|x| (x.name.as_str(), x.kind, x.line, x.module.as_str(), x.parents.as_str())).collect();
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
                let path = island.join("Fortnite.digest.verse");
                std::fs::write(&path, DIGEST).expect("written");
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
        let kept: Vec<String> = CACHE.lock().expect("the cache").iter().map(|(key, _)| key.clone()).collect();
        assert!(kept.len() <= DIGESTS_KEPT);
        assert!(kept.contains(&paths[2]));
        assert!(!kept.contains(&paths[0]) && !kept.contains(&paths[1]) && !kept.contains(&paths[3]));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn lines_keep_python_newlines() {
        assert_eq!(split_lines(b"a\r\nb\rc"), vec!["a\n", "b\n", "c"]);
    }

    #[test]
    fn purposes_by_name() {
        assert!(purpose_for("fortnite.digest.verse").starts_with("Epic Fortnite"));
        assert!(purpose_for("Smash-Assets.digest.verse").starts_with("This project's"));
        assert_eq!(purpose_for("Other.digest.verse"), "Verse digest file for this UEFN project.");
    }
}
