//! Deploy the listener into an island (`frontend/deploy.py` `deploy_listener` and the panel's
//! `deploy`): the `Content/Python/init_unreal.py` stub, Python turned on in the
//! `.uefnproject`, the Documents `init_unreal.py` and the hook in Epic's EditorToolset init.
//! Every other island file stays where it is.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use serde_json::{json, Map, Value};

use crate::api::project_paths::{has_uefnproject, project_root_path};
use crate::api::{Api, Method, Reach};

/// The init every island, the Documents folder and the toolset hook run (built in).
const INIT: &str = include_str!("../../../../../ducky_app/frontend/init_unreal.py");
const INIT_MARKER: &str = "UEFN-Ducky managed init";
const BOOT_MARKER: &str = "UEFN-Ducky listener boot (managed)";
const BOOT_MODULE: &str = "ducky_listener_boot";
const DOT_DUCKY_RULES: [&str; 6] = [".ducky", ".ducky/", "/.ducky", "/.ducky/", "**/.ducky", "**/.ducky/"];

/// The once-per-process part of a deploy ran.
static SHARED_DONE: AtomicBool = AtomicBool::new(false);

fn init_text() -> String {
    INIT.replace("\r\n", "\n")
}

/// `Path.read_text`: universal newlines.
#[allow(clippy::disallowed_methods)] // sync: async callers use spawn_blocking
fn read_text(path: &Path) -> std::io::Result<String> {
    Ok(std::fs::read_to_string(path)?.replace("\r\n", "\n"))
}

/// `Path.write_text`: Windows line ends on Windows.
#[allow(clippy::disallowed_methods)] // sync: async callers use spawn_blocking
fn write_text(path: &Path, text: &str) -> std::io::Result<()> {
    std::fs::write(path, if cfg!(windows) { text.replace('\n', "\r\n") } else { text.to_string() })
}

#[allow(clippy::disallowed_methods)] // sync: async callers use spawn_blocking
fn clear_python_cache(folder: &Path) {
    let cache = folder.join("__pycache__");
    if cache.is_dir() {
        let _ = std::fs::remove_dir_all(cache);
    }
}

fn shown(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// `resolve_uefn_project_root`: the island root for a pick (its folder, its `Content/` or
/// its `.uefnproject`).
pub fn resolve_root(selection: &Path) -> Result<PathBuf, String> {
    let p = std::path::absolute(selection).unwrap_or_else(|_| selection.to_path_buf());
    let p = std::fs::canonicalize(&p).map(|c| PathBuf::from(c.to_string_lossy().trim_start_matches(r"\\?\"))).unwrap_or(p);
    let named_content = p.file_name().is_some_and(|n| n.to_string_lossy().eq_ignore_ascii_case("content"));
    let parent = p.parent().map(Path::to_path_buf).unwrap_or_default();
    if p.is_file() && p.extension().is_some_and(|e| e.eq_ignore_ascii_case("uefnproject")) {
        return Ok(parent);
    }
    if p.is_dir() {
        if has_uefnproject(&p) {
            return Ok(p);
        }
        if named_content && has_uefnproject(&parent) {
            return Ok(parent);
        }
        if p.join("Content").is_dir() {
            return Ok(p);
        }
        if named_content && parent.join("Content").is_dir() {
            return Ok(parent);
        }
    }
    Err("Select your UEFN project folder (should contain .uefnproject or a Content folder), or pick the .uefnproject file.".into())
}

/// `ignore_dot_ducky`: `.ducky` (one person's notes) added to the island's own `.loreignore`
/// / `.urcignore`. Never creates either file. True when a file changed.
#[allow(clippy::disallowed_methods)] // sync: async callers use spawn_blocking
fn ignore_dot_ducky(island: &Path) -> bool {
    let mut changed = false;
    for name in [".loreignore", ".urcignore"] {
        let path = island.join(name);
        let Ok(bytes) = std::fs::read(&path) else { continue };
        let text = String::from_utf8_lossy(bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes)).into_owned();
        if text.lines().any(|line| DOT_DUCKY_RULES.contains(&line.trim())) {
            continue;
        }
        let sep = if text.is_empty() || text.ends_with('\n') { "" } else { "\n" };
        let line = format!("{sep}\n# UEFN Ducky: per-person notes, never submitted\n.ducky\n");
        let line = if cfg!(windows) { line.replace('\n', "\r\n") } else { line };
        let appended = std::fs::OpenOptions::new().append(true).open(&path).and_then(|mut f| std::io::Write::write_all(&mut f, line.as_bytes()));
        changed |= appended.is_ok();
    }
    changed
}

/// `ensure_project_init`: the island's `Content/Python/init_unreal.py` stub. Islands only:
/// a folder project never gets a `Content/Python`.
pub fn ensure_project_init(root: &Path) -> std::io::Result<Vec<String>> {
    if !root.is_dir() || !has_uefnproject(root) {
        return Ok(Vec::new());
    }
    let dest_py = root.join("Content").join("Python");
    std::fs::create_dir_all(&dest_py)?;
    let dest = dest_py.join("init_unreal.py");
    let text = init_text();
    let mut logs = Vec::new();
    if !(dest.is_file() && read_text(&dest).is_ok_and(|t| t.trim() == text.trim())) {
        write_text(&dest, &text)?;
        logs.push(format!("Installed init_unreal.py -> {}", shown(&dest)));
    }
    clear_python_cache(&dest_py);
    if ignore_dot_ducky(root) {
        logs.push(format!("Kept .ducky out of revision control -> {}", shown(root)));
    }
    Ok(logs)
}

/// `json.dumps(value, indent="\t")`.
fn dumps_tabs(value: &Value) -> String {
    let spaced = crate::store::pyjson::dumps_indent4(value);
    let line = |l: &str| {
        let depth = (l.len() - l.trim_start_matches(' ').len()) / 4;
        format!("{}{}", "\t".repeat(depth), &l[depth * 4..])
    };
    spaced.split('\n').map(line).collect::<Vec<_>>().join("\n")
}

/// The `.uefnproject` with Python turned on: `(file, its new text, its name)`; None when it
/// is missing, unreadable or already on.
#[allow(clippy::disallowed_methods)] // sync: async callers use spawn_blocking
fn python_flag_on(root: &Path) -> Option<(PathBuf, String, String)> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(root).ok()?.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|e| e == "uefnproject")).collect();
    files.sort();
    let path = files.into_iter().next()?;
    // Python reads it as plain utf-8: a byte order mark is a decode error there too.
    let mut data: Value = serde_json::from_str(&std::fs::read_to_string(&path).ok()?).ok()?;
    let py = data.as_object_mut()?.entry("dataSets").or_insert_with(|| json!({}));
    let py = py.as_object_mut()?.entry("experimental").or_insert_with(|| json!({}));
    let py = py.as_object_mut()?.entry("pythonExperimental").or_insert_with(|| json!({})).as_object_mut()?;
    if py.get("bEnablePythonForProject") == Some(&Value::Bool(true)) {
        return None;
    }
    py.insert("bEnablePythonForProject".into(), Value::Bool(true));
    let name = path.file_name()?.to_string_lossy().into_owned();
    Some((path, format!("{}\n", dumps_tabs(&data)), name))
}

/// `enable_uefn_project_python`: Beta Access Python on in the island's `.uefnproject`. A
/// failed write is an `Err`, as Python raises there.
pub fn enable_project_python(root: &Path) -> std::io::Result<Option<String>> {
    let Some((path, text, name)) = python_flag_on(root) else { return Ok(None) };
    write_text(&path, &text)?;
    Ok(Some(format!("Enabled Python Editor Scripting in {name}")))
}

fn home() -> PathBuf {
    let var = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    std::env::var_os(var).map(PathBuf::from).unwrap_or_default()
}

/// `_is_ducky_owned_init`: the whole file is ours (never a user's init that imports us).
fn is_ducky_owned(text: &str) -> bool {
    text.contains(INIT_MARKER) || text.contains("from listener.bootstrap import run") || text.contains("UEFN-Ducky user-level Python startup")
}

/// `install_user_init_unreal`: Documents/UnrealEngine/Python/init_unreal.py, which UEFN runs
/// when it turns Python on before the island's Content mounts. A user's own init keeps its
/// text and gets a two-line import of ours.
pub fn install_user_init() -> std::io::Result<Option<String>> {
    let dir = home().join("Documents").join("UnrealEngine").join("Python");
    let (dest, alt) = (dir.join("init_unreal.py"), dir.join("ducky_init_unreal.py"));
    let text = init_text();
    std::fs::create_dir_all(&dir)?;
    let sync_alt = || -> std::io::Result<Option<String>> {
        if !alt.is_file() || read_text(&alt)?.trim() == text.trim() {
            return Ok(None);
        }
        write_text(&alt, &text)?;
        Ok(Some(format!("Updated leftover {}", shown(&alt))))
    };
    if dest.is_file() {
        let existing = read_text(&dest)?;
        if existing.trim() == text.trim() {
            let extra = sync_alt()?;
            clear_python_cache(&dir);
            return Ok(extra);
        }
        if is_ducky_owned(&existing) {
            write_text(&dest, &text)?;
            let extra = sync_alt()?;
            clear_python_cache(&dir);
            return Ok(Some(extra.unwrap_or_else(|| format!("Replaced stale Documents init_unreal.py -> {}", shown(&dest)))));
        }
        if !alt.is_file() || read_text(&alt)?.trim() != text.trim() {
            write_text(&alt, &text)?;
        }
        if !existing.contains("import ducky_init_unreal") {
            let shim = format!(
                "{}\n\n# UEFN-Ducky — load AppData listener (ForceEnablePython race fix)\ntry:\n    import ducky_init_unreal  # noqa: F401\nexcept Exception:\n    pass\n",
                existing.trim_end()
            );
            write_text(&dest, &shim)?;
            clear_python_cache(&dir);
            return Ok(Some(format!("Hooked UEFN-Ducky into existing {}", shown(&dest))));
        }
        clear_python_cache(&dir);
        return Ok(Some(format!("Updated {}", shown(&alt))));
    }
    write_text(&dest, &text)?;
    sync_alt()?;
    clear_python_cache(&dir);
    Ok(Some(format!("Installed user init_unreal.py -> {}", shown(&dest))))
}

fn fortnite_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(env) = std::env::var("UEFN_DUCKY_FORTNITE_ROOT").ok().filter(|v| !v.trim().is_empty()) {
        roots.push(PathBuf::from(env.trim()));
    }
    for (var, default) in [("ProgramFiles", r"C:\Program Files"), ("ProgramFiles(x86)", r"C:\Program Files (x86)")] {
        let base = std::env::var(var).unwrap_or_else(|_| default.into());
        if !base.is_empty() {
            roots.push(PathBuf::from(base).join("Epic Games").join("Fortnite"));
        }
    }
    roots
}

fn boot_hook() -> String {
    format!("\n# --- {BOOT_MARKER} ---\ntry:\n    import {BOOT_MODULE}  # noqa: F401\nexcept Exception:\n    pass\n# --- end {BOOT_MARKER} ---\n")
}

/// `install_toolset_listener_boot`: hook Epic's EditorToolset `init_unreal.py` (the only one
/// UEFN runs when Toolsets turn Python on). Fortnite updates wipe it, so every deploy and
/// revive puts it back; a file is rewritten only when its text changed.
pub fn install_toolset_boot() -> std::io::Result<String> {
    let rel: PathBuf = ["Engine", "Plugins", "Experimental", "Toolsets", "EditorToolset", "Content", "Python"].iter().collect();
    let Some(dir) = fortnite_roots().into_iter().map(|r| r.join(&rel)).find(|d| d.is_dir() && d.join("init_unreal.py").is_file()) else {
        return Ok("Toolset listener boot skipped: EditorToolset Python dir not found".into());
    };
    let text = init_text();
    let boot = dir.join(format!("{BOOT_MODULE}.py"));
    if read_text(&boot).ok().as_deref() != Some(text.as_str()) {
        write_text(&boot, &text)?;
        clear_python_cache(&dir);
    }
    let init = dir.join("init_unreal.py");
    let mut existing = read_text(&init)?;
    if existing.contains(BOOT_MARKER) && existing.contains(&format!("import {BOOT_MODULE}")) {
        return Ok(format!("Toolset listener boot ok: {}", shown(&boot)));
    }
    // A broken earlier hook goes before a clean one is added.
    if let (Some(start), Some(end)) = (existing.find(&format!("# --- {BOOT_MARKER}")), existing.find(&format!("# --- end {BOOT_MARKER}"))) {
        if end > start {
            let cut = existing[end..].find('\n').map_or(existing.len(), |n| end + n + 1);
            existing = format!("{}\n", format!("{}{}", &existing[..start], &existing[cut..]).trim_end());
        }
    }
    write_text(&init, &format!("{}{}", existing.trim_end(), boot_hook()))?;
    Ok(format!("Hooked UEFN-Ducky into EditorToolset init_unreal.py (+ {BOOT_MODULE}.py)"))
}

/// `refresh_inits`: Ducky's init on the island and every other known island (`known`,
/// `known_project_roots`), in Documents and in the Engine hook.
pub fn refresh_inits(root: &Path, known: &[String]) -> Vec<String> {
    let key = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let mut seen = std::collections::HashSet::new();
    let roots = std::iter::once(root.to_path_buf()).chain(known.iter().map(PathBuf::from)).filter(|p| seen.insert(key(p)));
    let mut logs = Vec::new();
    for island in roots.collect::<Vec<_>>() {
        match ensure_project_init(&island) {
            Ok(lines) => logs.extend(lines),
            Err(e) => logs.push(format!("init refresh failed for {}: {e}", shown(&island))),
        }
    }
    match install_user_init() {
        Ok(msg) => logs.extend(msg),
        Err(e) => logs.push(format!("Documents init failed: {e}")),
    }
    match install_toolset_boot() {
        Ok(msg) => logs.push(msg),
        Err(e) => logs.push(format!("Toolset listener boot hook failed: {e}")),
    }
    logs
}

const DEPLOY_STAMP: &str = ".deploy_stamp";
/// Same (running, deployed) pair as the last reload sent: wait this long before another.
const AUTO_RELOAD_RETRY_S: f64 = 10.0 * 60.0;
static LAST_AUTO_RELOAD: std::sync::Mutex<Option<(String, String, f64)>> = std::sync::Mutex::new(None);

fn mtime(path: &Path) -> Option<f64> {
    let at = std::fs::metadata(path).ok()?.modified().ok()?;
    Some(at.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs_f64())
}

/// Every file under `root/rel`, relative to `root`; bytecode caches skipped like the copy did.
#[allow(clippy::disallowed_methods)] // sync: async callers use spawn_blocking
fn walk(root: &Path, rel: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(root.join(rel)) else { return };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if name == "__pycache__" {
            continue;
        }
        let r = rel.join(&name);
        if entry.file_type().is_ok_and(|t| t.is_dir()) {
            walk(root, &r, out);
        } else if r.extension().is_none_or(|x| x != "pyc") {
            out.push(r);
        }
    }
}

/// `_source_listener_dir`: `(tree, from the app's bundle)`. `UEFN_DUCKY_LISTENER_SRC` wins,
/// then the app's `bundle/uefn_listener`, then the checkout's `ducky_app/uefn_listener`.
fn listener_source() -> Option<(PathBuf, bool)> {
    let has = |p: &Path| p.join("listener").is_dir();
    if let Some(pin) = std::env::var("UEFN_DUCKY_LISTENER_SRC").ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty()) {
        let p = PathBuf::from(pin);
        if has(&p) {
            return Some((p, false));
        }
        if p.file_name().is_some_and(|n| n == "listener") && p.is_dir() {
            return p.parent().map(|q| (q.to_path_buf(), false));
        }
    }
    let exe_dir = std::env::current_exe().ok().and_then(|e| e.parent().map(Path::to_path_buf));
    let bundled = exe_dir.into_iter().flat_map(|d| [crate::bundle_dir(&d).join("bundle").join("uefn_listener"), d.join("bundle").join("uefn_listener")]);
    if let Some(p) = bundled.into_iter().find(|p| has(p)) {
        return Some((p, true));
    }
    Some(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../ducky_app/uefn_listener")).filter(|p| has(p)).map(|p| (p, false))
}

/// `_source_recency`: the newest `.py` in the tree; a bundled copy's is the exe's own mtime.
fn source_recency(src: &Path, bundled: bool) -> f64 {
    if bundled {
        return std::env::current_exe().ok().and_then(|e| mtime(&e)).unwrap_or(0.0);
    }
    let mut files = Vec::new();
    walk(src, Path::new(""), &mut files);
    files.iter().filter(|r| r.extension().is_some_and(|x| x == "py")).filter_map(|r| mtime(&src.join(r))).fold(0.0, f64::max)
}

/// `"<file count>:<16 hex>"`: sha256 over the sorted `path\tsize\tmtime_ms` rows.
fn stamp_from_rows(mut rows: Vec<String>) -> String {
    use sha2::{Digest, Sha256};
    rows.sort();
    let hex = format!("{:x}", Sha256::digest(rows.join("\n").as_bytes()));
    format!("{}:{}", rows.len(), &hex[..16])
}

/// `listener_tree_stamp` over `root/listener`, as the running listener reports it
/// (`listener/source_stamp.py`; the three share one test vector, or every check reloads).
/// Names, sizes and mtimes: a redeploy that keeps mtimes still changes a name or a size.
pub fn tree_stamp(root: &Path) -> String {
    let mut files = Vec::new();
    walk(root, Path::new("listener"), &mut files);
    let rows = files
        .iter()
        .filter(|r| r.extension().is_some_and(|x| x == "py"))
        .filter_map(|r| {
            let meta = std::fs::metadata(root.join(r)).ok()?;
            let ms = meta.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?.as_millis();
            let rel = r.strip_prefix("listener").unwrap_or(r).to_string_lossy().replace('\\', "/");
            Some(format!("{rel}\t{}\t{ms}", meta.len()))
        })
        .collect();
    stamp_from_rows(rows)
}

/// `_read_deploy_stamp`: `(version, recency)`; a missing or old-style stamp reads as no version.
fn read_deploy_stamp(dest: &Path) -> (String, f64) {
    let text = read_text(&dest.join(DEPLOY_STAMP)).unwrap_or_default();
    let lines: Vec<&str> = text.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    match lines.as_slice() {
        [version, recency, ..] => (version.to_string(), recency.parse().unwrap_or(0.0)),
        _ => (String::new(), 0.0),
    }
}

/// `listener/plugins/__init__.py` when the source ships none (`_overlay_plugin_listeners`).
const PLUGINS_INIT: &str = r#""""Store plugin listener handlers (populated by deploy overlay)."""
from __future__ import annotations
import importlib
import pkgutil
from pathlib import Path
_ROOT = Path(__file__).resolve().parent
for _info in pkgutil.iter_modules([str(_ROOT)]):
    if not _info.name or _info.name.startswith('_'):
        continue
    try:
        importlib.import_module(f'listener.plugins.{_info.name}')
    except Exception:
        pass
"#;
/// A plugin's package `__init__.py` when its `listener/` ships none.
const PLUGIN_PKG_INIT: &str = "\"\"\"Plugin listener handlers \u{2014} import side effects register commands.\"\"\"\n";

/// `from` copied to `to` when their bytes differ, its mtime kept (`copy2`). True when written.
#[allow(clippy::disallowed_methods)] // sync: async callers use spawn_blocking
fn copy_changed(from: &Path, to: &Path) -> std::io::Result<bool> {
    let bytes = std::fs::read(from)?;
    if std::fs::read(to).is_ok_and(|have| have == bytes) {
        return Ok(false);
    }
    if let Some(parent) = to.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(to, &bytes)?;
    std::fs::File::options().write(true).open(to)?.set_modified(std::fs::metadata(from)?.modified()?)?;
    Ok(true)
}

/// `_mirror_overlay`: `dest` made to match `src` file by file; the package `__init__.py`
/// added for a plugin that ships none stays. True when anything changed.
/// ponytail: empty folders are neither copied nor removed (the listener imports files only).
#[allow(clippy::disallowed_methods)] // sync: async callers use spawn_blocking
fn mirror(src: &Path, dest: &Path) -> std::io::Result<bool> {
    let mut wanted = Vec::new();
    walk(src, Path::new(""), &mut wanted);
    let mut changed = false;
    for rel in &wanted {
        changed |= copy_changed(&src.join(rel), &dest.join(rel))?;
    }
    let mut have = Vec::new();
    walk(dest, Path::new(""), &mut have);
    for rel in have.iter().filter(|r| !wanted.contains(r) && r.as_os_str() != "__init__.py") {
        changed |= std::fs::remove_file(dest.join(rel)).is_ok();
    }
    Ok(changed)
}

/// A Store plugin id: `^[a-z0-9][a-z0-9_-]*$` (`ue_web_export` has underscores), never a
/// path part like `..` or a separator.
fn plugin_id_ok(id: &str) -> bool {
    id.chars().next().is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && id.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
}

/// `_overlay_plugin_listeners`: each enabled plugin's `listener/` (under `plugins`) mirrored
/// into `listener/plugins/<id, hyphens as underscores>/`, the loader package written when
/// missing, and overlays of plugins no longer enabled dropped. True when anything changed.
#[allow(clippy::disallowed_methods)] // sync: async callers use spawn_blocking
fn overlay_plugins(dest: &Path, plugins: &Path, enabled: &[String]) -> std::io::Result<bool> {
    let pkg = dest.join("listener").join("plugins");
    std::fs::create_dir_all(&pkg)?;
    let mut changed = false;
    if !pkg.join("__init__.py").is_file() {
        write_text(&pkg.join("__init__.py"), PLUGINS_INIT)?;
        changed = true;
    }
    let mut wanted = std::collections::HashSet::new();
    for pid in enabled {
        // The id names folders here and `mirror` deletes what the plugin doesn't ship: an
        // id like ".." would mirror a plugin over listener/ itself.
        if !plugin_id_ok(pid) {
            continue;
        }
        let src = plugins.join(pid).join("listener");
        if !src.is_dir() {
            continue;
        }
        let name = pid.replace('-', "_");
        wanted.insert(name.clone());
        let to = pkg.join(&name);
        // One plugin failing to copy leaves the others, as Python's `except OSError: continue`.
        let one = || -> std::io::Result<bool> {
            if to.exists() && !to.is_dir() {
                std::fs::remove_file(&to)?;
            }
            std::fs::create_dir_all(&to)?;
            let mut wrote = mirror(&src, &to)?;
            if !to.join("__init__.py").is_file() {
                write_text(&to.join("__init__.py"), PLUGIN_PKG_INIT)?;
                wrote = true;
            }
            Ok(wrote)
        };
        changed |= one().unwrap_or(false);
    }
    for entry in std::fs::read_dir(&pkg).into_iter().flatten().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if entry.file_type().is_ok_and(|t| t.is_dir()) && !name.starts_with('_') && !wanted.contains(&name) {
            changed |= std::fs::remove_dir_all(entry.path()).is_ok();
        }
    }
    Ok(changed)
}

/// `sync_listener_to_appdata`: the core tree (`sync_core`), then the enabled Store plugins'
/// listener overlays (`plugins` = the installed plugins folder, `enabled` their ids), which
/// Python refreshes even when the core copy is skipped. No source: nothing is written.
fn sync_listener(dest: &Path, version: &str, plugins: &Path, enabled: &[String]) -> std::io::Result<bool> {
    let Some(core) = sync_core(dest, version)? else { return Ok(false) };
    Ok(overlay_plugins(dest, plugins, enabled)? | core)
}

/// The core of `sync_listener_to_appdata`, file by file: `dest` made to match the source,
/// copying only files whose bytes differ (mtimes kept, as `copy2` keeps them), then Python's
/// `.deploy_stamp`. Newest wins: an unpinned source older than this version's tree already
/// there is skipped. None when there is no source; else true when anything was written.
/// ponytail: in place, not staged and swapped; the plugin overlays under `listener/plugins/`
/// are left to `overlay_plugins`.
#[allow(clippy::disallowed_methods)] // sync: async callers use spawn_blocking
fn sync_core(dest: &Path, version: &str) -> std::io::Result<Option<bool>> {
    let Some((src, bundled)) = listener_source() else { return Ok(None) };
    let pinned = std::env::var("UEFN_DUCKY_LISTENER_SRC").is_ok_and(|v| !v.trim().is_empty());
    let recency = source_recency(&src, bundled);
    let (stamp_version, dest_recency) = read_deploy_stamp(dest);
    if !pinned && stamp_version == version && dest_recency > recency + 0.001 {
        return Ok(Some(false));
    }
    let mut wanted = Vec::new();
    walk(&src, Path::new(""), &mut wanted);
    let core: [PathBuf; 2] = [["listener", "__init__.py"].iter().collect(), ["listener", "config.py"].iter().collect()];
    if !core.iter().all(|c| wanted.contains(c)) {
        return Err(std::io::Error::other("Listener source copy is incomplete"));
    }
    let mut changed = false;
    for rel in &wanted {
        changed |= copy_changed(&src.join(rel), &dest.join(rel))?;
    }
    let mut have = Vec::new();
    walk(dest, Path::new(""), &mut have);
    let plugins = Path::new("listener").join("plugins");
    let overlay = |r: &Path| r.starts_with(&plugins) && (r.components().count() > 3 || *r == plugins.join("__init__.py"));
    for rel in have.iter().filter(|r| !wanted.contains(r) && r.as_os_str() != DEPLOY_STAMP && !overlay(r)) {
        changed |= std::fs::remove_file(dest.join(rel)).is_ok();
    }
    let stamp = format!("{version}\n{recency:.3}\n");
    if changed || read_text(&dest.join(DEPLOY_STAMP)).ok().as_deref() != Some(stamp.as_str()) {
        write_text(&dest.join(DEPLOY_STAMP), &stamp)?;
        changed = true;
    }
    Ok(Some(changed))
}

/// `_should_auto_reload`: the running listener is stale and this reload is not a repeat.
fn should_auto_reload(running: &str, disk: &str, at: f64) -> bool {
    if disk.is_empty() || running == disk {
        return false;
    }
    let mut last = LAST_AUTO_RELOAD.lock().unwrap_or_else(|e| e.into_inner());
    if last.as_ref().is_some_and(|(r, d, when)| r == running && d == disk && at - when < AUTO_RELOAD_RETRY_S) {
        return false;
    }
    *last = Some((running.to_string(), disk.to_string(), at));
    true
}

/// The listener that answers runs older code than AppData holds: `reload_listener` once.
/// True when a reload was sent.
async fn auto_reload(dest: &Path) -> bool {
    let client = super::listener::listener();
    if client.health(0.5).await.is_none() {
        return false; // offline: nothing to refresh
    }
    let dir = dest.to_path_buf();
    let disk = tokio::task::spawn_blocking(move || tree_stamp(&dir)).await.unwrap_or_default();
    let Ok(pong) = client.send("", "ping", &json!({}), 4.0).await else { return false };
    let running = pong["source_stamp"].as_str().unwrap_or_default().to_string();
    let at = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64());
    if !should_auto_reload(&running, &disk, at) {
        return false;
    }
    let _ = client.send("", "reload_listener", &json!({}), 6.0).await;
    true
}

/// `ship_newest`'s listener step: the listener tree copied into AppData when its bytes changed,
/// then a stale running listener reloaded. True when AppData changed.
pub(crate) async fn ship_listener(api: &Api) -> Result<bool, String> {
    let dest = crate::app_data_dir().join("listener");
    let (to, version) = (dest.clone(), crate::api::site::app_version().to_string());
    let setting = crate::api::settings::load(api).await.ok().and_then(|s| s.fields.get("enabled_uefn_plugins").cloned());
    let data = api.repos.data_dir().to_path_buf();
    let changed = tokio::task::spawn_blocking(move || {
        let mut enabled: Vec<String> = crate::skills::discovery::enabled_plugins(&data, setting.as_ref()).into_iter().collect();
        enabled.sort();
        sync_listener(&to, &version, &data.join("uefn_plugins"), &enabled)
    })
    .await.map_err(|e| e.to_string())?.map_err(|e| format!("listener sync failed: {e}"))?;
    auto_reload(&dest).await;
    Ok(changed)
}

/// UEFN's own Editor.ini (Epic MCP's settings live there).
fn editor_ini() -> PathBuf {
    let local = std::env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_default();
    local.join("UnrealEditorFortnite").join("Saved").join("Config").join("WindowsEditor").join("Editor.ini")
}

static AUTO_START_OFF: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"(?i)bAutoStartServer\s*=\s*False").expect("auto start"));

/// `ensure_editor_auto_start`: Epic MCP's Auto Start on in UEFN's Editor.ini. True when the
/// file was written; a missing Editor.ini is left alone.
#[allow(clippy::disallowed_methods)] // sync: async callers use spawn_blocking
pub fn ensure_editor_auto_start(ini: &Path) -> bool {
    let Ok(bytes) = std::fs::read(ini) else { return false };
    let text = String::from_utf8_lossy(&bytes).replace("\r\n", "\n");
    if AUTO_START_OFF.is_match(&text) {
        return write_text(ini, &AUTO_START_OFF.replace_all(&text, "bAutoStartServer=True")).is_ok();
    }
    if text.contains("bAutoStartServer=True") || text.contains("bAutoStartServer = True") {
        return false;
    }
    let sep = if text.ends_with('\n') { "" } else { "\n" };
    write_text(ini, &format!("{text}{sep}\n[/Script/ModelContextProtocolEditor.ModelContextProtocolEditorSettings]\nbAutoStartServer=True\n")).is_ok()
}

/// `_refused`: Windows refused a write (Controlled folder access, or folder permissions).
fn refused(line: &str) -> bool {
    let low = line.to_lowercase();
    ["access is denied", "permissionerror", "permission denied", "winerror 5]", "errno 13]", "os error 5)", "os error 13)"].iter().any(|w| low.contains(w))
}

/// `deploy_listener`: the island's stub and its Python flag; the first shared call in a
/// process also refreshes every known island, Documents and the Engine hook and adds the
/// listener hint. An `Err` is where Python raises (the `.uefnproject` could not be written).
pub fn deploy_listener(root: &Path, port: u16, shared: bool, known: &[String]) -> std::io::Result<Vec<String>> {
    let do_shared = shared && !SHARED_DONE.swap(true, Ordering::SeqCst);
    let mut logs = if do_shared {
        refresh_inits(root, known)
    } else {
        ensure_project_init(root).unwrap_or_else(|e| vec![format!("init refresh failed for {}: {e}", shown(root))])
    };
    logs.extend(enable_project_python(root)?);
    if ensure_editor_auto_start(&editor_ini()) {
        logs.push("Enabled Epic MCP Auto Start in UEFN Editor.ini".into());
    }
    if do_shared {
        logs.push(format!("Listener port fixed at {port}"));
        logs.push(
            "Listener: with UEFN MCP Toolsets, ForceEnablePython only runs Engine EditorToolset init_unreal — Ducky hooks that file \
             (ducky_listener_boot). Restart UEFN after Deploy, or Tools → Execute Python Script → %LOCALAPPDATA%/UEFN-Ducky/listener/launch_listener.py"
                .into(),
        );
        // ponytail: Python also copies the skill packs into each IDE's folder here
        // (`skill_deploy.sync_skill_on_mcp_update`); that copy has no Rust port yet.
    }
    if logs.iter().any(|line| refused(line)) {
        let hint = crate::files::access::refusal_hint(&root.join("Content").join("Python"), crate::files::access::blocks);
        if !hint.is_empty() {
            logs.push(hint.into());
        }
    }
    Ok(logs)
}

/// Island → the failure last reported for it: one that keeps failing the same way is
/// reported once (`project_deploy._reported`); a deploy that works clears it.
static REPORTED: std::sync::Mutex<Option<std::collections::HashMap<String, String>>> = std::sync::Mutex::new(None);

/// `report_deploy_failure` (no alert: the panel shows it). True when it is new.
fn first_report(island: &str, err: &std::io::Error) -> bool {
    let key = format!("{:?}:{}", err.kind(), err.raw_os_error().map_or_else(|| err.to_string(), |c| c.to_string()));
    let mut reported = REPORTED.lock().unwrap_or_else(|e| e.into_inner());
    reported.get_or_insert_with(Default::default).insert(island.to_string(), key.clone()) != Some(key)
}

/// `deploy_worked`: the island's next failure is reported again.
fn deploy_worked(island: &str) {
    if let Some(reported) = REPORTED.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        reported.remove(island);
    }
}

/// The opened and removed projects, then every island found on disk (`known_project_roots`).
pub(crate) async fn known_roots(api: &Api) -> Vec<String> {
    let Ok(store) = api.repos.store().await else { return Vec::new() };
    let opened = crate::store::projects::opened_rows(store).await.unwrap_or_default().into_iter().map(|(path, _)| path).collect();
    let removed = crate::store::projects::removed_paths(store).await.unwrap_or_default();
    let known = crate::api::project_paths::Known { opened, removed, documents: crate::api::project_paths::documents_dir(), ..Default::default() };
    tokio::task::spawn_blocking(move || known.roots()).await.unwrap_or_default()
}

/// `add_recent_project(root, kind="uefn")`.
async fn add_recent(api: &Api, root: &Path) {
    let norm = crate::api::project_paths::normalize(&shown(root));
    let Ok(store) = api.repos.store().await else { return };
    let open = crate::store::projects::Open { slug: crate::api::project_paths::project_slug(&norm), path: norm, name: String::new(), when: None, kind: "uefn".into() };
    let _ = crate::store::projects::touch(store, open).await;
}

/// The panel's Deploy: `project_path`, else the selected project.
async fn deploy(api: Arc<Api>, args: Map<String, Value>) -> Result<Value, String> {
    let mut path = args.get("project_path").and_then(Value::as_str).unwrap_or_default().trim().to_string();
    if path.is_empty() {
        let fields = match api.repos.settings().await {
            Ok(settings) => settings.load_fields().await.unwrap_or_default(),
            Err(_) => Map::new(),
        };
        path = fields.get("uefn_project_root").and_then(Value::as_str).unwrap_or_default().trim().to_string();
    }
    // ponytail: Python opens a folder picker here; the page's own picker covers it.
    if path.is_empty() {
        return Ok(json!(["No project selected. Pick a project in the header (folder dropdown) or Agent settings, then try again."]));
    }
    if project_root_path(&path).is_ok_and(|root| !has_uefnproject(&root)) {
        let name = Path::new(&path).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        return Ok(json!([format!("{name} is a folder project. The UEFN listener only deploys to islands (folders with a .uefnproject file).")]));
    }
    let root = match resolve_root(Path::new(&path)) {
        Ok(root) => root,
        Err(e) => return Ok(json!([format!("Invalid project: {e}")])),
    };
    let port = super::listener::listener().port();
    let known = known_roots(&api).await;
    let island = root.clone();
    let done = tokio::task::spawn_blocking(move || deploy_listener(&island, port, true, &known)).await.map_err(|e| e.to_string())?;
    let island = shown(&root);
    match done {
        Ok(lines) => {
            deploy_worked(&island);
            add_recent(&api, &root).await;
            // ponytail: Python also writes each line to the panel's log window, which has no
            // Rust port; the page shows the lines it gets back.
            Ok(json!(lines))
        }
        Err(e) => {
            if first_report(&island, &e) {
                crate::api::reports::record_error(&api, "deploy", &format!("Deploy failed for {island}: {e}")).await;
            }
            Ok(json!([format!("Deploy failed: {e}")]))
        }
    }
}

/// A settings save's deploy (`save_agent_settings`' `deploy-listener` thread): the listener
/// into `root` off the caller's path, a failure reported once.
pub fn deploy_in_background(api: Arc<Api>, root: PathBuf) {
    tokio::spawn(async move {
        let port = super::listener::listener().port();
        let known = known_roots(&api).await;
        let island = root.clone();
        let Ok(done) = tokio::task::spawn_blocking(move || deploy_listener(&island, port, true, &known)).await else { return };
        let island = shown(&root);
        match done {
            Ok(_) => deploy_worked(&island),
            Err(e) if first_report(&island, &e) => crate::api::reports::record_error(&api, "deploy", &format!("Deploy failed for {island}: {e}")).await,
            Err(_) => {}
        }
    });
}

pub fn methods() -> Vec<(&'static str, Method)> {
    vec![("deploy", Method { run: |api, args| Box::pin(deploy(api, args)), reach: Reach::Anyone })]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_plain_plugin_id_names_an_overlay_folder() {
        for good in ["blender", "uefn-plugin-x", "ue_web_export", "9lives"] {
            assert!(plugin_id_ok(good), "{good}");
        }
        for bad in ["", "..", ".", "-x", "_x", "a/b", "a\\b", "Blender", "x..y/../", "c:"] {
            assert!(!plugin_id_ok(bad), "{bad}");
        }
    }

    /// The vector `listener/source_stamp.py` and `frontend/deploy.py` assert too.
    #[test]
    fn the_listener_stamp_matches_the_python_twins() {
        assert_eq!(stamp_from_rows(vec!["sub/b.py\t5\t2000".into(), "a.py\t3\t1000".into()]), "2:b099abbdb6f6c537");
    }

    #[test]
    fn a_redeploy_that_keeps_mtimes_still_changes_the_stamp() {
        let root = std::env::temp_dir().join(format!("ducky-stamp-{}", std::process::id()));
        let file = root.join("listener").join("a.py");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        let at = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        let write = |body: &str| {
            std::fs::write(&file, body).unwrap();
            std::fs::File::options().write(true).open(&file).unwrap().set_modified(at).unwrap();
        };
        write("x = 1\n");
        let before = tree_stamp(&root);
        write("x = 10\n");
        assert_ne!(tree_stamp(&root), before);
        assert!(before.starts_with("1:"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn tabs_indent_like_python() {
        let out = dumps_tabs(&json!({"a": {"b": [1, "é"]}, "c": {}}));
        assert_eq!(out, "{\n\t\"a\": {\n\t\t\"b\": [\n\t\t\t1,\n\t\t\t\"\\u00e9\"\n\t\t]\n\t},\n\t\"c\": {}\n}");
    }

    #[test]
    fn auto_start_is_flipped_once_and_a_refusal_is_seen() {
        let dir = std::env::temp_dir().join(format!("ducky-ini-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let ini = dir.join("Editor.ini");
        assert!(!ensure_editor_auto_start(&ini)); // no Editor.ini: left alone
        std::fs::write(&ini, "[A]\nbAutoStartServer = FALSE\n").unwrap();
        assert!(ensure_editor_auto_start(&ini));
        assert!(read_text(&ini).unwrap().contains("bAutoStartServer=True") && !ensure_editor_auto_start(&ini));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(refused("init refresh failed for C:\\x: Access is denied. (os error 5)") && !refused("Installed init_unreal.py"));
    }

    #[test]
    fn a_reload_is_sent_once_per_stale_pair() {
        assert!(!should_auto_reload("3:9", "3:9", 0.0));
        assert!(should_auto_reload("", "3:9", 1.0));
        assert!(!should_auto_reload("", "3:9", 2.0));
        assert!(should_auto_reload("", "3:9", 2.0 + AUTO_RELOAD_RETRY_S));
    }

    #[test]
    fn enabled_plugin_listeners_are_overlaid_and_dropped() {
        let dir = std::env::temp_dir().join(format!("ducky-overlay-{}", std::process::id()));
        let (dest, plugins) = (dir.join("dest"), dir.join("plugins"));
        std::fs::create_dir_all(plugins.join("my-tool").join("listener").join("__pycache__")).unwrap();
        std::fs::write(plugins.join("my-tool").join("listener").join("h.py"), "H = 1\n").unwrap();
        std::fs::write(plugins.join("my-tool").join("listener").join("__pycache__").join("h.pyc"), "x").unwrap();
        std::fs::create_dir_all(dest.join("listener").join("plugins").join("gone")).unwrap();
        let pkg = dest.join("listener").join("plugins");
        assert!(overlay_plugins(&dest, &plugins, &["my-tool".into(), "no-listener".into()]).unwrap());
        assert_eq!(read_text(&pkg.join("__init__.py")).unwrap(), PLUGINS_INIT);
        assert_eq!(read_text(&pkg.join("my_tool").join("__init__.py")).unwrap(), PLUGIN_PKG_INIT);
        assert!(pkg.join("my_tool").join("h.py").is_file() && !pkg.join("my_tool").join("__pycache__").exists());
        assert!(!pkg.join("gone").exists());
        assert!(!overlay_plugins(&dest, &plugins, &["my-tool".into()]).unwrap()); // nothing new
        assert!(overlay_plugins(&dest, &plugins, &[]).unwrap() && !pkg.join("my_tool").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_init_is_ours() {
        assert!(is_ducky_owned(&init_text()));
        assert!(!is_ducky_owned("import unreal\nimport ducky_init_unreal\n"));
    }
}
