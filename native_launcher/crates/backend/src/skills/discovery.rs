//! Where skill packs live and what each pack's manifest says (`backend/skills/discovery.py`,
//! `ownership.py`, `manifest.py`).
//!
//! Every lookup goes through one [`Pass`]: the plugin tree, the enabled plugins and the
//! bundled folder are read once when it is made, never again per pack. (Python's skill
//! deploy once re-walked the plugin tree for every pack it looked up, 200 times a sync;
//! here a pass cannot do that.) Blocking: call it inside `spawn_blocking`.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::{json, Map, Value};

use super::frontmatter::{is_digits, meta_map, parse, read, strip, text_or_empty};
use crate::store::pyjson::truthy;

pub const SKILL_PACKS_DIR: &str = "skill_packs";
pub const PACK_FILE: &str = "SKILL.md";
pub const REFERENCES_DIR: &str = "references";
pub const CORE_ID: &str = "core";
pub const PLUGINS_DIR: &str = "uefn_plugins";
pub const PLUGIN_MANIFEST: &str = "plugin.json";
pub const DEFAULT_COMMERCIAL_LICENSE: &str = "All Rights Reserved";

/// How many times a pass walked the plugin tree: tests check one pass is one walk.
pub static TREE_WALKS: AtomicUsize = AtomicUsize::new(0);

/// `^[a-z][a-z0-9_-]{0,63}$`: a pack, sub-skill or plugin id.
pub fn valid_id(id: &str) -> bool {
    let mut chars = id.chars();
    chars.next().is_some_and(|c| c.is_ascii_lowercase())
        && id.len() <= 64
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
}

/// `normalize_pack_id` / `normalize_plugin_id`.
pub fn normalize_id(id: &str) -> Option<String> {
    let cleaned = strip(id).to_lowercase().replace(' ', "_");
    valid_id(&cleaned).then_some(cleaned)
}

/// One plugin-owned pack: who owns it, where, and whether agents may load it.
#[derive(Clone, Debug)]
pub struct Owned {
    pub plugin_id: String,
    pub path: PathBuf,
    pub active: bool,
}

/// One skills pass over this PC's packs.
pub struct Pass {
    pub appdata: PathBuf,
    pub bundled: Option<PathBuf>,
    pub owned: BTreeMap<String, Owned>,
    /// Every plugin skill folder as listed: `(pack_id, plugin_id, path)`.
    pub listed: Vec<(String, String, PathBuf)>,
}

/// The plugins switched on (`get_enabled_plugin_ids` + `is_plugin_enabled`): the
/// `enabled_uefn_plugins` setting, or before there is one every installed plugin that
/// does not say `default_enabled: false`; each one only while its plugin.json is there.
pub fn enabled_plugins(appdata: &Path, setting: Option<&Value>) -> HashSet<String> {
    let plugins = appdata.join(PLUGINS_DIR);
    let ids: Vec<String> = match setting.and_then(Value::as_array) {
        Some(items) => items.iter().filter_map(|item| normalize_id(&crate::store::pyjson::pystr(item))).collect(),
        None => sorted_children(&plugins)
            .into_iter()
            .filter(|c| c.is_dir())
            .filter_map(|c| {
                let m = read_json(&c.join(PLUGIN_MANIFEST)).filter(|m| !m.is_empty())?;
                if !m.get("default_enabled").is_none_or(truthy) {
                    return None;
                }
                let mut raw = text_or_empty(m.get("id"));
                if raw.is_empty() {
                    raw = c.file_name()?.to_string_lossy().to_string();
                }
                normalize_id(&raw)
            })
            .collect(),
    };
    ids.into_iter().filter(|pid| plugins.join(pid).join(PLUGIN_MANIFEST).is_file()).collect()
}

/// The shipped packs: next to the app (`_internal/frontend/skill_packs` in a frozen
/// build), or the source checkout's.
pub fn bundled_dir() -> Option<PathBuf> {
    // The parity tests point both backends at one fixture tree.
    if std::env::var_os("DUCKY_TESTS_ISOLATED_APPDATA").is_some() {
        if let Some(dir) = std::env::var_os("DUCKY_TESTS_BUNDLED_SKILL_PACKS") {
            return Some(resolved(Path::new(&dir)));
        }
    }
    let mut candidates = Vec::new();
    if let Some(exe_dir) = std::env::current_exe().ok().and_then(|exe| exe.parent().map(Path::to_path_buf)) {
        candidates.push(crate::bundle_dir(&exe_dir).join("frontend").join(SKILL_PACKS_DIR));
        candidates.push(exe_dir.join("frontend").join(SKILL_PACKS_DIR));
    }
    candidates.push(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../ducky_app/frontend").join(SKILL_PACKS_DIR));
    // Resolved, as Python resolves its own path: the folder is part of each pack's revision.
    candidates.into_iter().find(|dir| dir.is_dir()).map(|dir| resolved(&dir))
}

/// `Path.resolve()`, without Windows' `\\?\` prefix.
pub fn resolved(path: &Path) -> PathBuf {
    let full = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let text = full.to_string_lossy();
    text.strip_prefix(r"\\?\").filter(|rest| !rest.starts_with("UNC")).map_or(full.clone(), PathBuf::from)
}

fn read_json(path: &Path) -> Option<Map<String, Value>> {
    serde_json::from_str::<Value>(&read(path)?).ok()?.as_object().cloned()
}

#[allow(clippy::disallowed_methods)]
pub fn sorted_children(dir: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = std::fs::read_dir(dir).map(|it| it.flatten().map(|e| e.path()).collect()).unwrap_or_default();
    out.sort_by_key(|p| path_key(p));
    out
}

/// How Python sorts paths: case-insensitively on Windows.
pub fn path_key(path: &Path) -> String {
    let text = path.to_string_lossy().to_string();
    if cfg!(windows) { text.to_lowercase() } else { text }
}

impl Pass {
    /// Read the plugin tree once. `enabled` is [`enabled_plugins`].
    pub fn new(appdata: &Path, enabled: &HashSet<String>) -> Pass {
        Pass::with_bundled(appdata, enabled, bundled_dir())
    }

    pub fn with_bundled(appdata: &Path, enabled: &HashSet<String>, bundled: Option<PathBuf>) -> Pass {
        TREE_WALKS.fetch_add(1, Ordering::Relaxed);
        let plugins = appdata.join(PLUGINS_DIR);
        let mut owned: BTreeMap<String, Owned> = BTreeMap::new();
        let mut listed = Vec::new();
        for child in sorted_children(&plugins).into_iter().filter(|c| c.is_dir()) {
            let Some(manifest) = read_json(&child.join(PLUGIN_MANIFEST)).filter(|m| !m.is_empty()) else { continue };
            let raw = text_or_empty(manifest.get("id"));
            let name = child.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
            let Some(pid) = normalize_id(if raw.is_empty() { &name } else { &raw }) else { continue };
            let on = enabled.contains(&pid);
            for skill in sorted_children(&child.join("skills")).into_iter().filter(|d| d.is_dir() && d.join(PACK_FILE).is_file()) {
                let pack_id = skill.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
                listed.push((pack_id.clone(), pid.clone(), skill.clone()));
                // The first entry names the owner; an active later one gives the path.
                let first = owned.get(&pack_id).cloned();
                let owner = first.as_ref().map_or(pid.clone(), |f| f.plugin_id.clone());
                let entry = if on {
                    Owned { plugin_id: owner, path: skill.clone(), active: true }
                } else {
                    first.unwrap_or(Owned { plugin_id: owner, path: skill.clone(), active: false })
                };
                owned.insert(pack_id, entry);
            }
        }
        Pass { appdata: appdata.to_path_buf(), bundled, owned, listed }
    }

    pub fn packs_dir(&self) -> PathBuf {
        self.appdata.join(SKILL_PACKS_DIR)
    }

    fn active_path(&self, pack_id: &str) -> Option<&PathBuf> {
        self.owned.get(pack_id).filter(|o| o.active).map(|o| &o.path)
    }

    pub fn pack_roots(&self, pack_id: &str) -> Vec<PathBuf> {
        let mut roots = vec![self.packs_dir().join(pack_id)];
        roots.extend(self.active_path(pack_id).cloned());
        roots.extend(self.bundled.as_ref().map(|b| b.join(pack_id)));
        roots
    }

    pub fn is_bundled(&self, pack_id: &str) -> bool {
        self.bundled.as_ref().is_some_and(|b| b.join(pack_id).join(PACK_FILE).is_file())
    }

    pub fn plugin_owner(&self, pack_id: &str) -> Option<String> {
        self.owned.get(pack_id).map(|o| o.plugin_id.clone()).filter(|p| !p.is_empty())
    }

    /// AppData packs and active plugin packs, sorted.
    pub fn list_pack_ids(&self) -> Vec<String> {
        let mut ids: HashSet<String> = sorted_children(&self.packs_dir())
            .into_iter()
            .filter(|c| c.is_dir() && c.join(PACK_FILE).is_file())
            .filter_map(|c| c.file_name().map(|n| n.to_string_lossy().to_string()))
            .collect();
        ids.extend(self.owned.iter().filter(|(_, o)| o.active).map(|(id, _)| id.clone()));
        let mut ids: Vec<String> = ids.into_iter().collect();
        ids.sort();
        ids
    }

    /// `load_pack_manifest`.
    /// ponytail: no `cache_docs` manifest cache; this pass reads each SKILL.md once anyway.
    pub fn load_pack_manifest(&self, pack_id: &str) -> Option<Map<String, Value>> {
        let mut kind = if self.is_bundled(pack_id) { "bundled" } else if self.plugin_owner(pack_id).is_some() { "plugin" } else { "custom" };
        let root = self.pack_roots(pack_id).into_iter().find(|r| r.join(PACK_FILE).is_file())?;
        if kind == "custom" {
            let (meta, _) = parse(&read(&root.join(PACK_FILE)).unwrap_or_default());
            if strip(&text_or_empty(meta_map(&meta).get("source"))) == "store" {
                kind = "store";
            }
        }
        let mut manifest = manifest_from_skill_dir(&root, pack_id, kind);
        if let Some(owner) = self.plugin_owner(pack_id) {
            manifest.insert("source_plugin_id".into(), json!(owner));
        }
        if kind == "plugin" {
            if strip(&text_or_empty(manifest.get("license"))).is_empty() {
                manifest.insert("license".into(), json!(DEFAULT_COMMERCIAL_LICENSE));
            }
            manifest.entry("allow_redistribute").or_insert(json!(false));
        }
        Some(manifest)
    }
}

/// `references/*.md`, by their `order` (9999 without one), then name.
#[allow(clippy::disallowed_methods)]
pub fn reference_files(root: &Path) -> Vec<PathBuf> {
    let dir = root.join(REFERENCES_DIR);
    let mut files: Vec<(i64, String, PathBuf)> = std::fs::read_dir(&dir)
        .map(|it| it.flatten().map(|e| e.path()).collect::<Vec<_>>())
        .unwrap_or_default()
        .into_iter()
        .filter(|p| is_md(p))
        .map(|p| {
            let (meta, _) = parse(&read(&p).unwrap_or_default());
            let order = meta_map(&meta).get("order").and_then(Value::as_i64).unwrap_or(9999);
            (order, p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default(), p)
        })
        .collect();
    files.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
    files.into_iter().map(|(_, _, p)| p).collect()
}

/// `*.md` as Python's glob matches it (case-insensitively on Windows).
pub fn is_md(path: &Path) -> bool {
    let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    let md = if cfg!(windows) { name.to_lowercase().ends_with(".md") } else { name.ends_with(".md") };
    md && path.is_file()
}

/// `skill_version_key` (`parse_plugin_version`): `(major, minor, patch)`, a bare number
/// being a patch.
pub fn version_key(raw: &Value) -> (i64, i64, i64) {
        match raw {
            Value::Null | Value::Bool(_) => (0, 0, 0),
            Value::Number(n) => (0, 0, n.as_i64().unwrap_or_else(|| n.as_f64().unwrap_or(0.0) as i64).max(0)),
            other => {
                let s = strip(&crate::store::pyjson::pystr(other)).to_string();
                if s.is_empty() {
                    return (0, 0, 0);
                }
                if is_digits(&s) {
                    return (0, 0, s.parse().unwrap_or(0));
                }
                let base = s.split('+').next().unwrap_or("").split('-').next().unwrap_or("");
                let mut nums = Vec::new();
                for part in base.split('.').take(3) {
                    if !is_digits(part) {
                        return (0, 0, 0);
                    }
                    nums.push(part.parse().unwrap_or(0));
                }
                nums.resize(3, 0);
                (nums[0], nums[1], nums[2])
            }
        }
}

/// `next_skill_version`: a number counts up; `a.b.c` bumps its patch.
pub fn next_version(raw: Option<&Value>) -> Value {
    let value = skill_version(raw);
    if let Some(n) = value.as_i64() {
        return json!(n + 1);
    }
    let (a, b, c) = version_key(&value);
    json!(format!("{a}.{b}.{}", c + 1))
}

/// `skill_version`: a bare number stays a number; a semantic version stays text.
pub fn skill_version(raw: Option<&Value>) -> Value {
    let parse_version = version_key;
    let raw = raw.cloned().unwrap_or(Value::Null);
    if let Value::String(s) = &raw {
        let s = strip(s);
        if !s.is_empty() && !is_digits(s) && parse_version(&raw) != (0, 0, 0) {
            let shown = s.split('+').next().unwrap_or("").split('-').next().unwrap_or("").to_string();
            return if is_digits(&shown) { json!(shown.parse::<i64>().unwrap_or(0)) } else { json!(shown) };
        }
    }
    match parse_version(&raw) {
        (0, 0, c) => json!(c),
        (a, b, c) => json!(format!("{a}.{b}.{c}")),
    }
}

/// Pack publishing fields from SKILL.md frontmatter.
fn commercial_fields(meta: &Map<String, Value>) -> Map<String, Value> {
    let md = meta_map(meta);
    let mut out = Map::new();
    if meta.get("license").is_some_and(truthy) {
        out.insert("license".into(), json!(text_or_empty(meta.get("license"))));
    }
    for key in ["author", "copyright", "homepage", "contact"] {
        if md.get(key).is_some_and(truthy) {
            out.insert(key.into(), json!(text_or_empty(md.get(key))));
        }
    }
    if let Some(allow) = md.get("allow_redistribute") {
        out.insert("allow_redistribute".into(), json!(truthy(allow)));
    }
    for key in ["source", "store_slug", "origin"] {
        if md.get(key).is_some_and(truthy) {
            out.insert(key.into(), json!(strip(&text_or_empty(md.get(key)))));
        }
    }
    out
}

/// `_manifest_from_skill_dir`.
pub fn manifest_from_skill_dir(root: &Path, pack_id: &str, kind: &str) -> Map<String, Value> {
    let (meta, _) = parse(&read(&root.join(PACK_FILE)).unwrap_or_default());
    let md = meta_map(&meta);
    let label = [md.get("label"), meta.get("name")].into_iter().flatten().find(|v| truthy(v)).map(crate::store::pyjson::pystr).unwrap_or_else(|| pack_id.to_string());
    let pack_origin = strip(&text_or_empty(md.get("origin"))).to_lowercase();
    let core_origin = if !pack_origin.is_empty() {
        pack_origin
    } else {
        match kind {
            "plugin" => "plugin",
            "bundled" => "shipped",
            _ if kind == "store" || text_or_empty(md.get("source")) == "store" => "store",
            _ => "user",
        }
        .to_string()
    };
    let description = text_or_empty(meta.get("description"));
    let mut manifest = Map::new();
    manifest.insert("id".into(), json!(pack_id));
    manifest.insert("label".into(), json!(label));
    manifest.insert("version".into(), skill_version(md.get("version")));
    manifest.insert("kind".into(), json!(kind));
    manifest.insert("description".into(), json!(description));
    let mut subs = vec![json!({
        "id": CORE_ID, "file": PACK_FILE, "label": "Core", "description": description,
        "default_enabled": true, "always_on": true, "origin": core_origin,
    })];
    for (key, value) in commercial_fields(&meta) {
        manifest.insert(key, value);
    }
    for file in reference_files(root) {
        let (rmeta, _) = parse(&read(&file).unwrap_or_default());
        let rmd = meta_map(&rmeta);
        let stem = file.file_stem().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        let name = file.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        let label = [rmd.get("label"), rmeta.get("name")].into_iter().flatten().find(|v| truthy(v)).map(crate::store::pyjson::pystr).unwrap_or_else(|| stem.clone());
        let mut entry = Map::new();
        entry.insert("id".into(), json!(stem));
        entry.insert("file".into(), json!(format!("{REFERENCES_DIR}/{name}")));
        entry.insert("label".into(), json!(label));
        entry.insert("description".into(), json!(text_or_empty(rmeta.get("description"))));
        entry.insert("default_enabled".into(), json!(rmd.get("default_enabled").is_some_and(truthy)));
        if let Some(on) = rmd.get("always_on") {
            entry.insert("always_on".into(), json!(truthy(on)));
        }
        if rmd.get("load_condition").is_some_and(truthy) {
            entry.insert("load_condition".into(), json!(text_or_empty(rmd.get("load_condition"))));
        }
        let origin = strip(&text_or_empty(rmd.get("origin"))).to_lowercase();
        if !origin.is_empty() {
            entry.insert("origin".into(), json!(origin));
        }
        subs.push(Value::Object(entry));
    }
    manifest.insert("subskills".into(), Value::Array(subs));
    manifest
}

/// `_pack_stamp`: one stat pass over SKILL.md and references/*.md.
#[allow(clippy::disallowed_methods)]
pub fn pack_stamp(root: &Path) -> String {
    let mut refs: Vec<PathBuf> = std::fs::read_dir(root.join(REFERENCES_DIR))
        .map(|it| it.flatten().map(|e| e.path()).filter(|p| is_md(p)).collect())
        .unwrap_or_default();
    refs.sort_by_key(|p| path_key(p));
    let mut parts = Vec::new();
    for file in std::iter::once(root.join(PACK_FILE)).chain(refs) {
        let Ok(meta) = std::fs::metadata(&file) else { continue };
        let ns = meta.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_nanos());
        let name = file.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        parts.push(format!("{name}:{ns}:{}", meta.len()));
    }
    parts.join("|")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_are_pythons() {
        assert_eq!(skill_version(Some(&json!(3))), json!(3));
        assert_eq!(skill_version(Some(&json!("1.2.3-beta"))), json!("1.2.3"));
        assert_eq!(skill_version(Some(&json!("7"))), json!(7));
        assert_eq!(skill_version(None), json!(0));
        assert_eq!(skill_version(Some(&json!("x"))), json!(0));
        assert!(valid_id("niagara_fx-2") && !valid_id("2x") && !valid_id("A"));
    }

    #[test]
    #[allow(clippy::disallowed_methods)]
    fn a_pass_reads_the_plugin_tree_once() {
        let dir = std::env::temp_dir().join(format!("ducky-pass-{}", std::process::id()));
        let skill = dir.join(PLUGINS_DIR).join("plug").join("skills").join("owned");
        std::fs::create_dir_all(&skill).unwrap();
        std::fs::write(dir.join(PLUGINS_DIR).join("plug").join(PLUGIN_MANIFEST), "{\"id\": \"plug\"}").unwrap();
        std::fs::write(skill.join(PACK_FILE), "---\nname: Owned\n---\nbody").unwrap();
        let off = Pass::with_bundled(&dir, &HashSet::new(), None);
        assert!(!off.owned["owned"].active && off.list_pack_ids().is_empty());
        let on = Pass::with_bundled(&dir, &HashSet::from(["plug".to_string()]), None);
        assert_eq!(on.list_pack_ids(), vec!["owned"]);
        let manifest = on.load_pack_manifest("owned").unwrap();
        assert_eq!((manifest["kind"].clone(), manifest["label"].clone(), manifest["source_plugin_id"].clone()), (json!("plugin"), json!("Owned"), json!("plug")));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
