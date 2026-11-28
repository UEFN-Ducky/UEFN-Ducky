//! The shipped packs copied into AppData, merging updates without losing the person's
//! own files (`backend/skills/seeding.py`). Every function takes the call's one [`Pass`]:
//! seeding never walks the plugin tree again. Blocking: call inside `spawn_blocking`.
#![allow(clippy::disallowed_methods)] // the whole module runs inside spawn_blocking

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use super::discovery::{is_md, skill_version, sorted_children, version_key, Pass, PACK_FILE, REFERENCES_DIR};
use super::frontmatter::{is_user_origin_file, license_text, meta_map, origin_of, parse, read, stamp_ref_origin, write_text, ORIGIN_SHIPPED};

pub const LICENSE_FILE: &str = "LICENSE.txt";
pub const SEED_MARKER_FILE: &str = ".seed_app_version";
/// Packs that now ship inside a desktop plugin: a left-over AppData copy would block
/// that plugin's Store install.
const MOVED_TO_PLUGIN_SKILLS: [&str; 11] = ["animation", "datatables", "islandsettings", "leveldesign", "materials", "modeling", "scenegraph", "tester", "uefn", "verse", "vfx"];

fn name(path: &Path) -> String {
    path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default()
}

/// `shutil.copytree(src, dest, dirs_exist_ok=True)`.
pub fn copy_dir(src: &Path, dest: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dest)?;
    for entry in std::fs::read_dir(src)?.flatten() {
        let (from, to) = (entry.path(), dest.join(entry.file_name()));
        if from.is_dir() {
            copy_dir(&from, &to)?;
        } else {
            std::fs::copy(&from, &to)?;
        }
    }
    Ok(())
}

/// `_copy_pack_tree`: a full replace (reset or first install).
pub fn copy_pack_tree(src: &Path, dest: &Path) -> std::io::Result<()> {
    if dest.exists() {
        std::fs::remove_dir_all(dest)?;
    }
    copy_dir(src, dest)
}

fn md_files(dir: &Path) -> Vec<PathBuf> {
    sorted_children(dir).into_iter().filter(|p| is_md(p)).collect()
}

/// `_merge_pack_tree`: SKILL.md and the shipped refs updated; a ref stamped `user` is
/// never touched, and a ref is pruned only when this same source (`ref_origin`) put it there.
pub fn merge_pack_tree(src: &Path, dest: &Path, ref_origin: &str) -> std::io::Result<()> {
    std::fs::create_dir_all(dest)?;
    if src.join(PACK_FILE).is_file() {
        std::fs::copy(src.join(PACK_FILE), dest.join(PACK_FILE))?;
    }
    if src.join(LICENSE_FILE).is_file() {
        let _ = std::fs::copy(src.join(LICENSE_FILE), dest.join(LICENSE_FILE));
    }
    let (refs_src, refs_dest) = (src.join(REFERENCES_DIR), dest.join(REFERENCES_DIR));
    std::fs::create_dir_all(&refs_dest)?;
    if !refs_src.is_dir() {
        return Ok(());
    }
    let mut shipped = HashSet::new();
    for md in md_files(&refs_src) {
        let out = refs_dest.join(name(&md));
        shipped.insert(name(&md));
        if out.is_file() && is_user_origin_file(&out) {
            continue;
        }
        write_text(&out, &stamp_ref_origin(&read(&md).unwrap_or_default(), ref_origin))?;
    }
    for old in md_files(&refs_dest) {
        if !shipped.contains(&name(&old)) && origin_of(&parse(&read(&old).unwrap_or_default()).0) == ref_origin {
            let _ = std::fs::remove_file(&old);
        }
    }
    Ok(())
}

/// `_pack_version`: SKILL.md's `metadata.version`, 0 without the file.
pub fn pack_version(root: &Path) -> Value {
    match read(&root.join(PACK_FILE)) {
        Some(raw) => skill_version(meta_map(&parse(&raw).0).get("version")),
        None => json!(0),
    }
}

fn shown(v: &Value) -> String {
    v.as_str().map_or_else(|| v.to_string(), String::from)
}

/// `_write_pack_license_file`: LICENSE.txt beside an AppData pack's SKILL.md, written
/// only when its text changed.
pub fn write_pack_license_file(pass: &Pass, pack_id: &str) {
    let dest = pass.packs_dir().join(pack_id);
    if !dest.join(PACK_FILE).is_file() {
        return;
    }
    let mut manifest = pass.load_pack_manifest(pack_id).unwrap_or_else(|| json!({"id": pack_id, "label": pack_id}).as_object().cloned().unwrap_or_default());
    manifest.insert("id".into(), json!(pack_id));
    let text = license_text(&manifest);
    let path = dest.join(LICENSE_FILE);
    if path.is_file() && read(&path).as_deref() == Some(text.as_str()) {
        return;
    }
    let _ = write_text(&path, &text);
}

/// `seed_skill_packs`: every shipped pack into AppData; the log lines, and whether a pack
/// changed (the search index then wants a refresh).
/// `app_version` is the running build's: a new build refreshes every shipped pack once.
pub fn seed_skill_packs(pass: &Pass, mut force: bool, app_version: &str) -> (Vec<String>, bool) {
    let mut logs = Vec::new();
    let dest_root = pass.packs_dir();
    let _ = std::fs::create_dir_all(&dest_root);
    let marker = dest_root.join(SEED_MARKER_FILE);
    let last = read(&marker).unwrap_or_default();
    let version_changed = !app_version.is_empty() && app_version != super::frontmatter::strip(&last);
    if version_changed && !force {
        force = true;
        logs.push(format!("App version {app_version} changed since last seed — refreshing shipped packs"));
    }
    let Some(bundled) = pass.bundled.clone().filter(|b| b.is_dir()) else {
        logs.push("Bundled skill_packs/ not found".into());
        return (logs, false);
    };
    let mut bundled_ids = HashSet::new();
    for src_pack in sorted_children(&bundled).into_iter().filter(|p| p.is_dir() && p.join(PACK_FILE).is_file()) {
        let pack_id = name(&src_pack);
        bundled_ids.insert(pack_id.clone());
        let dest_pack = dest_root.join(&pack_id);
        let bundled_ver = pack_version(&src_pack);
        let dest_ver = if dest_pack.is_dir() { pack_version(&dest_pack) } else { json!(0) };
        let (have, ship) = (version_key(&dest_ver), version_key(&bundled_ver));
        if dest_pack.is_dir() && have > ship {
            logs.push(format!("Skill pack {pack_id} v{} kept (newer than bundled v{})", shown(&dest_ver), shown(&bundled_ver)));
            write_pack_license_file(pass, &pack_id);
            continue;
        }
        if dest_pack.is_dir() && !force && have >= ship {
            write_pack_license_file(pass, &pack_id);
            continue;
        }
        let where_ = dest_pack.display();
        if dest_pack.is_dir() && dest_pack.join(PACK_FILE).is_file() {
            let _ = merge_pack_tree(&src_pack, &dest_pack, ORIGIN_SHIPPED);
            logs.push(format!("Skill pack {pack_id} v{} merged -> {where_}", shown(&bundled_ver)));
        } else {
            let _ = copy_pack_tree(&src_pack, &dest_pack);
            // Shipped refs are stamped, so later merges can tell them from the person's own.
            for md in md_files(&dest_pack.join(REFERENCES_DIR)) {
                if !is_user_origin_file(&md) {
                    let _ = write_text(&md, &stamp_ref_origin(&read(&md).unwrap_or_default(), ORIGIN_SHIPPED));
                }
            }
            logs.push(format!("Skill pack {pack_id} v{} seeded -> {where_}", shown(&bundled_ver)));
        }
        write_pack_license_file(pass, &pack_id);
    }
    for pack_id in MOVED_TO_PLUGIN_SKILLS {
        let dest_pack = dest_root.join(pack_id);
        if !bundled_ids.contains(pack_id) && dest_pack.is_dir() {
            let _ = std::fs::remove_dir_all(&dest_pack);
            logs.push(format!("Removed skill pack {pack_id} (now ships in a desktop plugin)"));
        }
    }
    if version_changed {
        let _ = std::fs::write(&marker, app_version);
    }
    let changed = logs.iter().any(|l| l.contains("seeded ->") || l.contains("merged ->") || l.starts_with("Removed skill pack"));
    (logs, changed)
}

/// `_materialize_pack_to_appdata`: a shipped pack copied into AppData when missing, so
/// edits can stay.
pub fn materialize(pass: &Pass, pack_id: &str) -> Option<PathBuf> {
    let dest = pass.packs_dir().join(pack_id);
    if dest.join(PACK_FILE).is_file() {
        write_pack_license_file(pass, pack_id);
        return Some(dest);
    }
    let src = pass.bundled.as_ref()?.join(pack_id);
    if !src.join(PACK_FILE).is_file() {
        return None;
    }
    let _ = std::fs::create_dir_all(pass.packs_dir());
    copy_pack_tree(&src, &dest).ok()?;
    write_pack_license_file(pass, pack_id);
    Some(dest)
}
