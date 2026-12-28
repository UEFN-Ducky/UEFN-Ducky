//! Agent edits shown in the editor (`verse_editor/agent_sync.py`, `editor_state_registry.py`
//! and `io.py`'s text cache): a write tool's result becomes the editor actions that walk
//! through its diff, and a file edit's before and after for its tool row.
//!
//! The diff starts from [`CACHE`], the recently used files' text: seeded by reads, saves,
//! writes made outside Ducky and each write shown here. A file that fell out of it
//! falls back to its newest history version.
//! Every agent write to a `.verse` file reaches [`emit_editor_events`] through the
//! writer's `tools::core::observers::EditorSync`, with the text it had before, so its diff
//! walks in the editor; the person's own save seeds [`CACHE`] (`files::writer`). An agent's
//! read shows nothing, in Python too.

use std::collections::HashMap;
use std::hash::Hash;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use serde_json::{json, Map, Value};

use crate::api::project_paths::{posix, project_root_path, relative, resolve};
use crate::api::settings::load;
use crate::api::{file_history, project_files, Api};
use crate::store::pyjson::{int, pystr, truthy};

type Fields = Map<String, Value>;

const READ_TOOL: &str = "workspace_read_file";
const WRITE_TOOL: &str = "workspace_write_file";
const WRITE_TOOLS: [&str; 10] = [
    WRITE_TOOL,
    "create_project_verse_file",
    "create_project_file",
    "Write",
    "Edit",
    "StrReplace",
    "ApplyPatch",
    "workspace_edit_file",
    "workspace_multi_edit",
    "workspace_replace_lines",
];
const CREATE_TOOLS: [&str; 3] = ["create_project_verse_file", "create_project_file", "Write"];
/// Names `normalize_workspace_tool_name` finds at the end of a prefixed one.
const KNOWN: [&str; 9] = [WRITE_TOOL, READ_TOOL, "create_project_verse_file", "create_project_file", "Write", "Edit", "StrReplace", "Read", "ApplyPatch"];
/// Coding agents' own names for the same tools.
const ALIASES: [(&str, &str); 9] = [
    ("write", "Write"),
    ("edit", "Edit"),
    ("strreplace", "StrReplace"),
    ("search_replace", "StrReplace"),
    ("searchreplace", "StrReplace"),
    ("applypatch", "ApplyPatch"),
    ("apply_patch", "ApplyPatch"),
    ("file_change", "ApplyPatch"),
    ("read", "Read"),
];
/// The diff walk shows at most this many changed places.
const MAX_HUNKS: usize = 12;

// --------------------------------------------------------------------------- the text cache

pub const MAX_FILES: usize = 256;
pub const MAX_CHARS: usize = 32 * 1024 * 1024;

/// Recently used files' text, least recently used first: (path, text, its length).
/// ponytail: a list scanned per call; 256 entries at most.
#[derive(Default)]
pub struct ContentCache(Mutex<(Vec<(String, String, usize)>, usize)>);

/// The editor's one cache.
pub static CACHE: LazyLock<ContentCache> = LazyLock::new(ContentCache::default);

fn cache_key(path: &str) -> String {
    path.trim().replace('\\', "/")
}

impl ContentCache {
    pub fn get(&self, path: &str) -> Option<String> {
        let key = cache_key(path);
        let mut held = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let at = held.0.iter().position(|(have, _, _)| *have == key)?;
        let entry = held.0.remove(at);
        let text = entry.1.clone();
        held.0.push(entry);
        Some(text)
    }

    pub fn set(&self, path: &str, content: &str) {
        let key = cache_key(path);
        let chars = content.chars().count();
        let mut held = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let (files, total) = &mut *held;
        if let Some(at) = files.iter().position(|(have, _, _)| *have == key) {
            *total -= files.remove(at).2;
        }
        files.push((key, content.to_string(), chars));
        *total += chars;
        while files.len() > 1 && (files.len() > MAX_FILES || *total > MAX_CHARS) {
            *total -= files.remove(0).2;
        }
    }

    pub fn clear(&self) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = (Vec::new(), 0);
    }
}

/// What [`CACHE`] holds, for the memory report.
pub fn held() -> usize {
    CACHE.0.lock().unwrap_or_else(PoisonError::into_inner).0.iter().map(|(path, text, _)| path.capacity() + text.capacity()).sum()
}

pub fn get_cached(path: &str) -> Option<String> {
    CACHE.get(path)
}

pub fn seed_cache(path: &str, content: &str) {
    CACHE.set(path, content);
}

/// `io.read_file`: the open project's file, which the cache then holds.
pub async fn read_file(api: &Arc<Api>, path: &str) -> Result<String, String> {
    let mut args = Fields::new();
    args.insert("relative_path".into(), path.into());
    let read = project_files::read_project_file(Arc::clone(api), args).await?;
    let content = read["content"].as_str().unwrap_or_default().to_string();
    CACHE.set(read["path"].as_str().unwrap_or(path), &content);
    Ok(content)
}

// --------------------------------------------------------------------------- the editor's state

/// What each editor tab last reported, by its path in lower case.
static STATES: LazyLock<Mutex<HashMap<String, Value>>> = LazyLock::new(Mutex::default);

fn state_key(path: &str) -> String {
    path.trim().replace('\\', "/").to_lowercase()
}

pub fn report_state(path: &str, state: &Value) {
    let key = state_key(path);
    if !key.is_empty() {
        let state = if state.is_object() { state.clone() } else { json!({}) };
        STATES.lock().unwrap_or_else(PoisonError::into_inner).insert(key, state);
    }
}

/// The tab's last state; none for a tab that reported nothing (or an empty state).
pub fn get_state(path: &str) -> Option<Value> {
    let key = state_key(path);
    STATES.lock().unwrap_or_else(PoisonError::into_inner).get(&key).filter(|state| truthy(state)).cloned()
}

/// One tab's state, or every tab's.
pub fn clear_state(path: Option<&str>) {
    let mut states = STATES.lock().unwrap_or_else(PoisonError::into_inner);
    match path {
        Some(path) => drop(states.remove(&state_key(path))),
        None => states.clear(),
    }
}

// --------------------------------------------------------------------------- tool names and paths

/// `mcp__uefn__workspace_write_file` → `workspace_write_file`; a coding agent's `edit` → `Edit`.
pub fn normalize_workspace_tool_name(tool: &str) -> String {
    let name = tool.trim();
    if let Some(known) = KNOWN.iter().find(|known| name == **known || name.ends_with(&format!("__{known}")) || name.ends_with(&format!("/{known}"))) {
        return known.to_string();
    }
    let name = name.rsplit_once("__").map_or(name, |(_, last)| last);
    let lower = name.to_lowercase();
    ALIASES.iter().find(|(alias, _)| *alias == lower).map_or_else(|| name.to_string(), |(_, known)| known.to_string())
}

/// Every tool (Ducky's or a coding agent's own) that writes a project file.
pub fn is_write_tool(tool: &str) -> bool {
    WRITE_TOOLS.contains(&normalize_workspace_tool_name(tool).as_str())
}

/// `str(args.get(a) or args.get(b) or ... or "")`.
fn first_text(args: &Value, keys: &[&str]) -> String {
    keys.iter().map(|key| &args[*key]).find(|value| truthy(value)).map(pystr).unwrap_or_default()
}

fn named_path(args: &Value) -> String {
    first_text(args, &["relative_path", "path", "file_path"])
}

/// The first argument that is text, even empty.
fn arg_str<'a>(args: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter().find_map(|key| args[*key].as_str())
}

/// `_coerce_project_path`: a full path inside the open project as its relative path,
/// another full path as `abs:<path>`; a relative one as it was, `/` between its parts.
pub async fn coerce_project_path(api: &Api, path: &str) -> String {
    let raw = path.trim();
    if raw.is_empty() {
        return String::new();
    }
    let norm = raw.replace('\\', "/");
    // Off Windows a full path starts with "/" too: its first folder (/home, /tmp, /Users) is on
    // disk, a project's "/Content" is not.
    let top = norm.trim_start_matches('/').split('/').next().unwrap_or_default();
    let full = !cfg!(windows) && norm.starts_with('/') && !top.is_empty() && std::path::Path::new("/").join(top).exists();
    if !full && norm.chars().nth(1) != Some(':') && !norm.starts_with("//") {
        return norm.trim_start_matches('/').to_string();
    }
    let Ok(settings) = load(api).await else { return norm };
    let open = settings.get("uefn_project_root");
    let open = if truthy(open) { pystr(open).trim().to_string() } else { String::new() };
    let raw = raw.to_string();
    let found = move || {
        if open.is_empty() {
            return norm; // no project selected
        }
        let Ok(root) = project_root_path(&open) else { return norm };
        let full = resolve(std::path::Path::new(&raw));
        relative(&full, &root).unwrap_or_else(|| format!("abs:{}", posix(&full)))
    };
    tokio::task::spawn_blocking(found).await.unwrap_or_default()
}

/// The project-relative path a write or read tool's arguments name, or "".
pub async fn project_path_from_args(api: &Api, args: &Value) -> String {
    coerce_project_path(api, &named_path(args)).await
}

// --------------------------------------------------------------------------- the diff

/// `str.splitlines(keepends)`: Python's line breaks.
fn splitlines(text: &str, keepends: bool) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut chars = text.char_indices().peekable();
    while let Some((at, c)) = chars.next() {
        if !matches!(c, '\n' | '\r' | '\x0b' | '\x0c' | '\x1c' | '\x1d' | '\x1e' | '\u{85}' | '\u{2028}' | '\u{2029}') {
            continue;
        }
        let mut end = at + c.len_utf8();
        if c == '\r' && chars.peek().is_some_and(|(_, next)| *next == '\n') {
            chars.next();
            end += 1;
        }
        out.push(&text[start..if keepends { end } else { at }]);
        start = end;
    }
    if start < text.len() {
        out.push(&text[start..]);
    }
    out
}

/// One `get_opcodes` row: tag, a's range, b's range.
pub type Opcode = (&'static str, usize, usize, usize, usize);

/// `difflib.SequenceMatcher(None, a, b).get_opcodes()`, with its automatic junk rule
/// (in a `b` of 200 items or more, an item in more than 1% of it starts no match).
pub fn opcodes<T: Eq + Hash>(a: &[T], b: &[T]) -> Vec<Opcode> {
    let mut b2j: HashMap<&T, Vec<usize>> = HashMap::new();
    for (j, item) in b.iter().enumerate() {
        b2j.entry(item).or_default().push(j);
    }
    if b.len() >= 200 {
        let most = b.len() / 100 + 1;
        b2j.retain(|_, places| places.len() <= most);
    }
    let longest = |alo: usize, ahi: usize, blo: usize, bhi: usize| {
        let (mut besti, mut bestj, mut size) = (alo, blo, 0);
        let mut j2len: HashMap<usize, usize> = HashMap::new();
        for (i, item) in a.iter().enumerate().take(ahi).skip(alo) {
            let mut next = HashMap::new();
            for &j in b2j.get(item).into_iter().flatten() {
                if j < blo {
                    continue;
                }
                if j >= bhi {
                    break;
                }
                let k = j.checked_sub(1).and_then(|before| j2len.get(&before)).copied().unwrap_or(0) + 1;
                next.insert(j, k);
                if k > size {
                    (besti, bestj, size) = (i + 1 - k, j + 1 - k, k);
                }
            }
            j2len = next;
        }
        while besti > alo && bestj > blo && a[besti - 1] == b[bestj - 1] {
            (besti, bestj, size) = (besti - 1, bestj - 1, size + 1);
        }
        while besti + size < ahi && bestj + size < bhi && a[besti + size] == b[bestj + size] {
            size += 1;
        }
        (besti, bestj, size)
    };
    let mut queue = vec![(0, a.len(), 0, b.len())];
    let mut blocks = Vec::new();
    while let Some((alo, ahi, blo, bhi)) = queue.pop() {
        let (i, j, k) = longest(alo, ahi, blo, bhi);
        if k > 0 {
            blocks.push((i, j, k));
            if alo < i && blo < j {
                queue.push((alo, i, blo, j));
            }
            if i + k < ahi && j + k < bhi {
                queue.push((i + k, ahi, j + k, bhi));
            }
        }
    }
    blocks.sort_unstable();
    // Adjacent blocks become one.
    let mut joined = Vec::new();
    let (mut i1, mut j1, mut k1) = (0, 0, 0);
    for (i2, j2, k2) in blocks {
        if i1 + k1 == i2 && j1 + k1 == j2 {
            k1 += k2;
        } else {
            if k1 > 0 {
                joined.push((i1, j1, k1));
            }
            (i1, j1, k1) = (i2, j2, k2);
        }
    }
    if k1 > 0 {
        joined.push((i1, j1, k1));
    }
    joined.push((a.len(), b.len(), 0));
    let mut out = Vec::new();
    let (mut i, mut j) = (0, 0);
    for (ai, bj, size) in joined {
        let tag = match (i < ai, j < bj) {
            (true, true) => "replace",
            (true, false) => "delete",
            (false, true) => "insert",
            (false, false) => "",
        };
        if !tag.is_empty() {
            out.push((tag, i, ai, j, bj));
        }
        (i, j) = (ai + size, bj + size);
        if size > 0 {
            out.push(("equal", ai, i, bj, j));
        }
    }
    out
}

fn range(start_line: usize, start_col: usize, end_line: usize, end_col: usize) -> Value {
    json!({"startLine": start_line, "startCol": start_col, "endLine": end_line, "endCol": end_col})
}

/// An editor action (`EditorAction.to_dict`): its type and path, and what `more` adds.
fn action(kind: &str, path: &str, more: Value) -> Value {
    let mut out = json!({"type": kind, "path": path});
    for (key, value) in more.as_object().into_iter().flatten() {
        out[key] = value.clone();
    }
    out
}

/// The editor actions that walk from `old` to `new` line by line, then show `new`.
pub fn line_diff_actions(path: &str, old: &str, new: &str) -> Vec<Value> {
    let (old_lines, new_lines) = (splitlines(old, true), splitlines(new, true));
    let mut actions = Vec::new();
    let changed = opcodes(&old_lines, &new_lines).into_iter().filter(|row| row.0 != "equal");
    for (tag, i1, i2, j1, j2) in changed.take(MAX_HUNKS) {
        actions.push(action("scroll_to", path, json!({"range": range(i1 + 1, 1, i1 + 1, 1), "durationMs": 200})));
        if tag != "insert" {
            let gone = range(i1 + 1, 1, i2.max(i1 + 1), 1);
            actions.push(action("highlight", path, json!({"range": gone, "style": "selection", "durationMs": 400})));
            actions.push(action("delete_preview", path, json!({"range": gone, "style": "delete", "durationMs": 500})));
        }
        if tag != "delete" {
            let text = new_lines[j1..j2].concat();
            actions.push(action("insert_preview", path, json!({"range": range(j1 + 1, 1, j1 + 1, 1), "text": text, "style": "insert", "durationMs": 500})));
        }
    }
    actions.push(action("apply_content", path, json!({"text": new})));
    actions.push(action("clear_decorations", path, json!({})));
    actions
}

// --------------------------------------------------------------------------- a write's before and after

/// `_parse_tool_result_data`: the result's `data` as a dict (parsed when it is JSON text).
fn result_data(result: &Value) -> Value {
    match &result["data"] {
        Value::Object(data) => Value::Object(data.clone()),
        Value::String(data) if data.trim().starts_with('{') => serde_json::from_str::<Value>(data).ok().filter(Value::is_object).unwrap_or_else(|| json!({})),
        _ => json!({}),
    }
}

/// `_before_from_history`: the file's newest version not written by an agent, else the
/// one before its newest; "" without one.
pub async fn before_from_history(api: &Arc<Api>, path: &str) -> String {
    let mut args = Fields::new();
    args.insert("relative_path".into(), path.into());
    let Ok(Value::Array(entries)) = file_history::list_file_history(Arc::clone(api), args.clone()).await else { return String::new() };
    let pick = entries.iter().find(|entry| entry["source"].as_str() != Some("agent")).or_else(|| entries.get(1));
    let Some(entry) = pick else { return String::new() };
    args.insert("entry_id".into(), json!(pystr(&entry["id"])));
    match file_history::read_file_history_entry(Arc::clone(api), args).await {
        Ok(read) => read["content"].as_str().unwrap_or_default().to_string(),
        Err(_) => String::new(),
    }
}

/// `_parse_write_content`: the path, the text after the write, and the text before it
/// when a search-and-replace says so.
async fn parse_write_content(api: &Arc<Api>, args: &Value, result: &Value) -> (String, String, Option<String>) {
    let rel = coerce_project_path(api, &named_path(args)).await;
    if let Some(content) = ["content", "contents", "new_content", "text"].iter().find_map(|key| args[*key].as_str()) {
        return (rel, content.to_string(), None);
    }
    let old = arg_str(args, &["old_string", "oldString", "old_str", "oldText", "old_text"]);
    let new = arg_str(args, &["new_string", "newString", "new_str", "newText", "new_text"]);
    if let (false, Some(old), Some(new)) = (rel.is_empty(), old, new) {
        let cached = get_cached(&rel);
        // The edit usually landed already: undo it on the disk's text.
        let after = read_file(api, &rel).await.unwrap_or_default();
        if !after.is_empty() && !new.is_empty() && after.contains(new) {
            let before = after.replacen(new, old, 1);
            return (rel, after, Some(before));
        }
        let mut before = match cached {
            Some(cached) => cached,
            None => before_from_history(api, &rel).await,
        };
        if before.is_empty() {
            before = after.clone();
        }
        if before.contains(old) {
            return (rel, before.replacen(old, new, 1), Some(before));
        }
        let after = if after.is_empty() { before.clone() } else { after };
        return (rel, after, Some(before).filter(|before| !before.is_empty()));
    }
    if let Some(data) = result["data"].as_str() {
        if let Ok(Value::Object(parsed)) = serde_json::from_str::<Value>(data) {
            if let Some(content) = parsed.get("content") {
                let rel = if rel.is_empty() { coerce_project_path(api, &parsed.get("path").map(pystr).unwrap_or_default()).await } else { rel };
                return (rel, pystr(content), None);
            }
        }
    }
    (rel, String::new(), None)
}

/// `build_file_edit_meta`: a write tool's file edit for its row (`path`, `before`,
/// `after`, `linesAdded`, `linesRemoved`, `kind`); null for any other tool.
pub async fn build_file_edit_meta(api: &Arc<Api>, tool: &str, args: &Value, result: &Value) -> Value {
    file_edit_meta(api, tool, args, result, None).await
}

/// The text of the file a write call names, read before the call runs: "" when the file
/// is not there yet, None for any other tool or a file that can't be read. Ducky's own
/// write results don't carry the old text, and once the write shows in the editor the
/// cache holds the new one, so a row's before comes from here.
pub async fn before_write(api: &Arc<Api>, tool: &str, args: &Value) -> Option<String> {
    if !is_write_tool(tool) {
        return None;
    }
    let path = coerce_project_path(api, &named_path(args)).await;
    if path.is_empty() {
        return None;
    }
    let full = project_files::resolve_file_path(api, path.clone()).await.ok()?;
    if !tokio::fs::try_exists(&full).await.unwrap_or(false) {
        return Some(String::new());
    }
    let mut fields = Fields::new();
    fields.insert("relative_path".into(), path.into());
    let read = project_files::read_project_file(Arc::clone(api), fields).await.ok()?;
    read["content"].as_str().map(str::to_string)
}

/// A finished call's file edit for its row, `before` (from [`before_write`]) winning over
/// the cache and the history; None for a call that wrote no file.
pub async fn file_edit_for_call(api: &Arc<Api>, tool: &str, args: &Value, result: &Value, before: Option<String>) -> Option<Value> {
    Some(file_edit_meta(api, tool, args, result, before).await).filter(truthy)
}

async fn file_edit_meta(api: &Arc<Api>, tool: &str, args: &Value, result: &Value, known_before: Option<String>) -> Value {
    let tool = normalize_workspace_tool_name(tool);
    if !WRITE_TOOLS.contains(&tool.as_str()) {
        return Value::Null;
    }
    let guess = coerce_project_path(api, &named_path(args)).await;
    // The cache's text before any read below replaces it.
    let mut cached_before = if guess.is_empty() { None } else { get_cached(&guess) };
    let (mut path, mut new_content, hint) = parse_write_content(api, args, result).await;
    let data = result_data(result);
    if path.is_empty() {
        path = coerce_project_path(api, &first_text(&data, &["relative_path", "path"])).await;
    }
    if path.is_empty() {
        return Value::Null;
    }
    if cached_before.is_none() {
        cached_before = get_cached(&path);
    }
    if new_content.is_empty() {
        if let Ok(read) = read_file(api, &path).await {
            new_content = read;
        }
    }
    let before = match known_before {
        // Read before the call ran: "" is a file the call created.
        Some(before) => before,
        None => {
            let mut before = first_text(&data, &["before_content"]);
            if before.is_empty() {
                before = hint.unwrap_or_default();
            }
            if before.is_empty() {
                if let Some(cached) = cached_before {
                    before = cached;
                }
            }
            if before.is_empty() {
                before = before_from_history(api, &path).await;
            }
            before
        }
    };
    let (mut added, mut removed) = (int(&data["lines_added"]), int(&data["lines_removed"]));
    if added == 0 && removed == 0 && before != new_content {
        let (old_lines, new_lines) = (splitlines(&before, false), splitlines(&new_content, false));
        for (tag, i1, i2, j1, j2) in opcodes(&old_lines, &new_lines) {
            if tag == "insert" || tag == "replace" {
                added += (j2 - j1) as i64;
            }
            if tag == "delete" || tag == "replace" {
                removed += (i2 - i1) as i64;
            }
        }
    }
    let kind = if CREATE_TOOLS.contains(&tool.as_str()) && before.is_empty() { "create" } else { "write" };
    json!({"path": path, "before": before, "after": new_content, "linesAdded": added, "linesRemoved": removed, "kind": kind})
}

/// `file_edit_meta_for_stream`: a coding agent's tool, its result being text.
pub async fn file_edit_meta_for_stream(api: &Arc<Api>, tool: &str, args: &Value, text: &str) -> Value {
    let args = if args.is_object() { args.clone() } else { json!({}) };
    build_file_edit_meta(api, tool, &args, &json!({"data": text})).await
}

// --------------------------------------------------------------------------- the editor batch

/// `build_editor_batch`: what the editor does for an agent's tool call (`{actions,
/// conv_id}`), or null. A read opens no tab: it only warms the cache.
pub async fn build_editor_batch(api: &Arc<Api>, conv_id: &str, tool: &str, args: &Value, result: &Value) -> Value {
    let on = load(api).await.map(|settings| truthy(settings.get("verse_editor_enabled"))).unwrap_or(true);
    if !on {
        return Value::Null;
    }
    let tool = normalize_workspace_tool_name(tool);
    let verse = |path: &str| !path.is_empty() && path.to_lowercase().ends_with(".verse");
    if tool == READ_TOOL || tool == "Read" {
        let path = coerce_project_path(api, &named_path(args)).await;
        if verse(&path) {
            let _ = read_file(api, &path).await;
        }
        return Value::Null;
    }
    if !WRITE_TOOLS.contains(&tool.as_str()) {
        return Value::Null;
    }
    let (path, mut new_content, hint) = parse_write_content(api, args, result).await;
    if !verse(&path) {
        return Value::Null;
    }
    let data = result_data(result);
    let cached_before = get_cached(&path);
    let old = if let Some(before) = data["before_content"].as_str() {
        before.to_string()
    } else if let Some(hint) = hint {
        hint
    } else if let Some(cached) = cached_before {
        cached
    } else if new_content.is_empty() {
        // Last resort, maybe the text after the write already.
        read_file(api, &path).await.unwrap_or_default()
    } else {
        String::new()
    };
    if new_content.is_empty() {
        new_content = read_file(api, &path).await.unwrap_or_default();
    }
    seed_cache(&path, &new_content);
    let actions = if old == new_content {
        vec![action("apply_content", &path, json!({"text": new_content}))]
    } else {
        // Opened beside the chat, so Follow Code can walk through the diff.
        let mut actions = vec![action("open_file", &path, json!({"activate": false}))];
        actions.extend(line_diff_actions(&path, &old, &new_content));
        actions
    };
    json!({"actions": actions, "conv_id": conv_id})
}

/// `_push_batch`: the panel events for a batch: the batch, then which file to sync.
pub fn batch_events(conv_id: &str, batch: &Value) -> Vec<Value> {
    let mut out = vec![json!({"type": "editor_batch", "conv_id": conv_id, "editor_batch": batch})];
    let synced = batch["actions"].as_array().into_iter().flatten().map(|action| &action["path"]).find(|path| truthy(path));
    if let Some(path) = synced {
        out.push(json!({"type": "file_sync", "conv_id": conv_id, "path": path}));
    }
    out
}

/// The panel events for an agent's tool call: none unless it wrote a `.verse` file.
pub async fn editor_events(api: &Arc<Api>, conv_id: &str, tool: &str, args: &Value, result: &Value) -> Vec<Value> {
    let result = if result.is_object() { result.clone() } else { json!({}) };
    let batch = build_editor_batch(api, conv_id, tool, args, &result).await;
    if truthy(&batch["actions"]) { batch_events(conv_id, &batch) } else { Vec::new() }
}

/// `emit_editor_events`: after an agent's tool call, show its write in the editor.
pub async fn emit_editor_events(api: &Arc<Api>, conv_id: &str, tool: &str, args: &Value, result: &Value) {
    let events = editor_events(api, conv_id, tool, args, result).await;
    if !events.is_empty() {
        api.publish(events);
    }
}

/// The parity tests' way in (`/__rs/agent_sync/<what>`).
pub async fn probe(api: &Arc<Api>, what: &str, body: &Value) -> Value {
    let text = |key: &str| body[key].as_str().unwrap_or_default().to_string();
    let (tool, path, args, result) = (text("tool"), text("path"), &body["args"], &body["result"]);
    match what {
        "normalize" => normalize_workspace_tool_name(&tool).into(),
        "is_write_tool" => is_write_tool(&tool).into(),
        "project_path" => project_path_from_args(api, args).await.into(),
        "line_diff" => line_diff_actions(&path, &text("old"), &text("new")).into(),
        "editor_batch" => build_editor_batch(api, &text("conv_id"), &tool, args, result).await,
        "editor_events" => editor_events(api, &text("conv_id"), &tool, args, result).await.into(),
        "file_edit_meta" => build_file_edit_meta(api, &tool, args, result).await,
        "for_stream" => file_edit_meta_for_stream(api, &tool, args, &text("text")).await,
        "cached" => get_cached(&path).into(),
        "seed" => {
            seed_cache(&path, &text("content"));
            Value::Null
        }
        "fill" => {
            let (count, size) = (int(&body["count"]).max(0), int(&body["size"]).max(0) as usize);
            for n in 0..count {
                seed_cache(&format!("{}{n}", text("prefix")), &format!("{}{n}", "x".repeat(size)));
            }
            Value::Null
        }
        "clear" => {
            CACHE.clear();
            clear_state(None);
            Value::Null
        }
        "report_state" => {
            report_state(&path, &body["state"]);
            Value::Null
        }
        "get_state" => get_state(&path).unwrap_or(Value::Null),
        "clear_state" => {
            clear_state(body["path"].as_str());
            Value::Null
        }
        _ => Value::Null,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What Python's `difflib.SequenceMatcher(None, a, b).get_opcodes()` answers.
    #[test]
    fn the_opcodes_are_difflibs() {
        let (a, b): (Vec<char>, Vec<char>) = ("qabxcd".chars().collect(), "abycdf".chars().collect());
        assert_eq!(opcodes(&a, &b), [("delete", 0, 1, 0, 0), ("equal", 1, 3, 0, 2), ("replace", 3, 4, 2, 3), ("equal", 4, 6, 3, 5), ("insert", 6, 6, 5, 6)]);
        let none: [char; 0] = [];
        assert_eq!(opcodes(&none, &none), []);
        assert_eq!(opcodes(&['a'], &none), [("delete", 0, 1, 0, 0)]);
        // 200 items or more: an item in more than 1% of b starts no match.
        // (Python still grows a match over them once it has a place to start.)
        let (a, b) = (vec![1, 1, 1], vec![1; 300]);
        assert_eq!(opcodes(&a, &b), [("equal", 0, 3, 0, 3), ("insert", 3, 3, 3, 300)]);
        let (a, b) = (vec![2, 1], vec![1; 300]);
        assert_eq!(opcodes(&a, &b), [("replace", 0, 2, 0, 300)]);
    }

    #[test]
    fn lines_break_where_pythons_do() {
        assert_eq!(splitlines("a\r\nb\rc\n\nd", true), ["a\r\n", "b\r", "c\n", "\n", "d"]);
        assert_eq!(splitlines("a\u{2028}b\n", false), ["a", "b"]);
        assert!(splitlines("", true).is_empty());
    }

    #[test]
    fn replacing_line_three_of_five_is_one_hunk() {
        let actions = line_diff_actions("a.verse", "1\n2\n3\n4\n5\n", "1\n2\nthree\n4\n5\n");
        let kinds: Vec<&str> = actions.iter().map(|action| action["type"].as_str().unwrap()).collect();
        assert_eq!(kinds, ["scroll_to", "highlight", "delete_preview", "insert_preview", "apply_content", "clear_decorations"]);
        assert_eq!(actions[1]["range"], range(3, 1, 3, 1));
        assert_eq!(actions[3]["text"], "three\n");
    }

    #[test]
    fn tool_names_lose_their_prefix() {
        assert_eq!(normalize_workspace_tool_name("mcp__uefn__workspace_write_file"), "workspace_write_file");
        assert_eq!(normalize_workspace_tool_name("mcp__uefn__apply_patch"), "ApplyPatch");
        assert_eq!(normalize_workspace_tool_name("x/Write"), "Write");
        assert!(is_write_tool("file_change") && !is_write_tool("command_execution") && !is_write_tool("Read"));
    }

    #[test]
    fn the_cache_keeps_its_limits() {
        let cache = ContentCache::default();
        cache.set("Content\\first.verse", "first");
        for n in 0..MAX_FILES {
            cache.set(&format!("f{n}"), "x");
        }
        assert_eq!(cache.get("Content/first.verse"), None);
        assert_eq!(cache.get(" f0 ").as_deref(), Some("x"));
        let big = "é".repeat(MAX_CHARS / 2 + 1);
        cache.set("big1", &big);
        cache.set("big2", &big);
        assert_eq!(cache.get("big1"), None);
        assert!(cache.get("big2").is_some());
        // One file over the limit stays: the newest is always kept.
        cache.set("huge", &"x".repeat(MAX_CHARS + 1));
        assert!(cache.get("huge").is_some() && cache.get("big2").is_none());
    }

    fn scratch_api() -> (Arc<Api>, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("ducky-file-edit-{}", crate::api::uuid4()));
        std::fs::create_dir_all(&dir).unwrap();
        (Api::new(Arc::new(crate::store::http::Repos::new(dir.clone())), HashMap::new()), dir)
    }

    #[tokio::test]
    async fn a_write_with_its_text_from_before_gives_both_texts_and_the_counts() {
        let (api, dir) = scratch_api();
        let path = format!("Content/edit-{}.verse", crate::api::uuid4());
        // The editor's cache already holds the new text, as it does once the write is shown.
        seed_cache(&path, "1\nthree\n");
        let args = json!({"relative_path": path, "content": "1\nthree\n"});
        let edit = file_edit_for_call(&api, "mcp__uefn__workspace_write_file", &args, &json!({"ok": true, "data": "written"}), Some("1\n2\n".into())).await.unwrap();
        assert_eq!((edit["before"].as_str(), edit["after"].as_str()), (Some("1\n2\n"), Some("1\nthree\n")));
        assert_eq!((edit["linesAdded"].as_i64(), edit["linesRemoved"].as_i64(), edit["kind"].as_str()), (Some(1), Some(1), Some("write")));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_file_that_was_not_there_before_counts_every_line_as_added() {
        let (api, dir) = scratch_api();
        let path = format!("Content/new-{}.verse", crate::api::uuid4());
        seed_cache(&path, "a\nb\n");
        let args = json!({"path": path, "content": "a\nb\n"});
        let edit = file_edit_for_call(&api, "Write", &args, &json!({"ok": true, "data": "ok"}), Some(String::new())).await.unwrap();
        assert_eq!(edit["before"], "");
        assert_eq!((edit["linesAdded"].as_i64(), edit["linesRemoved"].as_i64(), edit["kind"].as_str()), (Some(2), Some(0), Some("create")));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_read_has_no_file_edit_and_no_text_from_before() {
        let (api, dir) = scratch_api();
        let args = json!({"relative_path": "Content/a.verse"});
        assert_eq!(file_edit_for_call(&api, "workspace_read_file", &args, &json!({"ok": true, "data": "text"}), None).await, None);
        assert_eq!(before_write(&api, "workspace_read_file", &args).await, None);
        let _ = std::fs::remove_dir_all(dir);
    }
}
