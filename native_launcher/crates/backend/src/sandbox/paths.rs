//! Where each chat's sandbox lives, what it recorded and the environment its programs get
//! (`backend/sandbox/paths.py`, `manifest.py`, `env.py`).
//!
//! Everything here touches the disk: call it from `spawn_blocking`.
#![allow(clippy::disallowed_methods)]

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use regex::Regex;
use serde_json::{json, Map, Value};

static CONV_ID: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Za-z0-9._-]{1,80}$").expect("conv id"));
pub const SUBDIRS: [&str; 7] = ["work", "downloads", "logs", "home", "appdata/Local", "appdata/Roaming", "temp"];
/// Unused this long (no file touched) and the sandbox is removed by `stale`.
pub const PRUNE_AFTER_S: f64 = 14.0 * 24.0 * 3600.0;
pub const SIZE_WARN_BYTES: u64 = 5 * 1024 * 1024 * 1024;
const TOUCH: &str = ".last_used";
pub const NO_CHAT: &str = "A sandbox belongs to a chat, and no chat is open for this call.";

pub fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|since| since.as_secs_f64()).unwrap_or_default()
}

pub fn root() -> PathBuf {
    crate::app_data_dir().join("sandboxes")
}

/// Shared portable runtimes (one copy for every sandbox).
pub fn tools_root() -> PathBuf {
    crate::app_data_dir().join("tools").join("sandbox")
}

/// One Rust build folder for every sandbox: a target per worktree filled the disk (20-40 GB each).
// ponytail: cargo locks it, so parallel sandbox builds queue; per-sandbox targets if that wait hurts.
pub fn cargo_target_root() -> PathBuf {
    crate::app_data_dir().join("cargo-target")
}

/// Where `sandbox` builds Rust (S3.11): build output is code, so only a sandbox holding a real
/// worktree of the person's repo shares [`cargo_target_root`]; any other builds in its own
/// `temp/cargo-target`. The walls grant this folder and `CARGO_TARGET_DIR` names it.
pub fn build_folder(sandbox: &Path) -> PathBuf {
    if super::gitops::checked_worktrees(sandbox).is_empty() {
        sandbox.join("temp").join("cargo-target")
    } else {
        cargo_target_root()
    }
}

pub fn valid_conv(conv_id: &str) -> Result<String, String> {
    let cid = conv_id.trim();
    if !CONV_ID.is_match(cid) || cid == "." || cid == ".." {
        return Err(NO_CHAT.into());
    }
    Ok(cid.to_string())
}

pub fn sandbox_dir(conv_id: &str, create: bool) -> Result<PathBuf, String> {
    let path = root().join(valid_conv(conv_id)?);
    if create {
        for sub in SUBDIRS {
            std::fs::create_dir_all(path.join(sub)).map_err(|error| error.to_string())?;
        }
        touch(&path);
    }
    Ok(path)
}

pub fn exists(conv_id: &str) -> bool {
    sandbox_dir(conv_id, false).is_ok_and(|dir| dir.join("work").is_dir())
}

pub fn touch(path: &Path) {
    let _ = std::fs::write(path.join(TOUCH), format!("{}", now() as i64));
}

pub fn last_used(path: &Path) -> f64 {
    match std::fs::read_to_string(path.join(TOUCH)).ok().and_then(|text| text.trim().parse::<f64>().ok()) {
        Some(at) => at,
        None => path.metadata().and_then(|meta| meta.modified()).ok().and_then(|at| at.duration_since(UNIX_EPOCH).ok()).map_or(0.0, |at| at.as_secs_f64()),
    }
}

/// What is left of a sandbox whose delete didn't finish (a program outside Ducky still held a
/// file): last used at 0, it stays a chat sandbox that `stale` takes on the prune's next
/// round, and reads as gone ([`is_gone`]) until then. Using the sandbox again touches it back.
pub fn mark_gone(path: &Path) {
    let _ = std::fs::write(path.join(TOUCH), "0");
}

pub fn is_gone(path: &Path) -> bool {
    std::fs::read_to_string(path.join(TOUCH)).is_ok_and(|text| text.trim() == "0")
}

/// `normcase(realpath(abspath(path)))`: links of the part that exists resolved, `..` folded,
/// and on Windows one case and one slash.
pub fn norm(path: &Path) -> PathBuf {
    let absolute = if path.is_absolute() { path.to_path_buf() } else { std::env::current_dir().unwrap_or_default().join(path) };
    let mut folded = PathBuf::new();
    for part in absolute.components() {
        match part {
            Component::ParentDir => {
                folded.pop();
            }
            Component::CurDir => {}
            other => folded.push(other),
        }
    }
    // The deepest folder that exists, resolved; the rest as given.
    let mut rest = Vec::new();
    let mut head = folded.clone();
    let resolved = loop {
        if let Ok(real) = std::fs::canonicalize(&head) {
            break real;
        }
        match head.file_name() {
            Some(name) => rest.push(name.to_os_string()),
            None => break folded.clone(),
        }
        if !head.pop() {
            break folded.clone();
        }
    };
    let mut out = resolved;
    out.extend(rest.iter().rev());
    let text = out.to_string_lossy().into_owned();
    let text = text.strip_prefix(r"\\?\").unwrap_or(&text).to_string();
    if cfg!(windows) {
        PathBuf::from(text.replace('/', "\\").to_lowercase())
    } else {
        PathBuf::from(text)
    }
}

pub fn is_inside(path: &Path, folder: &Path) -> bool {
    norm(path).starts_with(norm(folder))
}

/// The chat whose sandbox holds `path`, or ''.
pub fn owner_of(path: &Path) -> String {
    let (full, base) = (norm(path), norm(&root()));
    let Ok(rel) = full.strip_prefix(&base) else { return String::new() };
    let first = rel.components().next().map(|part| part.as_os_str().to_string_lossy().into_owned()).unwrap_or_default();
    if CONV_ID.is_match(&first) { first } else { String::new() }
}

/// `path` is inside a sandbox (that chat's own, when `conv_id` is given).
pub fn is_sandbox_path(path: &Path, conv_id: &str) -> bool {
    let owner = owner_of(path);
    // Paths are folded to lowercase on Windows; a chat id is compared the same way.
    !owner.is_empty() && (conv_id.is_empty() || owner == if cfg!(windows) { conv_id.to_lowercase() } else { conv_id.to_string() })
}

/// Bytes under `path`; links (node_modules junctions, worktree `.git` files) are counted, never followed.
pub fn dir_size(path: &Path, cap_files: usize) -> u64 {
    let (mut total, mut seen, mut folders) = (0u64, 0usize, vec![path.to_path_buf()]);
    while let Some(folder) = folders.pop() {
        let Ok(entries) = std::fs::read_dir(&folder) else { continue };
        for entry in entries.flatten() {
            let Ok(meta) = std::fs::symlink_metadata(entry.path()) else { continue };
            if meta.is_dir() {
                folders.push(entry.path());
                continue;
            }
            seen += 1;
            if seen > cap_files {
                return total;
            }
            total += meta.len();
        }
    }
    total
}

/// A folder this service made for a chat: its marker, or its own layout. The release
/// workflows keep worktrees of their own beside the sandboxes; those are never a sandbox.
pub fn is_chat_sandbox(path: &Path) -> bool {
    path.join(TOUCH).is_file() || ["work", "home", "logs"].iter().all(|sub| path.join(sub).is_dir())
}

pub fn list_sandboxes() -> Vec<Value> {
    let Ok(entries) = std::fs::read_dir(root()) else { return Vec::new() };
    let mut out: Vec<(String, PathBuf)> = entries.flatten().map(|entry| (entry.file_name().to_string_lossy().into_owned(), entry.path())).collect();
    out.sort();
    out.into_iter()
        .filter(|(name, path)| path.is_dir() && CONV_ID.is_match(name) && is_chat_sandbox(path))
        .map(|(name, path)| json!({"conv_id": name, "path": path.to_string_lossy(), "last_used": last_used(&path)}))
        .collect()
}

/// Delete a folder tree; the paths that could not go (a program still has them open). A link
/// inside (a `node_modules` junction) goes itself: what it points at is never touched.
pub fn remove_tree(path: &Path) -> Vec<String> {
    if std::fs::symlink_metadata(path).is_err() || std::fs::remove_dir_all(path).is_ok() {
        return Vec::new();
    }
    // ponytail: a second pass file by file, read-only flags cleared, then what is left is the answer.
    let (mut failed, mut folders, mut dirs) = (Vec::new(), vec![path.to_path_buf()], Vec::new());
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(&folder).into_iter().flatten().flatten() {
            let file = entry.path();
            let meta = std::fs::symlink_metadata(&file).ok();
            if meta.as_ref().is_some_and(std::fs::Metadata::is_dir) {
                folders.push(file);
                continue;
            }
            if let Some(meta) = meta.filter(|meta| !meta.file_type().is_symlink()) {
                let mut perms = meta.permissions();
                #[allow(clippy::permissions_set_readonly_false)]
                perms.set_readonly(false);
                let _ = std::fs::set_permissions(&file, perms);
            }
            // A link to a folder (a junction) only goes with remove_dir.
            if std::fs::remove_file(&file).or_else(|_| std::fs::remove_dir(&file)).is_err() {
                failed.push(file.to_string_lossy().into_owned());
            }
        }
        dirs.push(folder);
    }
    for folder in dirs.iter().rev() {
        if std::fs::remove_dir(folder).is_err() && failed.is_empty() {
            failed.push(folder.to_string_lossy().into_owned());
        }
    }
    failed
}

/// Chats whose sandbox is unused for `PRUNE_AFTER_S`, or whose chat was deleted.
pub fn stale(now_s: f64, chat_exists: Option<&dyn Fn(&str) -> bool>) -> Vec<String> {
    list_sandboxes()
        .into_iter()
        .filter(|row| {
            let id = row["conv_id"].as_str().unwrap_or_default();
            chat_exists.is_some_and(|exists| !exists(id)) || now_s - row["last_used"].as_f64().unwrap_or_default() > PRUNE_AFTER_S
        })
        .filter_map(|row| row["conv_id"].as_str().map(str::to_string))
        .collect()
}

// ── manifest.json ────────────────────────────────────────────────────────────

pub const MAX_EVENTS: usize = 300;
const MAX_FIELD: usize = 600;
static MANIFEST: Mutex<()> = Mutex::new(());

pub fn manifest_read(sandbox: &Path) -> Value {
    match std::fs::read_to_string(sandbox.join("manifest.json")).ok().and_then(|text| serde_json::from_str::<Value>(&text).ok()) {
        Some(data @ Value::Object(_)) => data,
        _ => json!({"events": []}),
    }
}

fn short(value: &Value) -> Value {
    match value {
        Value::String(text) if text.chars().count() > MAX_FIELD => Value::String(format!("{}…", text.chars().take(MAX_FIELD).collect::<String>())),
        Value::Array(items) => Value::Array(items.iter().take(40).map(short).collect()),
        Value::Object(fields) => Value::Object(fields.iter().take(40).map(|(k, v)| (k.chars().take(60).collect(), short(v))).collect()),
        other => other.clone(),
    }
}

pub fn events(sandbox: &Path) -> Vec<Value> {
    manifest_read(sandbox)["events"].as_array().into_iter().flatten().filter(|e| e.is_object()).cloned().collect()
}

/// Append one event (download, clone, worktree, setup, run, launch, stop, evidence).
pub fn record(sandbox: &Path, kind: &str, fields: Value) {
    let _held = MANIFEST.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut data = manifest_read(sandbox);
    let mut list = events(sandbox);
    let mut event = Map::from_iter([("at".to_string(), json!((now() * 10.0).round() / 10.0)), ("kind".to_string(), json!(kind))]);
    if let Value::Object(more) = short(&fields) {
        event.extend(more);
    }
    list.push(Value::Object(event));
    let drop_n = list.len().saturating_sub(MAX_EVENTS);
    data["events"] = Value::Array(list.split_off(drop_n));
    let mut text = Vec::new();
    let mut writer = serde_json::Serializer::with_formatter(&mut text, serde_json::ser::PrettyFormatter::with_indent(b" "));
    if serde::Serialize::serialize(&data, &mut writer).is_ok() {
        let (file, part) = (sandbox.join("manifest.json"), sandbox.join("manifest.json.part"));
        if std::fs::write(&part, &text).is_ok() {
            let _ = std::fs::rename(&part, &file);
        }
    }
}

pub fn summary(sandbox: &Path, last: usize) -> Value {
    let list = events(sandbox);
    let mut counts: BTreeMap<String, i64> = BTreeMap::new();
    let mut order: Vec<String> = Vec::new();
    for event in &list {
        let kind = match &event["kind"] {
            Value::String(kind) => kind.clone(),
            Value::Null => "None".into(),
            other => other.to_string(),
        };
        if !counts.contains_key(&kind) {
            order.push(kind.clone());
        }
        *counts.entry(kind).or_default() += 1;
    }
    // Python's dict keeps first-seen order.
    let counts: Map<String, Value> = order.into_iter().map(|kind| (kind.clone(), json!(counts[&kind]))).collect();
    let from = list.len().saturating_sub(last);
    json!({"counts": counts, "recent": list[from..]})
}

// ── the programs' environment ────────────────────────────────────────────────

/// Bin folders of the portable runtimes set up so far (shared by every sandbox).
pub fn tool_bins() -> Vec<String> {
    let base = tools_root();
    let mut out = Vec::new();
    let dirs = |folder: &Path| -> Vec<PathBuf> {
        let mut found: Vec<PathBuf> = std::fs::read_dir(folder).into_iter().flatten().flatten().map(|entry| entry.path()).filter(|p| p.is_dir()).collect();
        found.sort();
        found
    };
    let pythons: Vec<PathBuf> = dirs(&base.join("uv-python"))
        .into_iter()
        .filter(|dir| dir.file_name().is_some_and(|name| name.to_string_lossy().starts_with("cpython-")) && dir.join("python.exe").is_file())
        .collect();
    if let Some(newest) = pythons.last() {
        out.push(newest.to_string_lossy().into_owned());
        out.push(newest.join("Scripts").to_string_lossy().into_owned());
    }
    for child in dirs(&base) {
        let name = child.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        if name.ends_with(".part") || name == "uv-python" {
            continue;
        }
        for sub in ["", "bin", "cmd", "Scripts", "mingw64/bin", "usr/bin"] {
            let folder = if sub.is_empty() { child.clone() } else { child.join(sub) };
            if folder.is_dir() && ["node.exe", "uv.exe", "python.exe", "git.exe", "npm.cmd"].iter().any(|exe| folder.join(exe).is_file()) {
                out.push(folder.to_string_lossy().into_owned());
            }
        }
    }
    out
}

/// This process's environment with every profile and cache folder pointed into `sandbox`.
pub fn sandbox_env(sandbox: &Path, extra: &Map<String, Value>) -> BTreeMap<String, String> {
    let mut env: BTreeMap<String, String> = std::env::vars().collect();
    let at = |rel: &str| sandbox.join(rel).to_string_lossy().into_owned();
    let (home, temp) = (at("home"), at("temp"));
    for (key, value) in [
        ("USERPROFILE", home.clone()),
        ("HOME", home),
        ("APPDATA", at("appdata/Roaming")),
        ("LOCALAPPDATA", at("appdata/Local")),
        ("TEMP", temp.clone()),
        ("TMP", temp),
        ("PIP_CACHE_DIR", at("appdata/Local/pip-cache")),
        ("PYTHONUSERBASE", at("home/.python")),
        ("UV_CACHE_DIR", at("appdata/Local/uv-cache")),
        ("UV_PYTHON_INSTALL_DIR", tools_root().join("uv-python").to_string_lossy().into_owned()),
        ("npm_config_cache", at("appdata/Local/npm-cache")),
        ("npm_config_prefix", at("appdata/Roaming/npm")),
        ("CARGO_HOME", at("home/.cargo")),
        ("CARGO_TARGET_DIR", build_folder(sandbox).to_string_lossy().into_owned()),
        ("GOPATH", at("home/go")),
        ("GIT_CONFIG_NOSYSTEM", "1".into()),
        // Deep node_modules trees pass Windows' 260-character limit; git refuses them unless told.
        ("GIT_CONFIG_COUNT", "1".into()),
        ("GIT_CONFIG_KEY_0", "core.longpaths".into()),
        ("GIT_CONFIG_VALUE_0", "true".into()),
        ("DUCKY_SANDBOX", sandbox.to_string_lossy().into_owned()),
        // A Ducky started in here never updates itself or installs CLIs into the person's PATH.
        ("DUCKY_SKIP_CLI_UPDATE", "1".into()),
    ] {
        env.insert(key.into(), value);
    }
    // What an IDE or this Ducky set for its own MCP bridge would point a program at the person's app.
    for key in ["UEFN_DUCKY_SHARED_MCP", "DUCKY_CONV_ID", "DUCKY_RUN_ID", "UEFN_DUCKY_MCP_BRIDGE"] {
        env.remove(key);
    }
    let bins = tool_bins();
    if !bins.is_empty() {
        let sep = if cfg!(windows) { ";" } else { ":" };
        let path = env.get("PATH").cloned().unwrap_or_default();
        env.insert("PATH".into(), [bins, vec![path]].concat().join(sep));
    }
    for (key, value) in extra {
        if let (false, Value::String(value)) = (key.is_empty(), value) {
            env.insert(key.clone(), value.clone());
        }
    }
    env
}

/// A TCP port nothing listens on right now (127.0.0.1).
pub fn free_port() -> u16 {
    std::net::TcpListener::bind(("127.0.0.1", 0)).and_then(|socket| socket.local_addr()).map_or(0, |addr| addr.port())
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    // test_sandbox.py: test_each_chat_gets_its_own_folders_and_bad_ids_are_refused (the id rules)
    #[test]
    fn bad_chat_ids_are_refused() {
        for bad in ["", "..", "a/b", &"x".repeat(81), "a b"] {
            assert_eq!(valid_conv(bad), Err(NO_CHAT.into()), "{bad:?}");
        }
        assert_eq!(valid_conv(" chat-sbx-1 "), Ok("chat-sbx-1".into()));
    }

    #[test]
    fn owner_is_the_first_folder_under_the_root() {
        let inside = root().join("chat-sbx-1").join("work").join("x.txt");
        assert!(is_sandbox_path(&inside, "chat-sbx-1"));
        assert!(!is_sandbox_path(&inside, "other-chat"));
        assert!(!is_sandbox_path(&root().join("..").join("elsewhere"), ""));
    }

    use crate::sandbox::gitops::tests::{record_rows, repo_with_worktree, run_git};

    fn temp_base(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!("ducky-build-{tag}-{}", crate::api::uuid4()))
    }

    #[test]
    fn a_sandbox_with_a_worktree_shares_the_build_folder() {
        let base = temp_base("shared");
        let (repo, sandbox, tree) = repo_with_worktree(&base);
        record_rows(&sandbox, &[(&repo, &tree)]);
        assert_eq!(build_folder(&sandbox), cargo_target_root());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_sandbox_without_one_builds_in_its_own_temp() {
        let base = temp_base("own");
        let sandbox = base.join("box");
        std::fs::create_dir_all(sandbox.join("work")).unwrap();
        assert_eq!(build_folder(&sandbox), sandbox.join("temp").join("cargo-target"));
        let none = Map::new();
        assert_ne!(sandbox_env(&root().join("chat-a"), &none)["CARGO_TARGET_DIR"], sandbox_env(&root().join("chat-b"), &none)["CARGO_TARGET_DIR"]);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_worktree_row_pointing_outside_the_sandbox_does_not_count() {
        let base = temp_base("outside");
        let (repo, sandbox, _) = repo_with_worktree(&base);
        let outside = base.join("outside");
        run_git(&["worktree", "add", "-q", "--detach", &outside.to_string_lossy(), "HEAD"], &repo);
        record_rows(&sandbox, &[(&repo, &outside)]);
        assert_eq!(build_folder(&sandbox), sandbox.join("temp").join("cargo-target"));
        let _ = std::fs::remove_dir_all(&base);
    }

    // The rules side is `policy_for` (S3.1), which grants `build_folder`; this pins the env to it.
    #[test]
    fn the_environment_and_the_rules_name_the_same_folder() {
        let base = temp_base("same");
        let (repo, sandbox, tree) = repo_with_worktree(&base);
        let none = Map::new();
        assert_eq!(sandbox_env(&sandbox, &none)["CARGO_TARGET_DIR"], build_folder(&sandbox).to_string_lossy());
        record_rows(&sandbox, &[(&repo, &tree)]);
        assert_eq!(sandbox_env(&sandbox, &none)["CARGO_TARGET_DIR"], build_folder(&sandbox).to_string_lossy());
        let _ = std::fs::remove_dir_all(&base);
    }

    /// `link` pointing at the folder `target`: a junction on Windows (no admin needed).
    pub(crate) fn link_folder(target: &Path, link: &Path) {
        #[cfg(windows)]
        assert!(std::process::Command::new("cmd").args(["/C", "mklink", "/J"]).arg(link).arg(target).output().unwrap().status.success());
        #[cfg(unix)]
        std::os::unix::fs::symlink(target, link).unwrap();
    }

    #[test]
    fn a_sandbox_left_half_deleted_reads_as_gone_and_the_next_prune_takes_it() {
        let dir = std::env::temp_dir().join(format!("ducky-gone-{}", crate::api::uuid4()));
        std::fs::create_dir_all(dir.join("work")).unwrap();
        touch(&dir);
        assert!(!is_gone(&dir));
        mark_gone(&dir);
        assert!(is_gone(&dir) && is_chat_sandbox(&dir), "still a chat sandbox, so the prune sees it");
        assert!(now() - last_used(&dir) > PRUNE_AFTER_S, "and takes it on its next round");
        touch(&dir);
        assert!(!is_gone(&dir), "the chat used its sandbox again");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_link_inside_goes_and_what_it_points_at_stays() {
        let base = std::env::temp_dir().join(format!("ducky-tree-link-{}", crate::api::uuid4()));
        let (target, tree) = (base.join("theirs"), base.join("tree"));
        std::fs::create_dir_all(&target).unwrap();
        std::fs::create_dir_all(tree.join("web")).unwrap();
        std::fs::write(target.join("keep.txt"), "the person's").unwrap();
        link_folder(&target, &tree.join("web").join("node_modules"));
        assert!(remove_tree(&tree).is_empty());
        assert!(!tree.exists());
        assert!(target.join("keep.txt").is_file());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn long_fields_are_cut() {
        let cut = short(&json!({"command": "x".repeat(2000), "list": (0..60).collect::<Vec<_>>()}));
        assert!(cut["command"].as_str().unwrap().chars().count() < 700);
        assert_eq!(cut["list"].as_array().unwrap().len(), 40);
    }
}
