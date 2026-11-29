//! Search in Files (`workspace_search.py`): every text file of the Content pane, the
//! chats, project memory, the change ledger and file history; and replace in files.
//!
//! Panel methods: `search_workspace`, `replace_workspace`.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use regex::{NoExpand, Regex, RegexBuilder};
use serde_json::{json, Map, Value};

use crate::api::file_kinds::{classify, should_show_dot_entry, stem_suffix};
use crate::api::project_paths::{project_root_path, relative, resolve, text, Known, FOLDER};
use crate::api::{Api, Method, Reach};
use crate::store::plans::ONE_LIST_PROJECT;
use crate::store::projects;
use crate::store::pyjson::{int, pystr, truthy};

type Fields = Map<String, Value>;

pub fn methods() -> HashMap<&'static str, Method> {
    HashMap::from([
        ("search_workspace", Method { run: |api, args| Box::pin(search_workspace(api, args)), reach: Reach::Anyone }),
        ("replace_workspace", Method { run: |api, args| Box::pin(replace_workspace(api, args)), reach: Reach::Anyone }),
    ])
}

// --------------------------------------------------------------------------- matching

static SEPARATORS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[\s_/.\-]+").expect("separator pattern"));

fn tokens(query: &str) -> Vec<String> {
    SEPARATORS.split(query.trim()).filter(|t| !t.is_empty()).map(str::to_lowercase).collect()
}

fn fold(text: &str) -> String {
    SEPARATORS.replace_all(&text.to_lowercase(), " ").into_owned()
}

/// True when every query token appears in the folded haystack (spaces = `_`).
pub fn tokens_match(query: &str, parts: &[&str]) -> bool {
    let toks = tokens(query);
    let hay = fold(&parts.join(" "));
    !toks.is_empty() && toks.iter().all(|t| hay.contains(t.as_str()))
}

/// `re.escape(query)`, `\b…\b` for a whole word, IGNORECASE unless case-sensitive.
fn matcher(query: &str, case_sensitive: bool, whole_word: bool) -> Regex {
    let escaped = regex::escape(query.trim());
    let pattern = if whole_word { format!(r"\b{escaped}\b") } else { escaped };
    RegexBuilder::new(&pattern).case_insensitive(!case_sensitive).build().expect("an escaped pattern compiles")
}

/// `_preview`: 40 characters before the match and 60 after, at most 140, `…` where cut.
/// Offsets count characters, as Python's do.
fn preview(text: &str, start_byte: usize, end_byte: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    let m_start = text[..start_byte].chars().count();
    let m_end = m_start + text[start_byte..end_byte].chars().count();
    let start = m_start.saturating_sub(40);
    let end = (m_end + 60).min(chars.len());
    let mut snippet: String = chars[start..end].iter().collect();
    if start > 0 {
        snippet.insert(0, '…');
    }
    if end < chars.len() {
        snippet.push('…');
    }
    if snippet.chars().count() > 140 {
        snippet = snippet.chars().take(139).chain(['…']).collect();
    }
    snippet
}

fn first_chars(text: &str, n: usize) -> String {
    text.chars().take(n).collect()
}

/// `str.splitlines()`.
fn lines(text: &str) -> Vec<&str> {
    const BREAKS: &[char] = &['\n', '\r', '\x0b', '\x0c', '\x1c', '\x1d', '\x1e', '\u{85}', '\u{2028}', '\u{2029}'];
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(at) = rest.find(BREAKS) {
        out.push(&rest[..at]);
        let skip = if rest[at..].starts_with("\r\n") { 2 } else { rest[at..].chars().next().map_or(1, char::len_utf8) };
        rest = &rest[at + skip..];
    }
    if !rest.is_empty() {
        out.push(rest);
    }
    out
}

fn line_hits(text: &str, m: &Regex, max: usize) -> Vec<Value> {
    let mut hits = Vec::new();
    for (index, line) in lines(text).into_iter().enumerate() {
        for found in m.find_iter(line) {
            let column = line[..found.start()].chars().count() + 1;
            hits.push(json!({"line": index + 1, "column": column, "preview": preview(line, found.start(), found.end())}));
            if hits.len() >= max {
                return hits;
            }
        }
    }
    hits
}

/// A `re.sub` replacement template: `\\`, `\n`, `\t`… and `\g<0>` (the match) are read as
/// Python reads them.
/// ponytail: Python refuses other letter escapes and numbered groups (the pattern has
/// none); here they stay as typed.
fn template(replacement: &str) -> (String, bool) {
    let mut out = String::new();
    let mut whole = false;
    let mut chars = replacement.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.peek().copied() {
            Some(e @ ('\\' | 'n' | 't' | 'r' | 'a' | 'b' | 'f' | 'v')) => {
                chars.next();
                out.push(match e {
                    'n' => '\n',
                    't' => '\t',
                    'r' => '\r',
                    'a' => '\x07',
                    'b' => '\x08',
                    'f' => '\x0c',
                    'v' => '\x0b',
                    other => other,
                });
            }
            Some('g') if replacement.contains(r"\g<0>") => {
                // `\g<0>`: marked here, put back by the caller.
                let rest: String = chars.clone().take(4).collect();
                if rest == "g<0>" {
                    for _ in 0..4 {
                        chars.next();
                    }
                    out.push('\u{0}');
                    whole = true;
                } else {
                    out.push('\\');
                }
            }
            _ => out.push('\\'),
        }
    }
    (out, whole)
}

fn substitute(m: &Regex, text: &str, replacement: &str) -> (String, usize) {
    let count = m.find_iter(text).count();
    if count == 0 {
        return (text.to_string(), 0);
    }
    let (with, whole) = template(replacement);
    let new = if whole { m.replace_all(text, |c: &regex::Captures| with.replace('\u{0}', &c[0])).into_owned() } else { m.replace_all(text, NoExpand(&with)).into_owned() };
    (new, count)
}

// --------------------------------------------------------------------------- disk

const SKIP_DIRS: &[&str] = &[".git", ".svn", "__pycache__", "node_modules", ".vite", "dist", "Intermediate", "Saved", "DerivedDataCache", "Binaries"];
const HIDDEN_DIRS: &[&str] = &["__ExternalActors__", "__ExternalObjects__", "Collections", "Developers"];
const FOLDER_NEVER: &[&str] = &[".git", ".svn", ".hg"];
const FOLDER_HIDDEN_DIRS: &[&str] =
    &["node_modules", "__pycache__", ".venv", "venv", ".mypy_cache", ".pytest_cache", ".ruff_cache", ".vite", ".next", ".turbo", ".gradle"];

/// `_content_tree_filter`: the names the Content pane lists.
/// ponytail: the same rules as `api::project_files::disk::Tree::shows`, which is private
/// to that module; this goes once it is exported.
fn shows(folder: bool, name: &str, is_dir: bool, show_hidden: bool) -> bool {
    let dot_hidden = |show_hidden: bool| name.starts_with('.') && !should_show_dot_entry(name, is_dir, show_hidden);
    if folder {
        return !FOLDER_NEVER.contains(&name) && (show_hidden || !(dot_hidden(false) || (is_dir && FOLDER_HIDDEN_DIRS.contains(&name))));
    }
    let workspace = !dot_hidden(show_hidden) && !(is_dir && SKIP_DIRS.contains(&name));
    let uefns_own = if is_dir {
        HIDDEN_DIRS.contains(&name)
    } else {
        let (stem, suffix) = stem_suffix(name);
        name == "GameFeatureData.uasset" || suffix.eq_ignore_ascii_case(".umap") || stem.contains("_Default")
    };
    workspace && (show_hidden || !uefns_own)
}

/// The open project's searchable files.
struct Disk {
    root: PathBuf,
    content: PathBuf,
    folder: bool,
    show_hidden: bool,
}

/// `_project_root` and `_content_dir`.
#[allow(clippy::disallowed_methods)] // called inside spawn_blocking
fn open_disk(setting: &str, show_hidden: bool, known: &Known) -> Result<Disk, String> {
    if setting.trim().is_empty() {
        return Err("No project selected.".into());
    }
    let root = resolve(&project_root_path(setting)?);
    let folder = known.kind(&text(&root)) == FOLDER;
    let content = if folder { root.clone() } else { resolve(&root.join("Content")) };
    if !content.is_dir() {
        return Err("Project has no Content folder.".into());
    }
    Ok(Disk { root, content, folder, show_hidden })
}

impl Disk {
    /// `_walk_verse_files`: `(path from the project root, full path)` of every listed text
    /// file, each folder by lowercase name.
    #[allow(clippy::disallowed_methods)] // called inside spawn_blocking
    fn files(&self) -> Vec<(String, PathBuf)> {
        let mut found = Vec::new();
        let prefix = match relative(&self.content, &self.root) {
            Some(rel) if rel != "." => format!("{rel}/"),
            _ => String::new(),
        };
        self.walk(&self.content, &prefix, &mut found);
        found
    }

    #[allow(clippy::disallowed_methods)]
    fn walk(&self, dir: &Path, prefix: &str, found: &mut Vec<(String, PathBuf)>) {
        let Ok(entries) = std::fs::read_dir(dir) else { return };
        let mut names: Vec<String> = entries.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        names.sort_by_cached_key(|name| name.to_lowercase());
        for name in names {
            let full = dir.join(&name);
            let is_dir = full.is_dir();
            if !shows(self.folder, &name, is_dir, self.show_hidden) {
                continue;
            }
            if is_dir {
                self.walk(&full, &format!("{prefix}{name}/"), found);
            } else if classify(&name, None)["kind"] == "text" {
                found.push((format!("{prefix}{name}"), full));
            }
        }
    }
}

/// `read_text(encoding="utf-8", errors="replace")`, newlines read as `\n`.
#[allow(clippy::disallowed_methods)]
fn read_text(path: &Path) -> Option<String> {
    let bytes = std::fs::read(path).ok()?;
    Some(String::from_utf8_lossy(&bytes).replace("\r\n", "\n").replace('\r', "\n"))
}

fn search_files(disk: &Disk, query: &str, m: &Regex, max: usize) -> (Vec<Value>, usize) {
    let (mut results, mut total, mut remaining) = (Vec::new(), 0, max);
    for (rel, full) in disk.files() {
        if remaining == 0 {
            break;
        }
        let Some(text) = read_text(&full) else { continue };
        let mut matches = line_hits(&text, m, remaining);
        if matches.is_empty() && tokens_match(query, &[&rel]) {
            matches = vec![json!({"line": 1, "column": 1, "preview": rel})];
        }
        if matches.is_empty() {
            continue;
        }
        total += matches.len();
        remaining = remaining.saturating_sub(matches.len());
        results.push(json!({"path": rel, "matches": matches}));
    }
    (results, total)
}

// --------------------------------------------------------------------------- the store

/// `_search_chats_rows`: titles and duckies from the chat list, bodies from FTS5.
async fn search_chats(api: &Arc<Api>, query: &str, m: &Regex, max: usize) -> Result<(Vec<Value>, usize), String> {
    let listed = crate::api::chats::list_conversations(api.clone(), Fields::new()).await?;
    let listed = listed.as_array().cloned().unwrap_or_default();
    let who = api.repos.who().await.map_err(|e| e.0)?;
    let chats = api.repos.chats().await.map_err(|e| e.0)?;
    let summaries: HashMap<String, String> = chats
        .conv_list(who.clone(), ONE_LIST_PROJECT.into(), false)
        .await
        .map_err(|e| e.0)?
        .iter()
        .map(|c| (pystr(&c["id"]), if truthy(&c["context_summary"]) { pystr(&c["context_summary"]) } else { String::new() }))
        .collect();
    let field = |c: &Value, name: &str| if truthy(&c[name]) { pystr(&c[name]) } else { String::new() };
    let mut order: Vec<String> = Vec::new();
    let mut by_conv: HashMap<String, Value> = HashMap::new();
    let mut total = 0;
    for conv in &listed {
        let (id, title, ducky, personality) = (pystr(&conv["id"]), field(conv, "title"), field(conv, "ducky_name"), field(conv, "ducky_personality"));
        let summary = summaries.get(&id).cloned().unwrap_or_default();
        let title_hit = m.find(&title);
        let hit = title_hit.map(|h| (title.as_str(), h)).or_else(|| m.find(&ducky).map(|h| (ducky.as_str(), h)));
        if hit.is_none() && !tokens_match(query, &[&title, &ducky, &personality, &summary]) {
            continue;
        }
        let shown = match hit {
            Some((snippet, h)) => preview(snippet, h.start(), h.end()),
            None => {
                let snippet = [&ducky, &summary, &personality, &title].into_iter().find(|s| !s.is_empty()).cloned().unwrap_or_default();
                first_chars(&snippet, 140)
            }
        };
        if !by_conv.contains_key(&id) {
            order.push(id.clone());
        }
        by_conv.insert(
            id.clone(),
            json!({"id": id, "title": conv["title"], "folder_id": field(conv, "folder_id"), "ducky_style": field(conv, "ducky_style"), "ducky_name": ducky, "matches": [{"message_id": "title", "preview": shown}]}),
        );
        total += 1;
    }
    let meta: HashMap<String, &Value> = listed.iter().map(|c| (pystr(&c["id"]), c)).collect();
    let rows = chats.search_messages(who, ONE_LIST_PROJECT.into(), query.to_string(), max as i64).await.map_err(|e| e.0)?;
    for row in rows {
        if total >= max {
            break;
        }
        let Some(conv) = meta.get(&pystr(&row["conv_id"])) else { continue };
        let id = pystr(&conv["id"]);
        if !by_conv.contains_key(&id) {
            order.push(id.clone());
            by_conv.insert(
                id.clone(),
                json!({"id": id, "title": conv["title"], "folder_id": field(conv, "folder_id"), "ducky_style": field(conv, "ducky_style"), "matches": []}),
            );
        }
        let entry = by_conv.get_mut(&id).expect("just inserted");
        if let Some(matches) = entry["matches"].as_array_mut() {
            matches.push(json!({"message_id": int(&row["seq"]), "preview": if truthy(&row["preview"]) { pystr(&row["preview"]) } else { String::new() }}));
        }
        total += 1;
    }
    Ok((order.into_iter().filter_map(|id| by_conv.remove(&id)).collect(), total))
}

async fn search_memory(api: &Arc<Api>, query: &str, max: usize) -> Vec<Value> {
    let Ok(store) = api.repos.store().await else { return Vec::new() };
    let rows = crate::store::memory::search(store, ONE_LIST_PROJECT.into(), query.to_string(), max as i64).await.unwrap_or_default();
    let text_of = |row: &Value, name: &str| if truthy(&row[name]) { pystr(&row[name]) } else { String::new() };
    rows.iter()
        .map(|row| {
            let shown = if truthy(&row["preview"]) { text_of(row, "preview") } else { text_of(row, "description") };
            json!({"name": text_of(row, "name"), "preview": shown})
        })
        .collect()
}

/// One query's rows as text columns; any error reads as none, as in Python.
async fn rows(api: &Arc<Api>, sql: &'static str, columns: usize) -> Option<Vec<Vec<String>>> {
    let store = api.repos.store().await.ok()?;
    let read = store.readers.read(move |conn| {
        let mut stmt = conn.prepare(sql)?;
        let found = stmt.query_map([ONE_LIST_PROJECT], |r| (0..columns).map(|i| r.get::<_, Option<String>>(i).map(Option::unwrap_or_default)).collect::<rusqlite::Result<Vec<String>>>())?;
        found.collect::<rusqlite::Result<Vec<_>>>()
    });
    read.await.ok()
}

async fn search_ledger(api: &Arc<Api>, query: &str, max: usize) -> Vec<Value> {
    let Some(indexed) = rows(api, "SELECT path FROM path_index WHERE project_id=?1", 1).await else { return Vec::new() };
    let sql = "SELECT DISTINCT e.path FROM run_entries e JOIN runs r ON r.run_id = e.run_id WHERE r.project_id=?1 AND e.path <> ''";
    let Some(extra) = rows(api, sql, 1).await else { return Vec::new() };
    let (mut hits, mut seen) = (Vec::new(), HashSet::new());
    for row in indexed.into_iter().chain(extra) {
        let path = &row[0];
        if path.is_empty() || seen.contains(path) || !tokens_match(query, &[path]) {
            continue;
        }
        seen.insert(path.clone());
        hits.push(json!({"path": path, "preview": path}));
        if hits.len() >= max {
            break;
        }
    }
    hits
}

async fn search_history(api: &Arc<Api>, query: &str, max: usize) -> Vec<Value> {
    let sql = "SELECT path, preview, ducky_name FROM file_versions WHERE project_id=?1 ORDER BY saved_at DESC LIMIT 400";
    let Some(found) = rows(api, sql, 3).await else { return Vec::new() };
    let (mut hits, mut seen) = (Vec::new(), HashSet::new());
    for row in found {
        let (path, shown, ducky) = (&row[0], &row[1], &row[2]);
        if path.is_empty() || seen.contains(path) || !tokens_match(query, &[path, shown, ducky]) {
            continue;
        }
        seen.insert(path.clone());
        hits.push(json!({"path": path, "preview": if shown.is_empty() { path } else { shown }, "ducky_name": ducky}));
        if hits.len() >= max {
            break;
        }
    }
    hits
}

// --------------------------------------------------------------------------- the methods

fn given(args: &Fields, name: &str) -> String {
    args.get(name).filter(|v| truthy(v)).map(pystr).unwrap_or_default()
}

fn flag(args: &Fields, name: &str) -> bool {
    args.get(name).is_some_and(truthy)
}

/// The project setting, "Show hidden project files" and the project kinds.
async fn disk_inputs(api: &Api) -> Result<(String, bool, Known), String> {
    let settings = crate::api::settings::load(api).await?;
    let setting = if truthy(settings.get("uefn_project_root")) { pystr(settings.get("uefn_project_root")) } else { String::new() };
    let store = api.repos.store().await.map_err(|e| e.0)?;
    let known = Known { kinds: projects::kinds(store).await.map_err(|e| e.0)?.into_iter().collect(), ..Known::default() };
    Ok((setting, truthy(settings.get("show_hidden_project_files")), known))
}

async fn on_disk<T: Send + 'static>(api: &Api, work: impl FnOnce(Disk) -> T + Send + 'static) -> Result<T, String> {
    let (setting, show_hidden, known) = disk_inputs(api).await?;
    let run = move || open_disk(&setting, show_hidden, &known).map(work);
    tokio::task::spawn_blocking(run).await.map_err(|e| e.to_string())?
}

fn stats(counts: [(&str, usize); 4]) -> Value {
    Value::Object(counts.iter().map(|(k, n)| (k.to_string(), json!(n))).collect())
}

pub async fn search_workspace(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let scope = match args.get("scope").and_then(Value::as_str) {
        Some(s @ ("files" | "chats" | "both")) => s.to_string(),
        _ => "both".to_string(),
    };
    let query = given(&args, "query").trim().to_string();
    if query.is_empty() {
        let stats = json!({"file_count": 0, "file_match_count": 0, "chat_count": 0, "chat_match_count": 0, "memory_count": 0, "ledger_count": 0, "history_count": 0});
        return Ok(json!({"query": "", "scope": scope, "file_results": [], "chat_results": [], "memory_results": [], "ledger_results": [], "history_results": [], "stats": stats}));
    }
    let m = matcher(&query, flag(&args, "case_sensitive"), flag(&args, "whole_word"));
    let max_results = args.get("max_results").map_or(500, int);
    let budget = (if scope == "both" { max_results.div_euclid(2).max(1) } else { max_results }).max(0) as usize;
    let (files, chats) = (scope != "chats", scope != "files");
    let (file_results, file_matches) = if files {
        let (q, m) = (query.clone(), m.clone());
        on_disk(&api, move |disk| search_files(&disk, &q, &m, budget)).await?
    } else {
        (Vec::new(), 0)
    };
    let (chat_results, chat_matches) = if chats { search_chats(&api, &query, &m, budget).await? } else { (Vec::new(), 0) };
    let extra = (budget / 4).max(12);
    let memory = if chats { search_memory(&api, &query, extra).await } else { Vec::new() };
    let ledger = if files { search_ledger(&api, &query, extra).await } else { Vec::new() };
    let history = if files { search_history(&api, &query, extra).await } else { Vec::new() };
    let mut counts = stats([("file_count", file_results.len()), ("file_match_count", file_matches), ("chat_count", chat_results.len()), ("chat_match_count", chat_matches)]);
    if let Some(c) = counts.as_object_mut() {
        c.extend([("memory_count".into(), json!(memory.len())), ("ledger_count".into(), json!(ledger.len())), ("history_count".into(), json!(history.len()))]);
    }
    Ok(json!({
        "query": query,
        "scope": scope,
        "file_results": file_results,
        "chat_results": chat_results,
        "memory_results": memory,
        "ledger_results": ledger,
        "history_results": history,
        "stats": counts,
    }))
}

/// Replace in the Content pane's files: `.verse` only on an island, every text file in a
/// folder project. Chats are never read or written.
pub async fn replace_workspace(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let replacement = args.get("replacement").cloned().unwrap_or(Value::Null);
    let query = given(&args, "query").trim().to_string();
    let answer = |query: &str, files: usize, matches: usize| {
        json!({"query": query, "replacement": replacement, "scope": "files", "stats": stats([("file_count", files), ("file_match_count", matches), ("chat_count", 0), ("chat_match_count", 0)])})
    };
    if query.is_empty() {
        return Ok(answer("", 0, 0));
    }
    let m = matcher(&query, flag(&args, "case_sensitive"), flag(&args, "whole_word"));
    let with = pystr(&replacement);
    let store = api.repos.store().await.map_err(|e| e.0)?.clone();
    let app = api.clone();
    let handle = tokio::runtime::Handle::current();
    let done = on_disk(&api, move |disk| -> Result<(usize, usize), String> {
        use crate::files::{journal, project_ops::Ops, writer::Writer};
        let writer = Writer { journal: Some(journal::Ledger::new(store, handle)), app: Some(app), ..Writer::for_root(&disk.root) };
        let ops = Ops::new(&writer, disk.folder, None);
        let (mut files, mut matches) = (0, 0);
        for (rel, full) in disk.files() {
            if !disk.folder && !full.extension().is_some_and(|e| e.eq_ignore_ascii_case("verse")) {
                continue;
            }
            let Some(text) = read_text(&full) else { continue };
            let (new, n) = substitute(&m, &text, &with);
            if n == 0 {
                continue;
            }
            ops.save(&rel, &new)?;
            files += 1;
            matches += n;
        }
        Ok((files, matches))
    })
    .await??;
    Ok(answer(&query, done.0, done.1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_ignore_separators_and_case() {
        assert!(tokens_match("Player_Spawn", &["content/verse/player-spawn.verse"]));
        assert!(!tokens_match("", &["anything"]));
        assert!(!tokens_match("missing", &["content"]));
    }

    #[test]
    fn previews_count_characters_as_python_does() {
        let line = format!("{}needle{}", "é".repeat(50), "x".repeat(70));
        let at = line.find("needle").unwrap();
        let shown = preview(&line, at, at + 6);
        assert!(shown.starts_with('…') && shown.ends_with('…'));
        assert_eq!(shown.chars().count(), 1 + 40 + 6 + 60 + 1);
    }

    #[test]
    fn lines_split_as_splitlines() {
        assert_eq!(lines("a\nb\r\nc\u{2028}d\n"), vec!["a", "b", "c", "d"]);
        assert!(lines("").is_empty());
    }

    #[test]
    fn replacement_reads_python_escapes() {
        let m = matcher("foo", false, false);
        assert_eq!(substitute(&m, "a FOO b", r"x\ty").0, "a x\ty b");
        assert_eq!(substitute(&m, "foo", r"[\g<0>]").0, "[foo]");
        assert_eq!(substitute(&m, "foo", "$1").0, "$1");
    }
}
