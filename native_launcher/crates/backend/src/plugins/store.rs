//! Installing, updating and removing Store plugins on disk (`uefn_plugins/store.py`,
//! `_import_plugin_from_bytes` and `_uninstall_uefn_plugin`'s file work).
//!
//! Every function here blocks: call it inside `spawn_blocking`.
//!
//! An install never leaves half a plugin: the zip is read whole (a bad CRC refuses it
//! before anything is written), the new version is written into `.staging/`, and only then
//! does the installed folder move aside (`<staging>-old`) and the new one move in. A stop
//! between those two renames leaves the old folder in `.staging/`: [`sweep_staging`], at
//! the next start, moves it back.
//!
//! ponytail: the checks that read Python plugin code or the Store's signature (signing,
//! `min_app_version`, `data_locks`, asset packs, bundled skills, plugins this one
//! replaces) are the sidecar's `store_precheck`; this is the file transaction after them.

#![allow(clippy::disallowed_methods)]

use std::fs;
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde_json::{json, Map, Value};

pub const PLUGIN_MANIFEST: &str = "plugin.json";
pub const MAX_PLUGIN_ZIP_BYTES: usize = 100 * 1024 * 1024;
pub const MAX_PLUGIN_UNCOMPRESSED_BYTES: u64 = 4 * MAX_PLUGIN_ZIP_BYTES as u64;
const STAGING: &str = ".staging";

/// One install or removal at a time (Python's `plugin-installs` file lock).
/// ponytail: in this process only; the Python backend's installs go when its routes do.
static INSTALLS: Mutex<()> = Mutex::new(());

/// Where an install may stop, for the tests that stop it there.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Stop {
    Never,
    /// The new version is written into `.staging/`, nothing installed was touched.
    Staged,
    /// The installed folder moved aside, the new one is not in yet.
    MovedAside,
}

pub struct Install<'a> {
    pub source: &'a str,
    pub replace: bool,
    /// The Store's signed version record, already checked (`signing.verify_download`).
    pub signed_record: Option<&'a Value>,
    /// Files written beside plugin.json (the signed record's own file).
    pub extra_files: Vec<(String, Vec<u8>)>,
    pub stop: Stop,
}

fn fail(error: impl std::fmt::Display) -> Value {
    json!({"ok": false, "error": error.to_string()})
}

/// `normalize_plugin_id`: lowercase, spaces to `_`, `^[a-z][a-z0-9_-]{0,63}$`.
pub fn normalize_plugin_id(raw: &str) -> Result<String, String> {
    let pid = raw.trim().to_lowercase().replace(' ', "_");
    let ok = pid.len() <= 64
        && pid.chars().next().is_some_and(|c| c.is_ascii_lowercase())
        && pid.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-');
    if ok {
        Ok(pid)
    } else {
        Err(format!("Invalid plugin id: {}", py_quote(raw)))
    }
}

/// `repr(str)` for the ids an error names.
fn py_quote(text: &str) -> String {
    if text.contains('\'') && !text.contains('"') {
        format!("\"{text}\"")
    } else {
        format!("'{}'", text.replace('\\', "\\\\").replace('\'', "\\'"))
    }
}

fn parts(name: &str) -> Vec<&str> {
    name.split(['/', '\\']).filter(|part| !part.is_empty() && *part != ".").collect()
}

/// Every file of the zip, read whole: `Err` names the first entry that is corrupt.
fn read_members(data: &[u8]) -> Result<Vec<(String, Vec<u8>)>, String> {
    let mut zip = zip::ZipArchive::new(Cursor::new(data)).map_err(|error| format!("Invalid zip: {error}"))?;
    let total: u64 = (0..zip.len()).filter_map(|i| zip.by_index_raw(i).ok().filter(|f| !f.is_dir()).map(|f| f.size())).sum();
    if total > MAX_PLUGIN_UNCOMPRESSED_BYTES {
        return Err(format!("zip expands to {total} bytes (max {MAX_PLUGIN_UNCOMPRESSED_BYTES}) — refusing to extract"));
    }
    let mut out = Vec::new();
    for i in 0..zip.len() {
        let mut file = zip.by_index(i).map_err(|error| format!("Invalid zip: {error}"))?;
        if file.is_dir() {
            continue;
        }
        let name = file.name().map_err(|error| format!("Invalid zip: {error}"))?.to_string();
        let mut payload = Vec::with_capacity(file.size() as usize);
        file.read_to_end(&mut payload).map_err(|error| format!("Corrupt zip entry {name}: Bad CRC-32 (refusing install): {error}"))?;
        out.push((name, payload));
    }
    Ok(out)
}

/// `parse_plugin_manifest_from_zip`: plugin.json at the root or one folder down.
pub fn parse_manifest(members: &[(String, Vec<u8>)]) -> Result<Map<String, Value>, String> {
    let (_, raw) = members
        .iter()
        .find(|(name, _)| {
            let p = parts(name);
            p.last() == Some(&PLUGIN_MANIFEST) && p.len() <= 2 && !p.contains(&"..")
        })
        .ok_or("zip missing plugin.json")?;
    let text = std::str::from_utf8(raw).map_err(|error| error.to_string())?;
    match serde_json::from_str::<Value>(text).map_err(|error| error.to_string())? {
        Value::Object(manifest) => {
            normalize_plugin_id(manifest.get("id").and_then(Value::as_str).unwrap_or_default())?;
            Ok(manifest)
        }
        _ => Err("plugin.json must be an object".into()),
    }
}

/// `json.dumps(data, indent=2) + "\n"`: two spaces, everything past ASCII as `\uXXXX`.
pub fn manifest_text(manifest: &Map<String, Value>) -> String {
    let pretty = serde_json::to_string_pretty(manifest).unwrap_or_default();
    let mut out = String::with_capacity(pretty.len() + 1);
    for ch in pretty.chars() {
        if ch.is_ascii() {
            out.push(ch);
        } else {
            let mut units = [0u16; 2];
            for unit in ch.encode_utf16(&mut units) {
                out.push_str(&format!("\\u{unit:04x}"));
            }
        }
    }
    out.push('\n');
    out
}

pub(crate) fn read_manifest(dir: &Path) -> Option<Map<String, Value>> {
    match serde_json::from_slice(&fs::read(dir.join(PLUGIN_MANIFEST)).ok()?).ok()? {
        Value::Object(manifest) => Some(manifest),
        _ => None,
    }
}

fn new_staging(root: &Path, pid: &str) -> std::io::Result<PathBuf> {
    let staging_root = root.join(STAGING);
    fs::create_dir_all(&staging_root)?;
    for n in 0..1000u32 {
        let dir = staging_root.join(format!("plugin-{pid}-{}{n}", std::process::id()));
        match fs::create_dir(&dir) {
            Ok(()) => return Ok(dir),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    Err(std::io::Error::other("no free staging folder"))
}

/// Install a plugin zip into `root` (the `uefn_plugins` folder).
pub fn install_zip(root: &Path, data: &[u8], how: Install<'_>) -> Value {
    let _one = INSTALLS.lock().unwrap_or_else(|held| held.into_inner());
    if data.len() > MAX_PLUGIN_ZIP_BYTES {
        return fail(format!("zip exceeds max size ({MAX_PLUGIN_ZIP_BYTES} bytes)"));
    }
    let members = match read_members(data) {
        Ok(members) => members,
        Err(error) => return fail(error),
    };
    let manifest = match parse_manifest(&members) {
        Ok(manifest) => manifest,
        Err(error) => return fail(error),
    };
    let pid = match normalize_plugin_id(manifest.get("id").and_then(Value::as_str).unwrap_or_default()) {
        Ok(pid) => pid,
        Err(error) => return fail(error),
    };
    let dest = root.join(&pid);
    let existing = dest.is_dir().then(|| read_manifest(&dest)).flatten();
    let existing_source = existing.as_ref().and_then(|m| m.get("source")).and_then(Value::as_str).unwrap_or_default().to_string();
    if existing.is_some() && !existing_source.is_empty() && existing_source != how.source {
        return fail(format!(
            "Plugin {pid} already installed from {} — uninstall it before installing from {}",
            py_quote(&existing_source),
            py_quote(how.source)
        ));
    }
    if dest.is_dir() && !how.replace {
        return fail(format!("Plugin {pid} already installed"));
    }
    // One top folder holding plugin.json is stripped (`discord/plugin.json`).
    let tops: std::collections::BTreeSet<&str> = members.iter().filter_map(|(name, _)| parts(name).first().copied()).collect();
    let strip = (tops.len() == 1).then(|| *tops.iter().next().unwrap()).filter(|top| members.iter().any(|(name, _)| parts(name) == [*top, PLUGIN_MANIFEST]));
    let mut planned: Vec<(Vec<String>, &[u8])> = Vec::new();
    for (name, payload) in &members {
        let p = parts(name);
        if p.is_empty() || p.contains(&"..") || name.starts_with('/') || name.starts_with('\\') || p[0].contains(':') {
            continue;
        }
        let rel: Vec<String> = if strip == Some(p[0]) { p[1..].iter().map(|s| s.to_string()).collect() } else { p.iter().map(|s| s.to_string()).collect() };
        if !rel.is_empty() {
            planned.push((rel, payload));
        }
    }
    if planned.is_empty() {
        return fail("zip has no installable files");
    }
    let _ = sweep_staging(root);
    let staging = match new_staging(root, &pid) {
        Ok(staging) => staging,
        Err(error) => return fail(format!("Install failed: {error}")),
    };
    let written = (|| -> Result<Map<String, Value>, String> {
        for (rel, payload) in &planned {
            let target = rel.iter().fold(staging.clone(), |dir, part| dir.join(part));
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            }
            fs::write(&target, payload).map_err(|e| e.to_string())?;
        }
        let mut written = read_manifest(&staging).ok_or("plugin.json missing after extract")?;
        written.insert("id".into(), pid.clone().into());
        let kind = written.get("kind").filter(|v| crate::store::pyjson::truthy(v)).cloned().unwrap_or_else(|| "plugin".into());
        written.insert("kind".into(), kind);
        written.insert("source".into(), how.source.into());
        if let Some(record) = how.signed_record.and_then(Value::as_object) {
            let field = |name: &str| record.get(name).and_then(Value::as_str).unwrap_or_default().trim().to_string();
            if !field("slug").is_empty() {
                written.insert("store_slug".into(), field("slug").into());
            }
            let (vis, audience) = (field("visibility"), field("audience"));
            if !vis.is_empty() {
                written.insert("visibility".into(), vis.clone().into());
            }
            if vis != "public" && !vis.is_empty() && !audience.is_empty() {
                written.insert("audience".into(), audience.into());
            }
        }
        fs::write(staging.join(PLUGIN_MANIFEST), manifest_text(&written)).map_err(|e| e.to_string())?;
        for (name, bytes) in &how.extra_files {
            fs::write(staging.join(name), bytes).map_err(|e| e.to_string())?;
        }
        Ok(written)
    })();
    let written = match written {
        Ok(written) => written,
        Err(error) => {
            let _ = fs::remove_dir_all(&staging);
            return fail(format!("Install failed: {error}"));
        }
    };
    if how.stop == Stop::Staged {
        return fail("stopped (test)");
    }
    let old = staging.with_file_name(format!("{}-old", staging.file_name().unwrap().to_string_lossy()));
    if dest.exists() {
        if let Err(error) = fs::rename(&dest, &old) {
            let _ = fs::remove_dir_all(&staging);
            return fail(format!("Install failed: {error}"));
        }
    }
    if how.stop == Stop::MovedAside {
        return fail("stopped (test)");
    }
    if let Err(error) = fs::rename(&staging, &dest) {
        if old.exists() {
            let _ = fs::rename(&old, &dest);
        }
        let _ = fs::remove_dir_all(&staging);
        return fail(format!("Install failed: {error}"));
    }
    let _ = fs::remove_dir_all(&old);
    json!({
        "ok": true,
        "id": pid,
        "version": written.get("version").map(crate::store::pyjson::pystr).unwrap_or_default(),
        "source": how.source,
        "path": dest.to_string_lossy(),
        "was_installed": existing.is_some(),
        "default_enabled": written.get("default_enabled").map(crate::store::pyjson::truthy).unwrap_or(true),
    })
}

/// What a stopped install left in `.staging/`: an installed folder moved aside whose new
/// version never moved in goes back; everything else goes. Returns the plugins put back.
pub fn sweep_staging(root: &Path) -> Vec<String> {
    let mut back = Vec::new();
    let Ok(entries) = fs::read_dir(root.join(STAGING)) else { return back };
    for entry in entries.flatten() {
        let path = entry.path();
        let is_old = path.file_name().is_some_and(|name| name.to_string_lossy().ends_with("-old"));
        if is_old {
            if let Some(pid) = read_manifest(&path).and_then(|m| m.get("id").and_then(Value::as_str).map(str::to_string)) {
                let dest = root.join(&pid);
                if !dest.exists() && fs::rename(&path, &dest).is_ok() {
                    back.push(pid);
                    continue;
                }
            }
        }
        let _ = fs::remove_dir_all(&path);
    }
    back
}

/// `_uninstall_uefn_plugin`'s file work: the folder moves aside whole, then goes. The
/// caller turns the plugin off first (settings) so a stop here never shows it on.
pub fn remove_files(root: &Path, plugin_id: &str) -> Result<String, String> {
    let _one = INSTALLS.lock().unwrap_or_else(|held| held.into_inner());
    let pid = normalize_plugin_id(plugin_id)?;
    let dest = root.join(&pid);
    if !dest.is_dir() {
        return Err(format!("UEFN plugin not found: {pid}"));
    }
    let staging_root = root.join(STAGING);
    fs::create_dir_all(&staging_root).map_err(|e| e.to_string())?;
    let gone = staging_root.join(format!("removed-{pid}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&gone);
    match fs::rename(&dest, &gone) {
        Ok(()) => {
            let _ = fs::remove_dir_all(&gone);
        }
        Err(_) => {
            let _ = fs::remove_dir_all(&dest); // a held file: delete what can go, as Python does
        }
    }
    Ok(pid)
}

/// `install_stopped_halfway`: still on, but no plugin.json.
pub fn install_stopped_halfway(root: &Path, plugin_id: &str, enabled: &[String]) -> bool {
    normalize_plugin_id(plugin_id).is_ok_and(|pid| read_manifest(&root.join(&pid)).is_none() && enabled.contains(&pid))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn zip_of(files: &[(&str, &str)]) -> Vec<u8> {
        let mut out = Cursor::new(Vec::new());
        {
            let mut zip = zip::ZipWriter::new(&mut out);
            for (name, body) in files {
                // Stored: the tests find a file's bytes in the zip to break them.
                zip.start_file(*name, zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored)).unwrap();
                zip.write_all(body.as_bytes()).unwrap();
            }
            zip.finish().unwrap();
        }
        out.into_inner()
    }

    fn plugin(version: &str) -> Vec<u8> {
        zip_of(&[("demo/plugin.json", &format!(r#"{{"id": "Demo", "version": "{version}", "label": "Démo"}}"#)), ("demo/backend/main.py", version)])
    }

    fn root(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ducky-store-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn how(stop: Stop) -> Install<'static> {
        Install { source: "store", replace: true, signed_record: None, extra_files: Vec::new(), stop }
    }

    fn installed_version(root: &Path) -> String {
        fs::read_to_string(root.join("demo/backend/main.py")).unwrap()
    }

    #[test]
    fn an_install_strips_the_top_folder_and_records_where_it_came_from() {
        let root = root("install");
        let answer = install_zip(&root, &plugin("1.0.0"), how(Stop::Never));
        assert_eq!(answer["ok"], true, "{answer}");
        assert_eq!(answer["id"], "demo");
        let text = fs::read_to_string(root.join("demo/plugin.json")).unwrap();
        assert_eq!(text, "{\n  \"id\": \"demo\",\n  \"version\": \"1.0.0\",\n  \"label\": \"D\\u00e9mo\",\n  \"kind\": \"plugin\",\n  \"source\": \"store\"\n}\n");
        let other = install_zip(&root, &plugin("2.0.0"), Install { source: "local", ..how(Stop::Never) });
        assert_eq!(other["error"], "Plugin demo already installed from 'store' — uninstall it before installing from 'local'");
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn an_install_stopped_at_each_step_leaves_the_old_version_working() {
        let root = root("stops");
        assert_eq!(install_zip(&root, &plugin("1.0.0"), how(Stop::Never))["ok"], true);
        assert_eq!(install_zip(&root, &plugin("2.0.0"), how(Stop::Staged))["ok"], false);
        assert_eq!(installed_version(&root), "1.0.0");
        assert_eq!(install_zip(&root, &plugin("2.0.0"), how(Stop::MovedAside))["ok"], false);
        assert!(!root.join("demo").exists()); // the crash window: the next start puts it back
        assert_eq!(sweep_staging(&root), vec!["demo".to_string()]);
        assert_eq!(installed_version(&root), "1.0.0");
        assert_eq!(fs::read_dir(root.join(STAGING)).unwrap().count(), 0);
        assert_eq!(install_zip(&root, &plugin("2.0.0"), how(Stop::Never))["ok"], true);
        assert_eq!(installed_version(&root), "2.0.0");
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_corrupt_zip_is_refused_before_anything_is_written() {
        let root = root("corrupt");
        assert_eq!(install_zip(&root, &plugin("1.0.0"), how(Stop::Never))["ok"], true);
        let mut bad = plugin("2.0.0");
        let body = bad.windows(5).rposition(|w| w == b"2.0.0").unwrap(); // main.py, after plugin.json
        bad[body] ^= 0x01;
        let answer = install_zip(&root, &bad, how(Stop::Never));
        assert_eq!(answer["ok"], false, "{answer}");
        assert_eq!(installed_version(&root), "1.0.0");
        assert_eq!(install_zip(&root, &zip_of(&[("x.txt", "1")]), how(Stop::Never))["error"], "zip missing plugin.json");
        assert_eq!(install_zip(&root, b"not a zip", how(Stop::Never))["ok"], false);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn zip_slip_members_are_skipped_and_removal_takes_the_folder() {
        let root = root("slip");
        let zip = zip_of(&[("plugin.json", r#"{"id": "demo"}"#), ("../evil.txt", "x"), ("ok/file.txt", "y")]);
        assert_eq!(install_zip(&root, &zip, how(Stop::Never))["ok"], true);
        assert!(!root.parent().unwrap().join("evil.txt").exists());
        assert!(root.join("demo/ok/file.txt").exists());
        assert!(!install_stopped_halfway(&root, "demo", &["demo".into()]));
        assert_eq!(remove_files(&root, "demo"), Ok("demo".to_string()));
        assert!(!root.join("demo").exists());
        assert!(install_stopped_halfway(&root, "demo", &["demo".into()]));
        assert_eq!(remove_files(&root, "demo"), Err("UEFN plugin not found: demo".to_string()));
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn plugin_ids_are_normalized_as_python_does() {
        assert_eq!(normalize_plugin_id(" My Plugin "), Ok("my_plugin".to_string()));
        assert_eq!(normalize_plugin_id("9x"), Err("Invalid plugin id: '9x'".to_string()));
        assert!(normalize_plugin_id(&"a".repeat(65)).is_err());
    }
}
