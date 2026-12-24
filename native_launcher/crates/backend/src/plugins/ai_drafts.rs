//! The agents' AI-plugin tools (`backend/tools/panel/panel_ai_plugins.py`,
//! `panel_plugin_check.py`, `panel_plugin_data.py`, `ducky_plugin_find_repo`).
//!
//! The draft files (`<data>/ai_plugins/<id>/`) are read and written here: scaffold, list,
//! read, write, edit, move, delete. What runs plugin Python (lint and `py_compile`, the
//! icon's PIL resize, installs, the plugin test, its error log, npm vendoring, release
//! checks) is the plugin host's `ai_plugin_*` method (`plugin_host/panel_methods.py`).
//!
//! A shared draft keeps Python's rule: an agent overwrites only the version it last read
//! or wrote; the writer note (`locks/<sha256>.who.json`) says who saved it last, and the
//! same `locks/<sha256>.lock` file lock as the project writer keeps two saves apart.
#![allow(clippy::disallowed_methods)] // the file work runs inside spawn_blocking

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use regex::Regex;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use super::panel_methods::{forward, Route};
use super::store::{normalize_plugin_id, read_manifest, PLUGIN_MANIFEST};
use crate::api::project_paths::{resolve, text as path_text};
use crate::api::Api;
use crate::bridge::island_host;
use crate::store::pyjson::{dumps_indent4, float, pystr, repr, truthy};
use crate::tools::core::{arg_bool, arg_int, arg_str, error, text as shown, tool_json};
use crate::tools::{Called, Run};

type Fields = Map<String, Value>;
type Out = Result<Value, String>;

const DRAFTS: &str = "ai_plugins";
const SKIP_DIRS: [&str; 6] = ["scripts", "deploy", ".git", "__pycache__", ".venv", "node_modules"];
const SECRET_SUFFIXES: [&str; 4] = ["dat", "env", "pem", "key"];
const MAX_FILE_CHARS: usize = 512 * 1024;
/// A bigger file read without a line range comes back as its outline and first lines.
const OUTLINE_OVER_CHARS: usize = 48 * 1024;
const HEAD_LINES: usize = 150;
/// What an apply shows of one tried tool's answer.
const CALL_CHARS: usize = 2_000;
const TOOL_TRIES: usize = 20;
/// `backend.workspace.paths.HASH_HEX_CHARS`.
const HASH_HEX_CHARS: usize = 16;
/// `ducky_plugin_reference`'s recipe: the shipped skill `ducky/ai_plugins`.
const REFERENCE: &str = include_str!("../../../../../ducky_app/frontend/skill_packs/ducky/references/ai_plugins.md");

static OUTLINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"^\s*(?:(?:async\s+)?def\s+\w+|class\s+\w+",
        r"|(?:export\s+)?(?:default\s+)?(?:async\s+)?function\s*\*?\s*\w+",
        r"|(?:export\s+)?(?:const|let|var)\s+\w+\s*=\s*(?:async\s*)?(?:function|\([^)]*\)\s*=>|\w+\s*=>))",
        r#"|^\s{0,2}"[^"]+"\s*:"#,
    ))
    .expect("the outline pattern")
});

/// (chat id, lock key) to the hash of the file as that chat last read or wrote it.
/// ponytail: in memory; after a restart the writer note decides, as in Python.
static SEEN: LazyLock<Mutex<HashMap<(String, String), String>>> = LazyLock::new(Default::default);

fn app() -> Result<Arc<Api>, String> {
    island_host::app().cloned().ok_or_else(|| "Ducky's window is not in this process.".to_string())
}

fn answered(tool: &str, args: &Value, out: Out) -> Value {
    match out {
        Ok(value) => shown(tool_json(&value, arg_bool(args, "pretty"))),
        Err(message) => error(tool, message),
    }
}

macro_rules! tool {
    ($name:literal, $run:ident) => {
        ($name, (|args: Value, who: Value| -> Called {
            Box::pin(async move {
                let out = $run(&args, &who).await;
                answered($name, &args, out)
            })
        }) as Run)
    };
}

/// Register: the `ducky_plugin_*` tools.
pub fn tools() -> HashMap<&'static str, Run> {
    HashMap::from([
        tool!("ducky_plugin_scaffold", scaffold),
        tool!("ducky_plugin_list", list),
        tool!("ducky_plugin_read_file", read_file),
        tool!("ducky_plugin_write_file", write_file),
        tool!("ducky_plugin_edit_file", edit_file),
        tool!("ducky_plugin_apply", apply),
        tool!("ducky_plugin_search", search),
        tool!("ducky_plugin_move_file", move_file),
        tool!("ducky_plugin_delete_file", delete_file),
        tool!("ducky_plugin_delete_draft", delete_draft),
        tool!("ducky_plugin_validate", validate),
        tool!("ducky_plugin_install", install),
        tool!("ducky_plugin_set_icon", set_icon),
        tool!("ducky_plugin_vendor", vendor),
        tool!("ducky_plugin_release_check", release_check),
        tool!("ducky_plugin_test", test),
        tool!("ducky_plugin_errors", errors),
        tool!("ducky_plugin_find_repo", find_repo),
        tool!("ducky_plugin_reference", reference),
        tool!("ducky_plugin_data_scope", data_scope),
    ])
}

fn fields<const N: usize>(pairs: [(&str, Value); N]) -> Fields {
    pairs.into_iter().map(|(name, value)| (name.to_string(), value)).collect()
}

fn fail(message: impl Into<String>) -> Value {
    json!({"ok": false, "error": message.into()})
}

/// Run file work off the async workers, in the app's data folder.
async fn on_disk(work: impl FnOnce(&Path) -> Value + Send + 'static) -> Out {
    let data = app()?.repos.data_dir().to_path_buf();
    tokio::task::spawn_blocking(move || work(&data)).await.map_err(|stopped| stopped.to_string())
}

// --------------------------------------------------------------------------- paths, text

/// `_resolve_jailed`: `rel` inside `root`, never `..`, an absolute path or a drive.
/// ponytail: by the path's parts, not by resolving links; a link inside a draft is
/// followed. Resolve each target when drafts get links.
fn jailed(root: &Path, rel: &str) -> Result<(PathBuf, String), String> {
    let raw = rel.replace('\\', "/");
    let raw = raw.trim().trim_start_matches('/');
    if raw.is_empty() {
        return Err("path required".into());
    }
    let parts: Vec<&str> = raw.split('/').filter(|part| !part.is_empty() && *part != ".").collect();
    if parts.is_empty() || parts.contains(&"..") || raw.contains(':') || Path::new(raw).is_absolute() {
        return Err(format!("path escapes draft: {}", repr(&json!(rel))));
    }
    Ok((parts.iter().fold(root.to_path_buf(), |path, part| path.join(part)), parts.join("/")))
}

fn sha_hex(text: &str) -> String {
    Sha256::digest(text.as_bytes()).iter().map(|byte| format!("{byte:02x}")).collect()
}

/// `backend.workspace.paths.content_hash`.
fn content_hash(text: &str) -> String {
    sha_hex(text)[..HASH_HEX_CHARS].to_string()
}

/// `Path.read_text`: UTF-8 with its line ends read as `\n`; None when it can't be read.
fn read_text(path: &Path) -> Option<Result<String, ()>> {
    let bytes = fs::read(path).ok()?;
    Some(String::from_utf8(bytes).map(|text| text.replace("\r\n", "\n").replace('\r', "\n")).map_err(|_| ()))
}

/// `Path.write_text`: `\n` written as the OS's line end.
fn write_text(path: &Path, text: &str) -> std::io::Result<()> {
    fs::write(path, if cfg!(windows) { text.replace('\n', "\r\n") } else { text.to_string() })
}

/// `str.splitlines`.
fn splitlines(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut chars = text.char_indices().peekable();
    while let Some((at, ch)) = chars.next() {
        if matches!(ch, '\n' | '\r' | '\x0b' | '\x0c' | '\x1c' | '\x1d' | '\x1e' | '\u{85}' | '\u{2028}' | '\u{2029}') {
            out.push(&text[start..at]);
            start = at + ch.len_utf8();
            if ch == '\r' && chars.peek().is_some_and(|(_, next)| *next == '\n') {
                chars.next();
                start += 1;
            }
        }
    }
    if start < text.len() {
        out.push(&text[start..]);
    }
    out
}

/// `json.dumps(value, indent=2)`.
fn dumps_indent2(value: &Value) -> String {
    let lines: Vec<String> = dumps_indent4(value)
        .split('\n')
        .map(|line| {
            let pad = line.len() - line.trim_start_matches(' ').len();
            format!("{}{}", " ".repeat(pad / 2), &line[pad..])
        })
        .collect();
    lines.join("\n")
}

/// `str.title`.
fn title(text: &str) -> String {
    let mut out = String::new();
    let mut in_word = false;
    for ch in text.chars() {
        if ch.is_alphabetic() {
            if in_word { out.extend(ch.to_lowercase()) } else { out.extend(ch.to_uppercase()) }
            in_word = true;
        } else {
            out.push(ch);
            in_word = false;
        }
    }
    out
}

/// A path as Python sorts it on this OS (Windows ignores case), part by part.
fn sort_key(rel: &str) -> Vec<String> {
    rel.split('/').map(|part| if cfg!(windows) { part.to_lowercase() } else { part.to_string() }).collect()
}

// --------------------------------------------------------------------------- scaffold

fn minimal_manifest(pid: &str, label: &str, description: &str) -> Value {
    let label = Some(label.trim().to_string()).filter(|l| !l.is_empty()).unwrap_or_else(|| title(&pid.replace(['_', '-'], " ")));
    let description = Some(description.trim().to_string()).filter(|d| !d.is_empty()).unwrap_or_else(|| label.clone());
    json!({
        "id": pid,
        "kind": "plugin",
        "version": "1.0.0",
        "label": label,
        "description": description,
        "min_app_version": "1.0.0",
        "default_enabled": false,
        "secret_keys": [],
        "contributes": {
            "agent.tools": {"category": pid, "intent_pattern": format!(r"\\b{pid}\\b")},
            // Written from the backend's @api.action declarations at every validate and install.
            "automations": {"nodes": [], "templates": []},
        },
        "backend": {"entry": "backend", "register": "register"},
    })
}

fn skill_stub(pid: &str, label: &str) -> String {
    let func = pid.replace('-', "_");
    let safe = label.replace('"', "'");
    format!(
        "---\nname: {pid}\ndescription: \"{safe}: list, save and delete its records with the {func}_* tools.\"\nkeywords: \"{safe}, {func}, records\"\n---\n\n\
         # {label}\n\n## Tools\n\n- `{func}_list(kind?)` lists the records.\n- `{func}_save(item_id, fields)` creates or updates one.\n\
         - `{func}_delete(item_id)` removes one. Revert in Changes brings it back.\n\
         - Workflow nodes `{pid}.list`, `{pid}.save` and `{pid}.delete` do the same.\n\n\
         Describe each tool here as you add it, and when a chat should use it. Keep one topic per\n\
         `##` section: skill search points agents at a single section by its heading.\n"
    )
}

/// What a new draft starts with, shared with Python's `scaffold_ai_plugin`.
const REGISTER_STUB: &str = include_str!("../../../../../ducky_app/backend/tools/panel/plugin_stubs/backend.py.txt");
const PANEL_STUB: &str = include_str!("../../../../../ducky_app/backend/tools/panel/plugin_stubs/panel.html");

fn register_stub(pid: &str) -> String {
    REGISTER_STUB.replace("\r\n", "\n").replace("<PID>", pid).replace("<FN>", &pid.replace('-', "_"))
}

fn scaffold_draft(data: &Path, raw_id: &str, label: &str, description: &str, sharing: Option<bool>, panel: bool) -> Value {
    let pid = match normalize_plugin_id(raw_id) {
        Ok(pid) => pid,
        Err(message) => return fail(message),
    };
    if let Some(installed) = read_manifest(&data.join("uefn_plugins").join(&pid)) {
        let source = installed.get("source").filter(|s| truthy(s)).map(pystr).unwrap_or_else(|| "local".into());
        if source != "ai" {
            return fail(format!("Plugin id {} already installed from {} — pick another id or uninstall first", repr(&json!(pid)), repr(&json!(source))));
        }
    }
    let root = data.join(DRAFTS).join(&pid);
    if root.is_dir() && root.join(PLUGIN_MANIFEST).is_file() {
        return json!({"ok": false, "error": format!("Draft already exists: {pid} — use write/read tools or delete_draft"), "path": path_text(&root)});
    }
    let mut manifest = minimal_manifest(&pid, label, description);
    if let Some(sharing) = sharing {
        manifest["data_sharing"] = json!(sharing);
    }
    if panel {
        let label = manifest["label"].clone();
        manifest["contributes"]["ui.panels"] = json!([{"id": "main", "title": label, "icon": "duck", "entry": "ui/index.html"}]);
        manifest["contributes"]["header.buttons"] = json!([{"id": "main", "title": label, "icon": "duck", "action": "panel:main", "order": 50}]);
    }
    let skill = root.join("skills").join(&pid);
    let written = (|| -> std::io::Result<()> {
        fs::create_dir_all(root.join("backend"))?;
        fs::create_dir_all(&skill)?;
        if panel {
            fs::create_dir_all(root.join("ui"))?;
            write_text(&root.join("ui").join("index.html"), &PANEL_STUB.replace("\r\n", "\n"))?;
        }
        write_text(&root.join(PLUGIN_MANIFEST), &(dumps_indent2(&manifest) + "\n"))?;
        write_text(&root.join("backend").join("__init__.py"), &register_stub(&pid))?;
        write_text(&skill.join("SKILL.md"), &skill_stub(&pid, &pystr(&manifest["label"])))
    })();
    match written {
        Ok(()) => json!({"ok": true, "id": pid, "path": path_text(&root), "manifest": manifest}),
        Err(err) => fail(err.to_string()),
    }
}

async fn scaffold(args: &Value, who: &Value) -> Out {
    let api = app()?;
    let (id, label, description) = (arg_str(args, "id"), arg_str(args, "label"), arg_str(args, "description"));
    let sharing = args.get("data_sharing").filter(|v| !v.is_null()).map(truthy);
    let panel = arg_bool(args, "panel");
    let made = on_disk(move |data| scaffold_draft(data, &id, &label, &description, sharing, panel)).await?;
    // `note_draft_creator`: a swarm seat's draft is its group's (the trust its install gets).
    let group = arg_str(who, "group_id").trim().to_string();
    if truthy(&made["ok"]) && !group.is_empty() {
        forward(api, "ai_plugin_note_creator", Route::Shared, fields([("plugin_id", made["id"].clone()), ("group_id", json!(group))])).await?;
    }
    Ok(made)
}

// --------------------------------------------------------------------------- list

fn draft_rows(data: &Path) -> Vec<Value> {
    let mut children: Vec<PathBuf> = fs::read_dir(data.join(DRAFTS)).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect();
    children.sort_by_key(|path| sort_key(&path_text(path).replace('\\', "/")));
    children
        .iter()
        .map(|child| {
            let id = child.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            let man: Value = fs::read_to_string(child.join(PLUGIN_MANIFEST)).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
            let man = if man.is_object() { man } else { json!({}) };
            let label = man.get("label").filter(|v| truthy(v)).map(pystr).unwrap_or_else(|| id.clone());
            let version = man.get("version").filter(|v| truthy(v)).map(pystr).unwrap_or_default();
            json!({"id": id, "label": label, "version": version, "path": path_text(child)})
        })
        .collect()
}

fn walk(dir: &Path, base: &str, out: &mut Vec<String>) {
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let rel = if base.is_empty() { name.clone() } else { format!("{base}/{name}") };
        let path = entry.path();
        if path.is_dir() {
            if !SKIP_DIRS.contains(&name.as_str()) {
                walk(&path, &rel, out);
            }
        } else if path.is_file() {
            out.push(rel);
        }
    }
}

fn draft_files(data: &Path, raw_id: &str) -> Value {
    if !data.join(DRAFTS).is_dir() {
        return fail(format!("draft not found: {raw_id}"));
    }
    let pid = match normalize_plugin_id(raw_id) {
        Ok(pid) => pid,
        Err(message) => return fail(message),
    };
    let draft = data.join(DRAFTS).join(&pid);
    if !draft.is_dir() {
        return fail(format!("draft not found: {pid}"));
    }
    let mut files = Vec::new();
    walk(&draft, "", &mut files);
    files.sort_by_key(|rel| sort_key(rel));
    json!({"ok": true, "id": pid, "path": path_text(&draft), "files": files})
}

/// `_slim_installed_plugins`.
fn slim_installed(found: &Value) -> Vec<Value> {
    let rows = found["plugins"].as_array().into_iter().flatten().filter(|row| row.is_object());
    rows.filter_map(|row| {
        let id = row.get("id").filter(|v| truthy(v)).map(pystr).unwrap_or_default().trim().to_string();
        let or = |name: &str, default: &str| row.get(name).filter(|v| truthy(v)).map(pystr).unwrap_or_else(|| default.to_string());
        (!id.is_empty()).then(|| json!({"id": id, "label": or("label", &id), "version": or("version", ""), "source": or("source", ""), "enabled": truthy(&row["enabled"])}))
    })
    .collect()
}

async fn list(args: &Value, _who: &Value) -> Out {
    let sid = arg_str(args, "id").trim().to_string();
    if !sid.is_empty() {
        return on_disk(move |data| draft_files(data, &sid)).await;
    }
    let drafts = on_disk(|data| json!(draft_rows(data))).await?;
    let installed = crate::api::plugin_store::list_uefn_plugins(app()?, Fields::new()).await?;
    Ok(json!({"ok": true, "drafts": drafts, "installed": slim_installed(&installed)}))
}

// --------------------------------------------------------------------------- shared-draft writes

/// Who is calling: their chat id and the name a teammate reads (`_me`).
#[derive(Clone)]
struct Me {
    conv: String,
    name: String,
}

fn me(who: &Value) -> Me {
    let conv = arg_str(who, "conv_id").trim().to_string();
    let name = who.get("ducky_name").filter(|n| truthy(n)).map(pystr);
    let name = name.unwrap_or_else(|| if conv.is_empty() { "the person".into() } else { conv.chars().take(8).collect() });
    Me { conv, name }
}

/// `_lock_key`: the key the project writer locks the same file on.
fn lock_key(target: &Path) -> String {
    let real = path_text(&resolve(target));
    if cfg!(windows) { real.to_lowercase().replace('/', "\\") } else { real }
}

fn note_path(data: &Path, key: &str) -> PathBuf {
    data.join("locks").join(format!("{}.who.json", sha_hex(key)))
}

fn last_writer(data: &Path, key: &str) -> Value {
    fs::read_to_string(note_path(data, key)).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()).filter(Value::is_object).unwrap_or_else(|| json!({}))
}

fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or_default()
}

/// `_ago`.
fn ago(ts: &Value, at: f64) -> String {
    let Some(ts) = float(ts) else { return String::new() };
    let mins = ((at - ts) / 60.0).floor() as i64;
    if mins < 1 { "just now".into() } else if mins < 120 { format!("{mins} min ago") } else { format!("{} h ago", mins.div_euclid(60)) }
}

/// `_who`: who last saved the file.
fn who_of(note: &Value, at: f64) -> Value {
    if note.as_object().is_none_or(Map::is_empty) {
        return json!({"name": "someone outside the plugin tools (the person, a shell copy or another program)"});
    }
    let name = note.get("name").filter(|n| truthy(n)).map(pystr).unwrap_or_else(|| "another agent".into());
    let chat = note.get("conv_id").filter(|n| truthy(n)).map(pystr).unwrap_or_default();
    json!({"name": name, "chat_id": chat, "when": ago(&note["ts"], at)})
}

fn seen(conv: &str, key: &str) -> Option<String> {
    SEEN.lock().unwrap_or_else(|e| e.into_inner()).get(&(conv.to_string(), key.to_string())).cloned()
}

fn set_seen(conv: &str, key: &str, hash: Option<String>) {
    let mut map = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    let at = (conv.to_string(), key.to_string());
    match hash {
        Some(hash) => map.insert(at, hash),
        None => map.remove(&at),
    };
}

/// `_stale_reason`: why overwriting now would erase someone's change, and who.
fn stale_reason(found: &str, base: Option<&str>, note: &Value, conv: &str, at: f64) -> Option<(&'static str, Value)> {
    if found.is_empty() {
        return None; // a new file
    }
    let theirs = note["hash"] == found;
    let mine = note["conv_id"] == conv && theirs;
    if let Some(base) = base {
        if base == found {
            return None;
        }
        return Some(("changed it after you last read it", who_of(if mine || !theirs { &Value::Null } else { note }, at)));
    }
    // Never read here: refuse only over a version another agent wrote.
    let noted = note.as_object().is_some_and(|n| !n.is_empty());
    (noted && !mine && theirs).then(|| ("saved this version, and you have not read it yet", who_of(note, at)))
}

/// The OS lock both backends take for a file (`process_file_lock`).
fn hold(data: &Path, key: &str) -> Result<fs::File, String> {
    let locks = data.join("locks");
    fs::create_dir_all(&locks).map_err(|e| e.to_string())?;
    let file = fs::OpenOptions::new().read(true).append(true).create(true).open(locks.join(format!("{}.lock", sha_hex(key)))).map_err(|e| e.to_string())?;
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(fs::TryLockError::WouldBlock) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
            Err(fs::TryLockError::WouldBlock) => return Err(format!("timed out waiting for file lock: {key}")),
            Err(fs::TryLockError::Error(err)) => return Err(err.to_string()),
        }
    }
}

fn file_hash(target: &Path) -> String {
    fs::read(target).map(|bytes| content_hash(&String::from_utf8_lossy(&bytes).replace("\r\n", "\n").replace('\r', "\n"))).unwrap_or_default()
}

/// `write_ai_plugin_file`. `max_chars` None: an edit, judged by what it adds.
fn write_draft_file(data: &Path, me: &Me, raw_id: &str, path: &str, content: &str, max_chars: Option<usize>, expected: Option<&str>) -> Value {
    let pid = match normalize_plugin_id(raw_id) {
        Ok(pid) => pid,
        Err(message) => return fail(message),
    };
    let root = data.join(DRAFTS).join(&pid);
    if !root.is_dir() {
        return fail(format!("draft not found: {pid} — call ducky_plugin_scaffold first"));
    }
    let (target, rel) = match jailed(&root, path) {
        Ok(found) => found,
        Err(message) => return fail(message),
    };
    if let Some(max) = max_chars.filter(|max| content.chars().count() > *max) {
        return fail(format!("content exceeds {max} chars"));
    }
    let suffix = target.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
    if SECRET_SUFFIXES.contains(&suffix.as_str()) {
        let name = target.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        return fail(format!("refusing secret-looking file: {name}"));
    }
    let mut text = content.to_string();
    if rel == PLUGIN_MANIFEST {
        // Keep plugin.json's id the folder's.
        let mut parsed: Value = match serde_json::from_str(&text) {
            Ok(parsed) => parsed,
            Err(err) => return fail(format!("plugin.json invalid JSON: {err}")),
        };
        let Some(manifest) = parsed.as_object_mut() else { return fail("plugin.json must be an object") };
        manifest.insert("id".into(), json!(pid));
        text = dumps_indent2(&parsed) + "\n";
    }
    if !text.ends_with('\n') {
        text.push('\n');
    }
    if let Some(parent) = target.parent() {
        if let Err(err) = fs::create_dir_all(parent) {
            return fail(err.to_string());
        }
    }
    let key = lock_key(&target);
    let _held = match hold(data, &key) {
        Ok(held) => held,
        Err(message) => return fail(message),
    };
    let found = file_hash(&target);
    let at = now();
    let base = expected.map(str::to_string).or_else(|| seen(&me.conv, &key));
    if let Some((why, who)) = stale_reason(&found, base.as_deref(), &last_writer(data, &key), &me.conv, at) {
        set_seen(&me.conv, &key, None);
        let chat = pystr(&who["chat_id"]);
        let by = format!("{}{}", pystr(&who["name"]), if chat.is_empty() { String::new() } else { format!(" (chat {chat})") });
        let when = Some(pystr(&who["when"])).filter(|w| !w.is_empty() && who.get("when").is_some()).map(|w| format!(" {w}")).unwrap_or_default();
        return json!({"ok": false, "stale": true, "id": pid, "path": rel, "hash": found, "changed_by": who, "error": format!(
            "NOT SAVED: {by}{when} {why}: {rel}. Saving would erase their work. Do this: 1) ducky_plugin_read_file {rel} again, 2) make your change on top \
             of theirs with ducky_plugin_edit_file. To replace their version on purpose, pass expected_hash=\"{found}\".")});
    }
    let name = target.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let tmp = target.with_file_name(format!(".{name}.{}.tmp", std::process::id()));
    // Atomic: a reader never sees half a file.
    if let Err(err) = write_text(&tmp, &text).and_then(|()| fs::rename(&tmp, &target)) {
        let _ = fs::remove_file(&tmp);
        return fail(err.to_string());
    }
    let hash = content_hash(&text);
    set_seen(&me.conv, &key, Some(hash.clone()));
    let note = json!({"conv_id": me.conv, "name": me.name, "hash": hash, "ts": at});
    let _ = fs::write(note_path(data, &key), crate::store::pyjson::dumps_ascii(&note));
    json!({"ok": true, "id": pid, "path": rel, "bytes": text.len(), "hash": hash})
}

async fn write_file(args: &Value, who: &Value) -> Out {
    let me = me(who);
    let (id, path, content) = (arg_str(args, "id"), arg_str(args, "path"), arg_str(args, "content"));
    let expected = Some(arg_str(args, "expected_hash")).filter(|h| !h.is_empty());
    on_disk(move |data| write_draft_file(data, &me, &id, &path, &content, Some(MAX_FILE_CHARS), expected.as_deref())).await
}

// --------------------------------------------------------------------------- read, edit

/// `_read_slice`.
fn read_slice(pid: &str, rel: &str, content: &str, start: i64, end: i64) -> Value {
    let lines = splitlines(content);
    let count = lines.len() as i64;
    if start != 0 || end != 0 {
        let first = (if start == 0 { 1 } else { start }).max(1);
        let last = (if end == 0 { count } else { end }).min(count);
        if first > last {
            return fail(format!("no lines {first}-{last}: the file has {count} lines"));
        }
        let picked = lines[(first - 1) as usize..last as usize].join("\n") + "\n";
        return json!({"ok": true, "id": pid, "path": rel, "start_line": first, "end_line": last, "total_lines": count, "content": picked});
    }
    let size = content.chars().count();
    if size > OUTLINE_OVER_CHARS {
        let outline: Vec<String> = lines.iter().enumerate().filter(|(_, line)| OUTLINE.is_match(line)).take(400)
            .map(|(n, line)| format!("{}: {}", n + 1, line.trim().chars().take(120).collect::<String>())).collect();
        let head = lines.iter().take(HEAD_LINES).copied().collect::<Vec<_>>().join("\n") + "\n";
        let hint = format!(
            "{rel} is {} KB, so this is its outline and first {HEAD_LINES} lines. Read the part you need with start_line/end_line, and change it with \
             ducky_plugin_edit_file instead of rewriting the file.",
            size / 1024
        );
        return json!({"ok": true, "id": pid, "path": rel, "partial": true, "total_lines": count, "outline": outline, "content": head, "hint": hint});
    }
    // ponytail: Python's 512 KB cut after this never runs (the outline starts at 48 KB).
    json!({"ok": true, "id": pid, "path": rel, "content": content})
}

fn read_draft_file(data: &Path, me: &Me, raw_id: &str, path: &str, start: i64, end: i64) -> Value {
    let pid = match normalize_plugin_id(raw_id) {
        Ok(pid) => pid,
        Err(message) => return fail(message),
    };
    let root = data.join(DRAFTS).join(&pid);
    if !root.is_dir() {
        return fail(format!("draft not found: {pid}"));
    }
    let target = match jailed(&root, path) {
        Ok((target, _)) => target,
        Err(message) => return fail(message),
    };
    if !target.is_file() {
        return fail(format!("file not found: {path}"));
    }
    let content = match read_text(&target) {
        Some(Ok(content)) => content,
        Some(Err(())) => return fail("file is not UTF-8 text"),
        None => return fail(format!("file not found: {path}")),
    };
    let rel = path.replace('\\', "/");
    let key = lock_key(&target);
    let hash = content_hash(&content);
    set_seen(&me.conv, &key, Some(hash.clone()));
    let note = last_writer(data, &key);
    let mut out = read_slice(&pid, &rel, &content, start, end);
    if truthy(&out["ok"]) {
        out["hash"] = json!(hash);
        let noted = note.as_object().is_some_and(|n| !n.is_empty());
        if noted && note["conv_id"] != me.conv.as_str() && note["hash"] == hash.as_str() {
            // Tell the reader up front that a teammate is in this file, before it plans a rewrite.
            let at = now();
            let name = note.get("name").filter(|n| truthy(n)).map(pystr).unwrap_or_else(|| "Another agent".into());
            out["last_changed_by"] = who_of(&note, at);
            out["note"] = json!(format!("{name} changed this file {}: edit it with ducky_plugin_edit_file, never rewrite it whole.", ago(&note["ts"], at)));
        }
    }
    out
}

/// `ui/app.js:120-180` as (path, first line, last line); a plain path is the whole file.
fn with_lines(asked: &str) -> (&str, i64, i64) {
    let ranged = || {
        let (path, lines) = asked.rsplit_once(':')?;
        let (first, last) = lines.split_once('-').unwrap_or((lines, lines));
        Some((path, first.trim().parse().ok()?, last.trim().parse().ok()?))
    };
    ranged().unwrap_or((asked, 0, 0))
}

async fn read_file(args: &Value, who: &Value) -> Out {
    let me = me(who);
    let paths: Vec<String> = args["paths"].as_array().into_iter().flatten().map(pystr).filter(|p| !p.trim().is_empty()).collect();
    if !paths.is_empty() {
        let id = arg_str(args, "id");
        return on_disk(move |data| {
            let files = paths.iter().map(|asked| {
                let (path, start, end) = with_lines(asked);
                let mut row = read_draft_file(data, &me, &id, path, start, end);
                row["path"] = json!(path);
                if let Some(row) = row.as_object_mut() {
                    row.remove("id");
                }
                row
            });
            json!({"ok": true, "files": files.collect::<Vec<_>>()})
        })
        .await;
    }
    let (id, path) = (arg_str(args, "id"), arg_str(args, "path"));
    let (start, end) = (arg_int(args, "start_line")?, arg_int(args, "end_line")?);
    on_disk(move |data| read_draft_file(data, &me, &id, &path, start, end)).await
}

/// `edit_ai_plugin_file`: replace an exact snippet (unique unless `replace_all`).
fn edit_draft_file(data: &Path, me: &Me, raw_id: &str, path: &str, old: &str, new: &str, replace_all: bool) -> Value {
    if old.is_empty() {
        return fail("old_string is empty: to create a file use ducky_plugin_write_file");
    }
    if new.chars().count() > MAX_FILE_CHARS {
        return fail(format!("new_string exceeds {MAX_FILE_CHARS} chars"));
    }
    let mut result = Value::Null;
    for _ in 0..3 {
        // another agent saved between our read and write: redo on theirs
        let pid = match normalize_plugin_id(raw_id) {
            Ok(pid) => pid,
            Err(message) => return fail(message),
        };
        let target = match jailed(&data.join(DRAFTS).join(&pid), path) {
            Ok((target, _)) => target,
            Err(message) => return fail(message),
        };
        let Some(Ok(text)) = read_text(&target) else { return fail(format!("file not found or not UTF-8 text: {path}")) };
        let count = text.matches(old).count();
        if count == 0 {
            return fail("old_string was not found: read those lines again (start_line/end_line) and copy them exactly");
        }
        if count > 1 && !replace_all {
            return fail(format!("old_string is in the file {count} times: add surrounding lines so it is unique, or pass replace_all=true"));
        }
        // Judged by what it adds; the snippet match is its own check, so it overwrites
        // exactly the text it just read.
        result = write_draft_file(data, me, &pid, path, &text.replace(old, new), None, Some(&content_hash(&text)));
        if truthy(&result["ok"]) {
            result["replacements"] = json!(if replace_all { count } else { 1 });
            return result;
        }
        if !truthy(&result["stale"]) {
            return result;
        }
    }
    result
}

async fn edit_file(args: &Value, who: &Value) -> Out {
    let me = me(who);
    let [id, path, old, new] = ["id", "path", "old_string", "new_string"].map(|name| arg_str(args, name));
    let replace_all = arg_bool(args, "replace_all");
    on_disk(move |data| edit_draft_file(data, &me, &id, &path, &old, &new, replace_all)).await
}

// --------------------------------------------------------------------------- many changes at once

/// One file of an apply: its text before and as the changes leave it (None: no file).
struct Planned {
    rel: String,
    target: PathBuf,
    before: Option<String>,
    after: Option<String>,
    /// A whole new text was given over a file that was there: the caller must have read it.
    replaced: bool,
}

fn planned<'a>(files: &'a mut Vec<Planned>, root: &Path, path: &str) -> Result<&'a mut Planned, String> {
    let (target, rel) = jailed(root, path)?;
    if let Some(at) = files.iter().position(|file| file.rel == rel) {
        return Ok(&mut files[at]);
    }
    let before = match read_text(&target) {
        Some(Ok(text)) => Some(text),
        Some(Err(())) => return Err("not UTF-8 text".into()),
        None => None,
    };
    files.push(Planned { rel, target, after: before.clone(), before, replaced: false });
    Ok(files.last_mut().expect("just pushed"))
}

/// One exact replacement, as [`edit_draft_file`] makes it.
fn replaced(text: &str, edit: &Value) -> Result<String, String> {
    let (old, new) = (arg_str(edit, "old_string"), arg_str(edit, "new_string"));
    if old.is_empty() {
        return Err("old_string is empty: give content for a new file".into());
    }
    let start: String = old.trim_start().lines().next().unwrap_or_default().chars().take(60).collect();
    match text.matches(&old).count() {
        0 => Err(format!("old_string was not found (it starts {start:?}): copy it from the file exactly")),
        n if n > 1 && !arg_bool(edit, "replace_all") => Err(format!("old_string is there {n} times (it starts {start:?}): add lines around it, or replace_all")),
        _ => Ok(text.replace(&old, &new)),
    }
}

/// One entry of `changes` on the texts so far.
fn plan_change(files: &mut Vec<Planned>, root: &Path, change: &Value) -> Result<(), String> {
    let path = arg_str(change, "path");
    let to = arg_str(change, "to");
    let fixed = |path: &str| jailed(root, path).is_ok_and(|(_, rel)| rel == PLUGIN_MANIFEST);
    if (arg_bool(change, "delete") || !to.is_empty()) && (fixed(&path) || fixed(&to)) {
        return Err("plugin.json stays where it is: edit it instead".into());
    }
    let file = planned(files, root, &path)?;
    if arg_bool(change, "delete") {
        return file.after.take().map(|_| ()).ok_or_else(|| "file not found".into());
    }
    if !to.is_empty() {
        let text = file.after.take().ok_or("file not found")?;
        let dest = planned(files, root, &to)?;
        if dest.after.is_some() {
            return Err(format!("{to} already exists"));
        }
        dest.after = Some(text);
        return Ok(());
    }
    if let Some(content) = change.get("content").filter(|c| !c.is_null()) {
        file.replaced = file.before.is_some();
        // A JSON file may be given as the object itself.
        file.after = Some(if content.is_string() { pystr(content) } else { dumps_indent2(content) });
        return Ok(());
    }
    let one = [change.clone()];
    let edits = match change["edits"].as_array() {
        Some(edits) => edits.as_slice(),
        None if change.get("old_string").is_some() => &one,
        None => return Err("give content, old_string and new_string, edits, to or delete".into()),
    };
    let mut text = file.after.clone().ok_or("file not found: give content to create it")?;
    for edit in edits {
        text = replaced(&text, edit)?;
    }
    file.after = Some(text);
    Ok(())
}

/// Put back what an apply wrote before one of its files could not be saved.
fn put_back(done: &[&Planned]) {
    for file in done {
        let _ = match &file.before {
            Some(text) => write_text(&file.target, text),
            None => fs::remove_file(&file.target),
        };
    }
}

/// Every change or none: the texts are worked out first, then written.
fn apply_changes(data: &Path, me: &Me, raw_id: &str, changes: &[Value]) -> Value {
    let pid = match normalize_plugin_id(raw_id) {
        Ok(pid) => pid,
        Err(message) => return fail(message),
    };
    let root = data.join(DRAFTS).join(&pid);
    if !root.is_dir() {
        return fail(format!("draft not found: {pid} — call ducky_plugin_scaffold first"));
    }
    let mut files = Vec::new();
    let mut errors: Vec<String> = Vec::new();
    for (n, change) in changes.iter().enumerate() {
        if let Err(why) = plan_change(&mut files, &root, change) {
            errors.push(format!("change {} ({}): {why}", n + 1, arg_str(change, "path")));
        }
    }
    for file in files.iter().filter(|file| file.replaced) {
        let key = lock_key(&file.target);
        let found = content_hash(file.before.as_deref().unwrap_or_default());
        if let Some((why, who)) = stale_reason(&found, seen(&me.conv, &key).as_deref(), &last_writer(data, &key), &me.conv, now()) {
            errors.push(format!("{}: {} {why}. Read it again, then change it with edits on top of theirs.", file.rel, pystr(&who["name"])));
        }
    }
    if !errors.is_empty() {
        return json!({"ok": false, "id": pid, "error": "Nothing was saved.", "errors": errors});
    }
    let mut done: Vec<&Planned> = Vec::new();
    for file in files.iter().filter(|file| file.before != file.after) {
        let out = match &file.after {
            // Exactly over the text it was worked out from: a save in between is refused.
            Some(text) => write_draft_file(data, me, &pid, &file.rel, text, None, Some(&file.before.as_deref().map(content_hash).unwrap_or_default())),
            None => fs::remove_file(&file.target).map_or_else(|err| fail(err.to_string()), |()| json!({"ok": true})),
        };
        if !truthy(&out["ok"]) {
            put_back(&done);
            return json!({"ok": false, "id": pid, "error": format!("Nothing was saved. {}: {}", file.rel, pystr(&out["error"]))});
        }
        done.push(file);
    }
    json!({"ok": true, "id": pid, "saved": done.iter().map(|file| file.rel.clone()).collect::<Vec<_>>()})
}

/// A called tool's answer, short enough for a reply.
fn brief(answer: &Value) -> Value {
    let body = answer["content"][0]["text"].as_str().unwrap_or_default();
    match serde_json::from_str::<Value>(body) {
        Ok(value) if body.len() <= CALL_CHARS => value,
        _ if body.chars().count() > CALL_CHARS => json!(body.chars().take(CALL_CHARS).collect::<String>() + "…"),
        _ => json!(body),
    }
}

/// Save, install, and try the tools named in `calls`: the whole round of one change.
async fn apply(args: &Value, who: &Value) -> Out {
    let me = me(who);
    let id = arg_str(args, "id");
    let changes = args["changes"].as_array().cloned().unwrap_or_default();
    let mut out = on_disk(move |data| apply_changes(data, &me, &id, &changes)).await?;
    if !truthy(&out["ok"]) || args["install"] == false {
        return Ok(out);
    }
    let put = install(args, who).await?;
    out["installed"] = json!(truthy(&put["ok"]));
    if !truthy(&put["ok"]) {
        out["ok"] = json!(false);
        out["errors"] = put.get("errors").cloned().unwrap_or_else(|| json!([pystr(&put["error"])]));
        out["hint"] = json!("The draft has your changes; the installed plugin runs on as it was. Fix these and apply again.");
        return Ok(out);
    }
    if put["enabled"] == false {
        out["hint"] = json!("The plugin is off: ducky_store_set_enabled(id, true).");
    }
    if let Some(warnings) = put["warnings"].as_array().filter(|w| !w.is_empty()) {
        out["warnings"] = json!(format!("{}, ducky_plugin_validate lists them", warnings.len()));
    }
    if truthy(&put["load_errors"]) {
        out["ok"] = json!(false);
        out["load_errors"] = put["load_errors"].clone();
        return Ok(out);
    }
    let mut answers = Vec::new();
    for call in args["calls"].as_array().into_iter().flatten() {
        let asked = json!({"name": call["name"], "arguments": call.get("arguments").cloned().unwrap_or_else(|| json!({}))});
        let mut result = brief(&crate::mcp::dispatch::ducky_call_tool(asked.clone(), who.clone()).await);
        // A plugin in a host of its own registers there a moment after the install answered.
        for _ in 0..TOOL_TRIES {
            if result["fail"] != "not_found" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
            result = brief(&crate::mcp::dispatch::ducky_call_tool(asked.clone(), who.clone()).await);
        }
        answers.push(json!({"name": call["name"], "result": result}));
    }
    if !answers.is_empty() {
        out["calls"] = json!(answers);
    }
    Ok(out)
}

/// Lines of a draft's text files that hold `pattern`, as `path:line: text`.
fn search_draft(data: &Path, raw_id: &str, pattern: &str, regex: bool, under: &str, limit: usize) -> Value {
    let listed = draft_files(data, raw_id);
    if !truthy(&listed["ok"]) {
        return listed;
    }
    if pattern.is_empty() {
        return fail("Give a pattern.");
    }
    let source = if regex { pattern.to_string() } else { regex::escape(pattern) };
    let finder = match regex::RegexBuilder::new(&source).case_insensitive(true).build() {
        Ok(finder) => finder,
        Err(err) => return fail(format!("bad pattern: {err}")),
    };
    let root = PathBuf::from(pystr(&listed["path"]));
    let under = under.replace('\\', "/");
    let (mut hits, mut total) = (Vec::new(), 0);
    for rel in listed["files"].as_array().into_iter().flatten().filter_map(Value::as_str) {
        let library = rel.contains("/vendor/") || rel.contains(".min.");
        if !rel.starts_with(&under) || (library && under.is_empty()) {
            continue;
        }
        let Some(Ok(text)) = read_text(&root.join(rel)) else { continue };
        for (n, line) in text.lines().enumerate().filter(|(_, line)| finder.is_match(line)) {
            total += 1;
            if hits.len() < limit {
                hits.push(format!("{rel}:{}: {}", n + 1, line.trim().chars().take(240).collect::<String>()));
            }
        }
    }
    json!({"ok": true, "total": total, "matches": hits})
}

async fn search(args: &Value, _who: &Value) -> Out {
    let [id, pattern, path] = ["id", "pattern", "path"].map(|name| arg_str(args, name));
    let limit = Some(arg_int(args, "limit")?).filter(|limit| *limit > 0).unwrap_or(60).min(500) as usize;
    let regex = arg_bool(args, "regex");
    on_disk(move |data| search_draft(data, &id, &pattern, regex, &path, limit)).await
}

// --------------------------------------------------------------------------- move, delete

/// `_draft_target`: (id, root, target, rel), never the draft itself or its plugin.json.
fn draft_target(data: &Path, raw_id: &str, path: &str) -> Result<(String, PathBuf, PathBuf, String), String> {
    let pid = normalize_plugin_id(raw_id)?;
    let root = data.join(DRAFTS).join(&pid);
    if !root.is_dir() {
        return Err(format!("draft not found: {pid}"));
    }
    let (target, rel) = jailed(&root, path)?;
    if rel == PLUGIN_MANIFEST {
        return Err("plugin.json stays where it is: edit it instead".into());
    }
    Ok((pid, root, target, rel))
}

fn move_draft_file(data: &Path, raw_id: &str, path: &str, to: &str) -> Value {
    let found = draft_target(data, raw_id, path).and_then(|from| Ok((from, draft_target(data, raw_id, to)?)));
    let ((pid, _, source, from), (_, _, dest, rel_to)) = match found {
        Ok(found) => found,
        Err(message) => return fail(message),
    };
    if !source.exists() {
        return fail(format!("not found: {path}"));
    }
    if dest.exists() {
        return fail(format!("{to} already exists: move it to a new path"));
    }
    if dest.starts_with(&source) {
        return fail("a folder can't move inside itself");
    }
    let moved = dest.parent().map_or(Ok(()), fs::create_dir_all).and_then(|()| fs::rename(&source, &dest));
    match moved {
        Ok(()) => json!({"ok": true, "id": pid, "from": from, "to": rel_to}),
        Err(err) => fail(err.to_string()),
    }
}

async fn move_file(args: &Value, _who: &Value) -> Out {
    let [id, path, to] = ["id", "path", "to"].map(|name| arg_str(args, name));
    on_disk(move |data| move_draft_file(data, &id, &path, &to)).await
}

fn delete_draft_file(data: &Path, raw_id: &str, path: &str, recursive: bool) -> Value {
    let (pid, _, target, rel) = match draft_target(data, raw_id, path) {
        Ok(found) => found,
        Err(message) => return fail(message),
    };
    if !target.exists() {
        return fail(format!("not found: {path}"));
    }
    if target.is_dir() {
        if !recursive {
            return fail(format!("{rel} is a folder: pass recursive=true to delete it and everything in it"));
        }
        let mut files = Vec::new();
        walk_all(&target, &mut files);
        return match fs::remove_dir_all(&target) {
            Ok(()) => json!({"ok": true, "id": pid, "deleted": rel, "files": files.len()}),
            Err(err) => fail(err.to_string()),
        };
    }
    match fs::remove_file(&target) {
        Ok(()) => json!({"ok": true, "id": pid, "deleted": rel, "files": 1}),
        Err(err) => fail(err.to_string()),
    }
}

/// Every file under `dir`, skipped folders too (`rglob`).
fn walk_all(dir: &Path, out: &mut Vec<PathBuf>) {
    for path in fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path()) {
        if path.is_dir() { walk_all(&path, out) } else if path.is_file() { out.push(path) }
    }
}

async fn delete_file(args: &Value, _who: &Value) -> Out {
    let [id, path] = ["id", "path"].map(|name| arg_str(args, name));
    let recursive = arg_bool(args, "recursive");
    on_disk(move |data| delete_draft_file(data, &id, &path, recursive)).await
}

fn remove_draft(data: &Path, raw_id: &str) -> Value {
    let pid = match normalize_plugin_id(raw_id) {
        Ok(pid) => pid,
        Err(message) => return fail(message),
    };
    let root = data.join(DRAFTS).join(&pid);
    if !root.is_dir() {
        return fail(format!("draft not found: {pid}"));
    }
    match fs::remove_dir_all(&root) {
        Ok(()) => json!({"ok": true, "id": pid, "deleted": true}),
        Err(err) => fail(err.to_string()),
    }
}

async fn delete_draft(args: &Value, _who: &Value) -> Out {
    if !arg_bool(args, "confirm") {
        return Ok(fail("confirm=true required to delete draft"));
    }
    let id = arg_str(args, "id");
    on_disk(move |data| remove_draft(data, &id)).await
}

// --------------------------------------------------------------------------- the plugin host's

async fn host(method: &str, route: Route, args: Fields) -> Out {
    forward(app()?, method, route, args).await
}

fn plugin_id(args: &Value) -> Value {
    json!(arg_str(args, "id"))
}

async fn validate(args: &Value, _who: &Value) -> Out {
    host("ai_plugin_validate", Route::Shared, fields([("plugin_id", plugin_id(args))])).await
}

async fn install(args: &Value, _who: &Value) -> Out {
    host("ai_plugin_install", Route::Shared, fields([("plugin_id", plugin_id(args))])).await
}

async fn set_icon(args: &Value, _who: &Value) -> Out {
    host("ai_plugin_set_icon", Route::Shared, fields([("plugin_id", plugin_id(args)), ("image_path", json!(arg_str(args, "image_path")))])).await
}

async fn vendor(args: &Value, _who: &Value) -> Out {
    let id = arg_str(args, "id");
    let asked = id.clone();
    let draft = on_disk(move |data| match normalize_plugin_id(&asked) {
        Ok(pid) => json!(path_text(&data.join(DRAFTS).join(pid))),
        Err(message) => fail(message),
    })
    .await?;
    let Some(draft) = draft.as_str().map(str::to_string) else { return Ok(draft) };
    if !Path::new(&draft).is_dir() {
        return Ok(fail(format!("draft not found: {id} — call ducky_plugin_scaffold first")));
    }
    let files = args.get("files").filter(|f| f.is_array()).cloned().unwrap_or(Value::Null);
    let asked = fields([("draft", json!(draft)), ("package", json!(arg_str(args, "package"))), ("version", json!(arg_str(args, "version"))), ("files", files)]);
    host("ai_plugin_vendor", Route::Shared, asked).await
}

async fn release_check(args: &Value, _who: &Value) -> Out {
    let [repo, zip_path, run_id] = ["repo", "zip_path", "run_id"].map(|name| json!(arg_str(args, name)));
    host("ai_plugin_release_check", Route::Shared, fields([("plugin_id", plugin_id(args)), ("repo", repo), ("zip_path", zip_path), ("run_id", run_id)])).await
}

async fn test(args: &Value, _who: &Value) -> Out {
    host("ai_plugin_test", Route::Plugin, fields([("plugin_id", plugin_id(args)), ("repo", json!(arg_str(args, "repo")))])).await
}

async fn errors(args: &Value, _who: &Value) -> Out {
    let since = args.get("since").and_then(float).unwrap_or(0.0);
    let limit = Some(arg_int(args, "limit")?).filter(|limit| *limit != 0).unwrap_or(50);
    host("ai_plugin_errors", Route::Plugin, fields([("plugin_id", plugin_id(args)), ("since", json!(since)), ("limit", json!(limit))])).await
}

async fn find_repo(args: &Value, _who: &Value) -> Out {
    host("ai_plugin_find_repo", Route::Shared, fields([("plugin", json!(arg_str(args, "plugin")))])).await
}

/// `_strip_skill_frontmatter`.
fn strip_frontmatter(text: &str) -> String {
    let raw = text.trim_start_matches('\u{feff}');
    if !raw.starts_with("---") {
        return raw.trim().to_string();
    }
    let parts: Vec<&str> = raw.splitn(3, "---").collect();
    if parts.len() < 3 { raw.trim().to_string() } else { parts[2].trim().to_string() }
}

/// `_load_plugin_reference`: the recipe, then the live `api` list from the plugin host.
fn reference_text(body: &str, api_list: &str) -> String {
    let body = strip_frontmatter(body);
    if body.is_empty() {
        return "`ducky_plugin_list` is the census (drafts + installed). Never glob/shell AppData. Scaffold → write_file → every `@api.tool()` \
                action → validate → install → ducky_store_set_enabled (stop on needs_trust)."
            .into();
    }
    if api_list.is_empty() { body } else { format!("{}\n\n{api_list}\n", body.trim_end()) }
}

async fn reference(_args: &Value, _who: &Value) -> Out {
    // The recipe still helps without the list.
    let listed = match app() {
        Ok(api) => forward(api, "ai_plugin_api_markdown", Route::Shared, Fields::new()).await.unwrap_or_default(),
        Err(_) => Value::Null,
    };
    let api_list = if truthy(&listed["ok"]) { pystr(&listed["markdown"]) } else { String::new() };
    Ok(json!({"ok": true, "markdown": reference_text(REFERENCE, &api_list)}))
}

/// Show or switch where a plugin's data lives; a switch asks the person first.
async fn data_scope(args: &Value, who: &Value) -> Out {
    let api = app()?;
    let pid = arg_str(args, "id").trim().to_string();
    let asked = fields([("plugin_id", json!(pid)), ("scope", json!(arg_str(args, "scope").trim()))]);
    let found = forward(api.clone(), "ai_plugin_data_scope", Route::Shared, asked).await?;
    let Some(scope_id) = found.get("scope_id").filter(|_| truthy(&found["ok"])).map(pystr) else { return Ok(found) };
    let prompt = format!("Switch the whole app (every plugin, Workflows and General storage) to {}? Nothing is copied.", pystr(&found["label"]));
    if !crate::api::chats::confirm(&api, arg_str(who, "conv_id").trim(), &prompt, "Switch data").await {
        return Ok(fail("Cancelled — data scope unchanged."));
    }
    // The app is on one copy: the same switch as the scope bar and the Team picker.
    let out = forward(api, "plugin_scope_set", Route::Shared, fields([("plugin_id", json!(pid)), ("scope_id", json!(scope_id))])).await?;
    if out["needs"] == "first_share" {
        let team = out.get("team").filter(|t| truthy(t)).map(pystr).unwrap_or_else(|| "The team".into());
        let units = out.get("units").filter(|u| truthy(u)).cloned().unwrap_or_else(|| json!([]));
        return Ok(json!({"ok": false, "needs": "first_share", "units": units, "error": format!(
            "{team} has none of this plugin's files yet. Choose which to copy in the plugin's bar (Copy Local into the team).")}));
    }
    if out["ok"] == false {
        let why = out.get("error").filter(|e| truthy(e)).map(pystr).unwrap_or_else(|| "The switch didn't go through.".into());
        return Ok(fail(why));
    }
    let or_empty = |name: &str| out.get(name).cloned().unwrap_or_else(|| json!([]));
    Ok(json!({"ok": true, "scope": out.get("scope").cloned().unwrap_or(Value::Null), "switchedAll": or_empty("switchedAll"), "pendingAll": or_empty("pendingAll")}))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Temp(PathBuf);
    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    fn temp() -> Temp {
        let dir = std::env::temp_dir().join(format!("ducky-ai-drafts-{}", crate::api::uuid4()));
        fs::create_dir_all(&dir).unwrap();
        Temp(dir)
    }
    fn agent(conv: &str) -> Me {
        Me { conv: conv.into(), name: format!("seat {conv}") }
    }

    #[test]
    fn paths_stay_in_the_draft() {
        let root = Path::new("/d");
        assert_eq!(jailed(root, "\\a\\b.py").unwrap().1, "a/b.py");
        assert_eq!(jailed(root, "  ").unwrap_err(), "path required");
        for bad in ["../x", "a/../../x", "C:/x", "."] {
            assert!(jailed(root, bad).unwrap_err().starts_with("path escapes draft: "), "{bad}");
        }
    }

    #[test]
    fn text_helpers_read_as_pythons() {
        assert_eq!(splitlines("a\r\nb\rc\n\nd"), vec!["a", "b", "c", "", "d"]);
        assert_eq!(title("my plugin2go"), "My Plugin2Go");
        assert_eq!(dumps_indent2(&json!({"a": [1], "b": {}})), "{\n  \"a\": [\n    1\n  ],\n  \"b\": {}\n}");
        assert_eq!(content_hash("x").len(), HASH_HEX_CHARS);
        assert_eq!(strip_frontmatter("\u{feff}---\nname: x\n---\n\n# Body\n"), "# Body");
        assert_eq!(ago(&json!(0.0), 30.0), "just now");
        assert_eq!(ago(&json!(0.0), 7300.0), "2 h ago");
    }

    #[test]
    fn a_draft_is_scaffolded_once_and_its_files_listed() {
        let dir = temp();
        let made = scaffold_draft(&dir.0, "my-tool", "", "", Some(true), false);
        assert_eq!(made["ok"], true, "{made}");
        assert_eq!(made["manifest"]["label"], "My Tool");
        assert_eq!(made["manifest"]["data_sharing"], true);
        assert_eq!(made["manifest"]["contributes"]["agent.tools"]["intent_pattern"], r"\\bmy-tool\\b");
        let stub = fs::read_to_string(dir.0.join("ai_plugins/my-tool/backend/__init__.py")).unwrap();
        assert!(stub.contains("@api.action(name=\"list\"") && stub.contains("my_tool_save") && stub.contains("my-tool://item") && !stub.contains('<'));
        assert_eq!(scaffold_draft(&dir.0, "my-tool", "", "", None, false)["ok"], false);
        let listed = draft_files(&dir.0, "my-tool");
        assert_eq!(listed["files"], json!(["backend/__init__.py", "plugin.json", "skills/my-tool/SKILL.md"]));
        assert_eq!(draft_rows(&dir.0)[0]["label"], "My Tool");
        let tab = scaffold_draft(&dir.0, "tab", "", "", None, true);
        assert_eq!(tab["manifest"]["contributes"]["ui.panels"][0]["entry"], "ui/index.html");
        assert!(fs::read_to_string(dir.0.join("ai_plugins/tab/ui/index.html")).unwrap().contains("_kit/ducky.js"));
    }

    #[test]
    fn a_stale_write_is_refused_and_an_edit_lands_on_the_newest() {
        let dir = temp();
        scaffold_draft(&dir.0, "p", "", "", None, false);
        let (a, b) = (agent("a"), agent("b"));
        assert_eq!(write_draft_file(&dir.0, &a, "p", "x.py", "one", Some(MAX_FILE_CHARS), None)["ok"], true);
        // b never read it: a's version is not b's to overwrite.
        let refused = write_draft_file(&dir.0, &b, "p", "x.py", "two", Some(MAX_FILE_CHARS), None);
        assert_eq!(refused["stale"], true, "{refused}");
        assert!(pystr(&refused["error"]).starts_with("NOT SAVED: seat a (chat a) just now saved this version"));
        let read = read_draft_file(&dir.0, &b, "p", "x.py", 0, 0);
        assert_eq!(read["content"], "one\n");
        assert_eq!(read["last_changed_by"]["name"], "seat a");
        let edited = edit_draft_file(&dir.0, &b, "p", "x.py", "one", "three", false);
        assert_eq!(edited["replacements"], 1, "{edited}");
        // a's copy is now stale.
        assert_eq!(write_draft_file(&dir.0, &a, "p", "x.py", "four", Some(MAX_FILE_CHARS), None)["stale"], true);
        assert_eq!(write_draft_file(&dir.0, &a, "p", "k.env", "s", Some(MAX_FILE_CHARS), None)["error"], "refusing secret-looking file: k.env");
        let manifest = write_draft_file(&dir.0, &a, "p", "plugin.json", r#"{"id": "other"}"#, Some(MAX_FILE_CHARS), None);
        assert_eq!(manifest["ok"], true, "{manifest}");
        assert!(fs::read_to_string(dir.0.join("ai_plugins/p/plugin.json")).unwrap().contains("\"id\": \"p\""));
    }

    #[test]
    fn an_apply_changes_every_file_or_none() {
        let dir = temp();
        scaffold_draft(&dir.0, "p", "", "", None, false);
        let root = dir.0.join("ai_plugins/p");
        let read = |rel: &str| fs::read_to_string(root.join(rel)).map(|t| t.replace("\r\n", "\n")).ok();
        let (a, b) = (agent("a"), agent("b"));
        let made = apply_changes(&dir.0, &a, "p", &[json!({"path": "ui/a.js", "content": "one two two"}), json!({"path": "ui/b.json", "content": {"x": 1}})]);
        assert_eq!(made["saved"], json!(["ui/a.js", "ui/b.json"]), "{made}");
        assert_eq!(read("ui/b.json").unwrap(), "{\n  \"x\": 1\n}\n");
        // One bad edit: the good ones are not saved either, and every problem is named.
        let bad = apply_changes(&dir.0, &a, "p", &[
            json!({"path": "ui/a.js", "old_string": "one", "new_string": "1"}),
            json!({"path": "ui/a.js", "old_string": "two", "new_string": "2"}),
            json!({"path": "ui/none.js", "edits": [{"old_string": "x", "new_string": "y"}]}),
            json!({"path": "../out.js", "content": "x"}),
            json!({"path": "plugin.json", "delete": true}),
        ]);
        assert_eq!((bad["ok"].clone(), bad["errors"].as_array().unwrap().len()), (json!(false), 4), "{bad}");
        assert_eq!(read("ui/a.js").unwrap(), "one two two\n");
        // Later changes see the earlier ones; a file moves with its new text.
        let more = apply_changes(&dir.0, &a, "p", &[
            json!({"path": "ui/a.js", "edits": [{"old_string": "one", "new_string": "three"}, {"old_string": "two", "new_string": "2", "replace_all": true}]}),
            json!({"path": "ui/a.js", "to": "ui/c.js"}),
            json!({"path": "ui/b.json", "delete": true}),
        ]);
        assert_eq!(more["ok"], true, "{more}");
        assert_eq!((read("ui/a.js"), read("ui/b.json"), read("ui/c.js")), (None, None, Some("three 2 2\n".into())));
        // b never read it: a whole new text is refused, an edit lands.
        assert!(pystr(&apply_changes(&dir.0, &b, "p", &[json!({"path": "ui/c.js", "content": "mine"})])["errors"]).contains("seat a"));
        assert_eq!(apply_changes(&dir.0, &b, "p", &[json!({"path": "ui/c.js", "old_string": "three", "new_string": "3"})])["ok"], true);
        // A file that can't be saved puts the ones before it back.
        let half = apply_changes(&dir.0, &b, "p", &[json!({"path": "ui/c.js", "old_string": "3", "new_string": "4"}), json!({"path": "k.pem", "content": "x"})]);
        assert!(pystr(&half["error"]).starts_with("Nothing was saved. k.pem"), "{half}");
        assert_eq!(read("ui/c.js").unwrap(), "3 2 2\n");
    }

    #[test]
    fn a_draft_is_searched_and_read_in_parts() {
        let dir = temp();
        scaffold_draft(&dir.0, "p", "", "", None, true);
        let found = search_draft(&dir.0, "p", "KEY_OF(", false, "", 2);
        assert_eq!((found["total"].as_i64(), found["matches"].as_array().map(Vec::len)), (Some(3), Some(2)), "{found}");
        assert!(pystr(&found["matches"][0]).starts_with("backend/__init__.py:"));
        assert_eq!(search_draft(&dir.0, "p", r"^\s+def \w+_item", true, "backend", 60)["total"], 3);
        assert_eq!(search_draft(&dir.0, "p", "key_of", false, "ui/", 60)["total"], 0);
        assert_eq!(search_draft(&dir.0, "p", "(", true, "", 60)["ok"], false);
        assert_eq!(with_lines("ui/app.js:12-40"), ("ui/app.js", 12, 40));
        assert_eq!(with_lines("ui/app.js:7"), ("ui/app.js", 7, 7));
        assert_eq!(with_lines("ui/app.js"), ("ui/app.js", 0, 0));
    }

    #[test]
    fn move_and_delete_keep_the_manifest() {
        let dir = temp();
        scaffold_draft(&dir.0, "p", "", "", None, false);
        assert_eq!(move_draft_file(&dir.0, "p", "plugin.json", "x.json")["error"], "plugin.json stays where it is: edit it instead");
        assert_eq!(move_draft_file(&dir.0, "p", "skills", "skills/inner")["error"], "a folder can't move inside itself");
        assert_eq!(move_draft_file(&dir.0, "p", "skills", "tests/skills")["to"], "tests/skills");
        assert_eq!(delete_draft_file(&dir.0, "p", "tests", false)["ok"], false);
        assert_eq!(delete_draft_file(&dir.0, "p", "tests", true)["files"], 1);
        assert_eq!(remove_draft(&dir.0, "p")["deleted"], true);
    }

    #[test]
    fn a_big_file_reads_as_its_outline() {
        let body = format!("def first():\n{}", "    x = 1\n".repeat(6000));
        let out = read_slice("p", "a.py", &body, 0, 0);
        assert_eq!(out["partial"], true);
        assert_eq!(out["outline"], json!(["1: def first():"]));
        assert_eq!(read_slice("p", "a.py", "a\nb\nc\n", 2, 9)["content"], "b\nc\n");
        assert_eq!(read_slice("p", "a.py", "a\n", 3, 0)["error"], "no lines 3-1: the file has 1 lines");
    }
}
