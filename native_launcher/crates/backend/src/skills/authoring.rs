//! Create, edit and delete skill packs and their sub-skills: the Skills studio
//! (`backend/skills/authoring.py`). Errors are Python's exception texts. Blocking: call
//! inside `spawn_blocking`, with the call's one [`Pass`].
#![allow(clippy::disallowed_methods)] // the whole module runs inside spawn_blocking

use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};

use super::discovery::{next_version, normalize_id, Pass, CORE_ID, DEFAULT_COMMERCIAL_LICENSE, PACK_FILE, REFERENCES_DIR};
use super::frontmatter::{metadata_mut, parse, read, serialize, strip, write_text, ORIGIN_USER};
use super::seeding::{copy_pack_tree, materialize, write_pack_license_file};
use crate::store::pyjson::{repr, truthy};

type Fields = Map<String, Value>;

pub fn pack_id(raw: &str) -> Result<String, String> {
    normalize_id(raw).ok_or_else(|| "Pack id must be lowercase letters, numbers, _ or -".into())
}

pub fn subskill_id(raw: &str) -> Result<String, String> {
    normalize_id(raw).ok_or_else(|| "Subskill id must be lowercase letters, numbers, _ or -".into())
}

fn io(e: std::io::Error) -> String {
    e.to_string()
}

fn quoted(text: &str) -> String {
    repr(&Value::from(text))
}

/// `str.title()` for an id's words.
pub(crate) fn title(text: &str) -> String {
    let mut out = String::new();
    let mut start = true;
    for c in text.chars() {
        if c.is_alphabetic() {
            if start { out.extend(c.to_uppercase()) } else { out.extend(c.to_lowercase()) }
            start = false;
        } else {
            out.push(c);
            start = true;
        }
    }
    out
}

/// `_appdata_pack_file`: the pack's AppData SKILL.md, copied out of the shipped packs first.
fn pack_file(pass: &Pass, pid: &str) -> Result<PathBuf, String> {
    materialize(pass, pid);
    let path = pass.packs_dir().join(pid).join(PACK_FILE);
    if path.is_file() { Ok(path) } else { Err(format!("Pack not found: {pid}")) }
}

fn rewrite(path: &Path, edit: impl FnOnce(&mut Fields)) -> Result<(), String> {
    let (mut meta, body) = parse(&read(path).unwrap_or_default());
    edit(&mut meta);
    write_text(path, &serialize(&meta, &body)).map_err(io)
}

/// `_bump_pack_version`.
fn bump(pass: &Pass, pid: &str) -> Result<PathBuf, String> {
    let path = pack_file(pass, pid)?;
    rewrite(&path, |meta| {
        let md = metadata_mut(meta);
        let next = next_version(md.get("version"));
        md.insert("version".into(), next);
    })?;
    Ok(path)
}

pub fn create_skill_pack(pass: &Pass, raw_id: &str, label: &str, description: &str) -> Result<PathBuf, String> {
    let pid = pack_id(raw_id)?;
    let dest = pass.packs_dir().join(&pid);
    if dest.exists() {
        return Err(format!("Pack already exists: {pid}"));
    }
    let label = Some(strip(label).to_string()).filter(|l| !l.is_empty()).unwrap_or_else(|| title(&pid.replace('_', " ")));
    let description = Some(strip(description).to_string()).filter(|d| !d.is_empty()).unwrap_or_else(|| label.clone());
    let meta = json!({
        "name": pid, "description": description, "license": DEFAULT_COMMERCIAL_LICENSE,
        "metadata": {"label": label, "version": 1, "allow_redistribute": false, "origin": ORIGIN_USER},
    });
    std::fs::create_dir_all(dest.join(REFERENCES_DIR)).map_err(io)?;
    let body = format!("# {label}\n\nAdd operator guidance for the agent here.\n");
    write_text(&dest.join(PACK_FILE), &serialize(meta.as_object().expect("object"), &body)).map_err(io)?;
    Ok(dest)
}

pub fn delete_skill_pack(pass: &Pass, raw_id: &str) -> Result<bool, String> {
    let pid = pack_id(raw_id)?;
    if pass.is_bundled(&pid) {
        return Err("Cannot delete bundled pack — use reset_skill_pack".into());
    }
    if let Some(owner) = pass.plugin_owner(&pid) {
        return Err(format!("Cannot delete plugin-owned skill {} — uninstall plugin {} instead", quoted(&pid), quoted(&owner)));
    }
    let dest = pass.packs_dir().join(&pid);
    if !dest.is_dir() {
        return Ok(false);
    }
    std::fs::remove_dir_all(&dest).map_err(io)?;
    Ok(true)
}

/// `reset_skill_pack`: the shipped copy back over the AppData one; None without shipped packs.
pub fn reset_skill_pack(pass: &Pass, raw_id: &str) -> Result<Option<PathBuf>, String> {
    let pid = pack_id(raw_id)?;
    let Some(bundled) = pass.bundled.as_ref() else { return Ok(None) };
    let src = bundled.join(&pid);
    if !src.join(PACK_FILE).is_file() {
        return Err(format!("No bundled pack: {pid}"));
    }
    let dest = pass.packs_dir().join(&pid);
    copy_pack_tree(&src, &dest).map_err(io)?;
    Ok(Some(dest))
}

fn reference_path(pass: &Pass, pid: &str, sid: &str) -> PathBuf {
    pass.packs_dir().join(pid).join(REFERENCES_DIR).join(format!("{sid}.md"))
}

pub fn create_subskill(pass: &Pass, raw_pack: &str, raw_sub: &str, label: &str, description: &str, load_condition: &str) -> Result<PathBuf, String> {
    let pid = pack_id(raw_pack)?;
    let sid = subskill_id(raw_sub)?;
    pack_file(pass, &pid)?;
    let dest = reference_path(pass, &pid, &sid);
    if sid == CORE_ID || dest.is_file() {
        return Err(format!("Subskill already exists: {sid}"));
    }
    let label = Some(strip(label).to_string()).filter(|l| !l.is_empty()).unwrap_or_else(|| title(&sid.replace('_', " ")));
    let description = Some(strip(description).to_string()).filter(|d| !d.is_empty()).unwrap_or_else(|| label.clone());
    let mut meta = json!({"description": description, "metadata": {"label": label, "default_enabled": false, "origin": ORIGIN_USER}});
    if !strip(load_condition).is_empty() {
        meta["metadata"]["load_condition"] = strip(load_condition).into();
    }
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent).map_err(io)?;
    }
    write_text(&dest, &serialize(meta.as_object().expect("object"), &format!("# {label}\n"))).map_err(io)?;
    bump(pass, &pid)?;
    Ok(dest)
}

pub fn delete_subskill(pass: &Pass, raw_pack: &str, raw_sub: &str) -> Result<bool, String> {
    let pid = pack_id(raw_pack)?;
    let sid = subskill_id(raw_sub)?;
    if sid == CORE_ID {
        return Err("Cannot delete SKILL.md — delete or reset the pack instead".into());
    }
    pack_file(pass, &pid)?;
    let path = reference_path(pass, &pid, &sid);
    if !path.is_file() {
        return Ok(false);
    }
    std::fs::remove_file(&path).map_err(io)?;
    bump(pass, &pid)?;
    Ok(true)
}

/// The file a sub-skill id names: SKILL.md for `core`, else its reference.
fn node_file(pass: &Pass, pid: &str, sid: &str) -> Result<PathBuf, String> {
    let core = pack_file(pass, pid)?;
    if sid == CORE_ID {
        return Ok(core);
    }
    let path = reference_path(pass, pid, sid);
    if path.is_file() { Ok(path) } else { Err(format!("Subskill not found: {sid}")) }
}

/// `save_subskill`: a file's markdown replaced, its frontmatter kept.
pub fn save_subskill(pass: &Pass, raw_pack: &str, raw_sub: &str, text: &str) -> Result<PathBuf, String> {
    let pid = pack_id(raw_pack)?;
    let sid = subskill_id(raw_sub)?;
    let path = node_file(pass, &pid, &sid)?;
    let (meta, _) = parse(&read(&path).unwrap_or_default());
    let out = if !meta.is_empty() {
        serialize(&meta, text)
    } else if text.ends_with('\n') {
        text.to_string()
    } else {
        format!("{}\n", text.trim_end_matches(super::frontmatter::is_space))
    };
    write_text(&path, &out).map_err(io)?;
    Ok(path)
}

/// `save_skill_node`: a file's label, description and switches patched.
pub fn save_skill_node(pass: &Pass, raw_pack: &str, raw_node: &str, patch: &Fields) -> Result<PathBuf, String> {
    let pid = pack_id(raw_pack)?;
    let sid = subskill_id(raw_node)?;
    let path = node_file(pass, &pid, &sid)?;
    rewrite(&path, |meta| {
        if let Some(Value::String(d)) = patch.get("description") {
            meta.insert("description".into(), json!(d));
        }
        let md = metadata_mut(meta);
        if let Some(Value::String(l)) = patch.get("label") {
            md.insert("label".into(), json!(l));
        }
        if sid != CORE_ID {
            if let Some(on) = patch.get("default_enabled") {
                md.insert("default_enabled".into(), json!(truthy(on)));
            }
            match patch.get("load_condition") {
                Some(Value::Null) => drop(md.shift_remove("load_condition")),
                Some(Value::String(c)) if c.is_empty() => drop(md.shift_remove("load_condition")),
                Some(Value::String(c)) => drop(md.insert("load_condition".into(), json!(strip(c)))),
                _ => {}
            }
        }
    })?;
    bump(pass, &pid)
}

/// `save_pack_manifest`: the pack's label, description and publishing fields patched.
pub fn save_pack_manifest(pass: &Pass, raw_pack: &str, patch: &Fields) -> Result<PathBuf, String> {
    let pid = pack_id(raw_pack)?;
    if let Some(owner) = pass.plugin_owner(&pid) {
        return Err(format!("Cannot edit plugin-owned skill {} — owned by plugin {}", quoted(&pid), quoted(&owner)));
    }
    let path = pack_file(pass, &pid)?;
    let blank = |v: &Value| v.is_null() || v.as_str().is_some_and(|s| strip(s).is_empty());
    rewrite(&path, |meta| {
        if let Some(Value::String(d)) = patch.get("description") {
            meta.insert("description".into(), json!(d));
        }
        match patch.get("license") {
            Some(lic) if blank(lic) => drop(meta.shift_remove("license")),
            Some(Value::String(lic)) => drop(meta.insert("license".into(), json!(strip(lic)))),
            _ => {}
        }
        let md = metadata_mut(meta);
        if let Some(Value::String(l)) = patch.get("label") {
            md.insert("label".into(), json!(l));
        }
        for key in ["author", "copyright", "homepage", "contact"] {
            match patch.get(key) {
                Some(v) if blank(v) => drop(md.shift_remove(key)),
                Some(Value::String(v)) => drop(md.insert(key.into(), json!(strip(v)))),
                _ => {}
            }
        }
        if let Some(allow) = patch.get("allow_redistribute") {
            md.insert("allow_redistribute".into(), json!(truthy(allow)));
        }
    })?;
    let bumped = bump(pass, &pid)?;
    write_pack_license_file(pass, &pid);
    Ok(bumped)
}

/// `save_skill_layout`: a no-op kept for old callers (the graph editor is gone).
pub fn save_skill_layout(pass: &Pass, raw_pack: &str) -> Result<PathBuf, String> {
    pack_file(pass, &pack_id(raw_pack)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn titles_like_python() {
        assert_eq!(title("my pack 2x"), "My Pack 2X");
        assert_eq!(title("niagara_fx".replace('_', " ").as_str()), "Niagara Fx");
    }
}
