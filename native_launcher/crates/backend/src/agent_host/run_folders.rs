//! Folders a workflow run lends to the agents doing its steps (`backend/workspace/run_folders.py`).
//!
//! A workflow names folders in its text inputs (an "Output root folder"). While one of its
//! Agent steps works, Ducky's file tools reach those folders for that step's chat only. The
//! grants live in `<app data>/run_folders.json`, the same file Python reads and writes, so
//! every process sees them; each one expires on its own, so a crash never leaves one open.
//!
//! ponytail: paths are normalized lexically (Python's `realpath` also follows links and
//! junctions). `ask_to_lend` (the person's Allow card) stays with `tools/panel/permission.rs`;
//! its approved folders come in as `approved`.

#![allow(clippy::disallowed_methods)] // sync file work only: async callers wrap it in spawn_blocking

use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};

use crate::store::pyjson::{dumps_ascii, pystr, truthy};

pub const FILE: &str = "run_folders.json";
static LOCK: Mutex<()> = Mutex::new(());

pub fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

/// `os.path.normcase`.
fn normcase(path: &str) -> String {
    if cfg!(windows) {
        path.replace('/', "\\").to_lowercase()
    } else {
        path.to_string()
    }
}

/// `abspath` without the disk: `.` dropped, `..` folded.
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(out.components().next_back(), Some(Component::Normal(_))) {
                    out.pop();
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn real(path: &str) -> String {
    normalize(Path::new(path)).to_string_lossy().into_owned()
}

/// `commonpath([path, root]) == root`, both already normcased.
fn inside(path: &str, root: &str) -> bool {
    let sep = if cfg!(windows) { '\\' } else { '/' };
    let parts = |p: &str| p.split(sep).filter(|s| !s.is_empty()).map(str::to_string).collect::<Vec<_>>();
    let (p, r) = (parts(path), parts(root));
    (path.starts_with(sep) == root.starts_with(sep)) && r.len() <= p.len() && p[..r.len()] == r[..]
}

fn home() -> String {
    std::env::var(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).unwrap_or_default()
}

/// System and app-data folders a workflow never lends, whatever it names.
fn off_limits() -> Vec<String> {
    ["WINDIR", "ProgramFiles", "ProgramFiles(x86)", "ProgramData", "APPDATA", "LOCALAPPDATA"]
        .iter()
        .filter_map(|name| std::env::var(name).ok().filter(|v| !v.is_empty()))
        .map(|v| normcase(&real(&v)))
        .collect()
}

/// `expandvars(expanduser(text))`: `~`, then `%NAME%` (Windows), `$NAME` and `${NAME}`;
/// an unknown name stays as written.
fn expand(text: &str) -> String {
    let mut text = text.to_string();
    if text == "~" || text.starts_with("~/") || text.starts_with("~\\") {
        text = home() + &text[1..];
    }
    let var = |name: &str| std::env::var(name).ok();
    let mut out = String::new();
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let rest: String = chars[i + 1..].iter().collect();
        if c == '%' && cfg!(windows) {
            if let Some(end) = rest.find('%') {
                if let Some(value) = var(&rest[..end]).filter(|_| end > 0) {
                    out.push_str(&value);
                    i += rest[..end].chars().count() + 2;
                    continue;
                }
            }
        } else if c == '$' {
            let (name, used) = if let Some(braced) = rest.strip_prefix('{') {
                match braced.find('}') {
                    Some(end) => (braced[..end].to_string(), braced[..end].chars().count() + 2),
                    None => (String::new(), 0),
                }
            } else {
                let name: String = rest.chars().take_while(|ch| ch.is_alphanumeric() || *ch == '_' || *ch == '-').collect();
                let n = name.chars().count();
                (name, n)
            };
            if let Some(value) = Some(name.clone()).filter(|n| !n.is_empty()).and_then(|n| var(&n)) {
                out.push_str(&value);
                i += 1 + used;
                continue;
            }
        }
        out.push(c);
        i += 1;
    }
    out
}

/// `usable_folder`: the absolute folder a workflow input names, or "" when it names none or one
/// too broad or private to lend: a drive, the user folder or above it, system and app-data
/// folders, or anything inside a dot-folder (.ssh, .aws, .claude …).
pub fn usable_folder(raw: &Value) -> String {
    let text = if truthy(raw) { pystr(raw) } else { String::new() };
    let text = text.trim().trim_matches('"').trim();
    if text.is_empty() || text.contains('\n') {
        return String::new();
    }
    let text = expand(text);
    let path = Path::new(&text);
    if !path.is_absolute() || path.is_file() {
        return String::new();
    }
    let full = normalize(path);
    let names: Vec<String> = full.components().filter_map(|c| match c {
        Component::Normal(n) => Some(n.to_string_lossy().into_owned()),
        _ => None,
    }).collect();
    if names.is_empty() || names.iter().any(|n| n.starts_with('.')) {
        return String::new();
    }
    let full = full.to_string_lossy().into_owned();
    let norm = normcase(&full);
    if inside(&normcase(&real(&home())), &norm) {
        return String::new();
    }
    if off_limits().iter().any(|blocked| inside(&norm, blocked)) {
        return String::new();
    }
    full
}

/// `named_folders`: the folders a workflow's text inputs name, once each.
pub fn named_folders(nodes: &[Value]) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    for node in nodes {
        if node["type"].as_str() != Some("input.text") {
            continue;
        }
        let folder = usable_folder(&node["config"]["value"]);
        if !folder.is_empty() && !found.contains(&folder) {
            found.push(folder);
        }
    }
    found
}

fn load(data_dir: &Path) -> Map<String, Value> {
    std::fs::read_to_string(data_dir.join(FILE))
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

fn save(data_dir: &Path, data: &Map<String, Value>) -> Result<(), String> {
    std::fs::create_dir_all(data_dir).map_err(|e| e.to_string())?;
    let file = data_dir.join(FILE);
    let tmp = data_dir.join(format!("{FILE}.{}.tmp", &crate::api::uuid4().replace('-', "")[..8]));
    std::fs::write(&tmp, dumps_ascii(&Value::Object(data.clone()))).and_then(|_| std::fs::rename(&tmp, &file)).map_err(|e| e.to_string())
}

fn until(row: &Value) -> f64 {
    row["until"].as_f64().unwrap_or(0.0)
}

/// `grant`: lend `folders` to `conv_id` for at most `seconds` (at least 1). Returns the key
/// [`release`] ends it with, or None when there is nothing to lend.
pub fn grant(data_dir: &Path, conv_id: &str, folders: &[String], seconds: f64) -> Result<Option<String>, String> {
    let folders: Vec<&String> = folders.iter().filter(|f| !f.is_empty()).collect();
    if conv_id.is_empty() || folders.is_empty() {
        return Ok(None);
    }
    let key = crate::api::uuid4().replace('-', "")[..12].to_string();
    let _held = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let at = now();
    let mut data: Map<String, Value> = load(data_dir).into_iter().filter(|(_, row)| row.is_object() && until(row) > at).collect();
    data.insert(key.clone(), json!({"conv_id": conv_id, "folders": folders, "until": at + seconds.max(1.0)}));
    save(data_dir, &data)?;
    Ok(Some(key))
}

/// The call `grant` hands back: the grant ends now.
pub fn release(data_dir: &Path, key: &str) -> Result<(), String> {
    let _held = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut data = load(data_dir);
    if data.remove(key).is_some() {
        save(data_dir, &data)?;
    }
    Ok(())
}

/// `granted`: the folders lent to this chat right now: a workflow step's, then the ones the
/// person allowed for it (`approved`, `permission::approved_folders`), then its sandbox.
pub fn granted(data_dir: &Path, conv_id: &str, approved: &[String]) -> Vec<String> {
    if conv_id.is_empty() {
        return Vec::new();
    }
    let at = now();
    let mut out: Vec<String> = Vec::new();
    for row in load(data_dir).values() {
        if row.is_object() && row["conv_id"].as_str() == Some(conv_id) && until(row) > at {
            for folder in row["folders"].as_array().into_iter().flatten().filter(|f| truthy(f)).map(pystr) {
                if !out.contains(&folder) {
                    out.push(folder);
                }
            }
        }
    }
    let approved: Vec<String> = approved.iter().filter(|f| !out.contains(*f)).cloned().collect();
    out.extend(approved);
    if crate::sandbox::paths::exists(conv_id) {
        if let Ok(dir) = crate::sandbox::paths::sandbox_dir(conv_id, false) {
            out.push(normalize(&dir).to_string_lossy().into_owned());
        }
    }
    out
}

/// `is_granted_root`: `root` is one of the `granted` folders.
pub fn is_granted_root(root: &str, granted: &[String]) -> bool {
    let norm = normcase(&real(root));
    granted.iter().any(|f| normcase(f) == norm)
}

/// The parity probe (`/__rs/agent_host/run_folders/{what}`).
pub fn probe(data_dir: &Path, what: &str, body: &Value) -> Value {
    let list = |v: &Value| v.as_array().cloned().unwrap_or_default();
    let texts = |v: &Value| list(v).iter().map(pystr).collect::<Vec<_>>();
    let conv = body["conv_id"].as_str().unwrap_or_default();
    match what {
        "usable" => json!({"folders": list(&body["inputs"]).iter().map(usable_folder).collect::<Vec<_>>()}),
        "named" => json!({"folders": named_folders(&list(&body["nodes"]))}),
        "grant" => match grant(data_dir, conv, &texts(&body["folders"]), body["seconds"].as_f64().unwrap_or(60.0)) {
            Ok(key) => json!({"key": key}),
            Err(e) => json!({"error": e}),
        },
        "release" => json!({"ok": release(data_dir, body["key"].as_str().unwrap_or_default()).is_ok()}),
        "granted" => {
            let folders = granted(data_dir, conv, &texts(&body["approved"]));
            let roots = texts(&body["roots"]).iter().map(|r| is_granted_root(r, &folders)).collect::<Vec<_>>();
            json!({"folders": folders, "roots": roots})
        }
        other => json!({"error": format!("unknown probe {other}")}),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inside_is_by_whole_parts() {
        let (a, b) = if cfg!(windows) { ("c:\\users\\x\\y", "c:\\users\\x") } else { ("/home/x/y", "/home/x") };
        assert!(inside(a, b) && inside(b, b) && !inside(b, a));
        let (c, d) = if cfg!(windows) { ("c:\\users\\xy", "c:\\users\\x") } else { ("/home/xy", "/home/x") };
        assert!(!inside(c, d));
    }

    #[test]
    fn refuses_drives_dot_folders_and_relative() {
        assert_eq!(usable_folder(&json!("")), "");
        assert_eq!(usable_folder(&json!("rel/path")), "");
        assert_eq!(usable_folder(&json!(if cfg!(windows) { "C:\\" } else { "/" })), "");
        assert_eq!(usable_folder(&json!(if cfg!(windows) { "D:\\work\\.ssh\\keys" } else { "/srv/.ssh/keys" })), "");
    }

    #[test]
    fn grant_granted_release() {
        let dir = std::env::temp_dir().join(format!("ducky-run-folders-{}", std::process::id()));
        let key = grant(&dir, "c1", &["F:\\out".into(), String::new()], 30.0).unwrap().unwrap();
        assert_eq!(granted(&dir, "c1", &[]), vec!["F:\\out".to_string()]);
        assert!(granted(&dir, "c2", &[]).is_empty());
        release(&dir, &key).unwrap();
        assert!(granted(&dir, "c1", &[]).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
