//! Skill packs copied into an agent's skills folder (`frontend/skill_deploy.py`): one
//! `<root>/<pack>/SKILL.md` tagged `metadata.managed_by: uefn-ducky` plus its mirrored
//! `references/`, a ledger of what was deployed, and only our own folders ever pruned.
//! Blocking: call inside `spawn_blocking`, with the call's one [`Pass`].
#![allow(clippy::disallowed_methods)] // every caller runs this off the async workers

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf, MAIN_SEPARATOR};
use std::time::UNIX_EPOCH;

use serde_json::{json, Map, Value};
use sha1::{Digest, Sha1};

use crate::skills::catalog::subskills;
use crate::skills::discovery::{sorted_children, Pass, CORE_ID, PACK_FILE, REFERENCES_DIR};
use crate::skills::frontmatter::{parse, read, serialize, strip};
use crate::skills::skill_index::{pack_origin_tag, subskill_origin_tag, tag_label};
use crate::store::pyjson::{pystr, sorted, truthy};

pub const PROJECT_SKILL_FILENAME: &str = "UEFN-Ducky-SKILL.md";
pub const SKILLS_DIRNAME: &str = "skills";
pub const MANAGED_BY: &str = "uefn-ducky";
pub const DEPLOY_LEDGER: &str = ".ducky-skills.json";

type Tree = (BTreeSet<String>, BTreeMap<String, Option<Vec<u8>>>);

/// `str(value or "")`.
fn text(v: Option<&Value>) -> String {
    v.filter(|v| truthy(v)).map(pystr).unwrap_or_default()
}

/// `_pack_source_dir`: the first pack root holding a SKILL.md.
fn source_dir(pass: &Pass, pack_id: &str) -> Option<PathBuf> {
    pass.pack_roots(pack_id).into_iter().find(|r| r.join(PACK_FILE).is_file())
}

/// `_deployed_skill_md`: the pack's SKILL.md tagged as ours, with its reference index.
pub fn deployed_skill_md(pass: &Pass, pack_id: &str) -> Option<String> {
    let raw = read(&source_dir(pass, pack_id)?.join(PACK_FILE))?;
    let (mut meta, mut body) = parse(&raw);
    let manifest = pass.load_pack_manifest(pack_id).unwrap_or_default();
    // `setdefault("metadata", {})`, then edited only when it is a map.
    if let Some(md) = meta.entry("metadata").or_insert_with(|| json!({})).as_object_mut() {
        md.insert("managed_by".into(), json!(MANAGED_BY));
        let owner = text(manifest.get("source_plugin_id")).trim().to_string();
        if !owner.is_empty() {
            md.insert("source_plugin_id".into(), json!(owner));
        }
    }
    let pack_tag = pack_origin_tag(&manifest);
    let mut refs = Vec::new();
    for sub in subskills(&manifest) {
        let sid = text(sub.get("id"));
        if sid.is_empty() || sid == CORE_ID {
            continue;
        }
        let tag = tag_label(&subskill_origin_tag(sub, &pack_tag));
        let desc = [text(sub.get("description")), text(sub.get("label"))].into_iter().find(|d| !d.is_empty()).unwrap_or_else(|| sid.clone());
        refs.push(format!("- `{sid}` [{tag}] — {desc}"));
        let cond = text(sub.get("load_condition"));
        let cond = strip(&cond);
        if !cond.is_empty() {
            refs.push(format!("  Load when: {cond}"));
        }
    }
    if !refs.is_empty() {
        body = format!(
            "{}\n\nRefs: skill_read_subskill(\"{pack_id}\", \"<id>\") — never IDE-Read `~/.claude/skills` / `~/.cursor/skills` / `references/*.md`.\n{}",
            strip(&body),
            refs.join("\n")
        );
    }
    Some(serialize(&meta, &body))
}

/// `_is_managed_skill_dir`: its SKILL.md says `managed_by: uefn-ducky`.
/// ponytail: no stat cache; Python keeps one for its per-turn checks, a deploy reads each once.
pub fn is_managed(dir: &Path) -> bool {
    let Some(raw) = read(&dir.join(PACK_FILE)) else { return false };
    parse(&raw).0.get("metadata").and_then(|m| m.get("managed_by")).is_some_and(|v| v == MANAGED_BY)
}

/// `_write_if_changed`: true when the file was written.
pub fn write_if_changed(path: &Path, data: &[u8]) -> std::io::Result<bool> {
    if std::fs::read(path).is_ok_and(|have| have == data) {
        return Ok(false);
    }
    std::fs::write(path, data)?;
    Ok(true)
}

/// `_list_tree`: (dirs, files) under `root`, relative, joined with the OS separator.
fn list_tree(root: &Path) -> (BTreeSet<String>, BTreeSet<String>) {
    let (mut dirs, mut files) = (BTreeSet::new(), BTreeSet::new());
    let mut stack = vec![(root.to_path_buf(), String::new())];
    while let Some((folder, prefix)) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&folder) else { continue };
        for entry in entries.flatten() {
            let rel = format!("{prefix}{}", entry.file_name().to_string_lossy());
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                stack.push((entry.path(), format!("{rel}{MAIN_SEPARATOR}")));
                dirs.insert(rel);
            } else {
                files.insert(rel);
            }
        }
    }
    (dirs, files)
}

fn read_tree(root: &Path) -> Tree {
    let (dirs, files) = list_tree(root);
    let files = files.into_iter().map(|rel| (rel.clone(), std::fs::read(root.join(&rel)).ok())).collect();
    (dirs, files)
}

/// `_sync_references`: `dest` mirrors `src`, writing only changed files. True if anything moved.
fn sync_references(src: Option<&Tree>, dest: &Path) -> bool {
    let Some((src_dirs, src_files)) = src else {
        if dest.is_dir() {
            let _ = std::fs::remove_dir_all(dest);
            return true;
        }
        return false;
    };
    let (have_dirs, have_files) = list_tree(dest);
    if have_dirs.is_empty() && have_files.is_empty() {
        let _ = std::fs::create_dir_all(dest);
    }
    let mut touched = false;
    for rel in src_dirs.difference(&have_dirs) {
        let _ = std::fs::create_dir_all(dest.join(rel));
    }
    for (rel, data) in src_files {
        let Some(data) = data else {
            touched = true; // unreadable source file
            continue;
        };
        let target = dest.join(rel);
        if have_files.contains(rel) && std::fs::read(&target).is_ok_and(|have| &have == data) {
            continue;
        }
        if let Some(parent) = target.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::write(&target, data);
        touched = true;
    }
    let stale = have_files.iter().filter(|r| !src_files.contains_key(*r)).chain(have_dirs.iter().filter(|r| !src_dirs.contains(*r)));
    let mut stale: Vec<&String> = stale.collect();
    stale.sort_by(|a, b| b.cmp(a));
    for rel in stale {
        let child = dest.join(rel);
        let gone = if child.is_dir() { std::fs::remove_dir_all(&child) } else { std::fs::remove_file(&child) };
        // A file inside a folder already removed is gone too: Python counts its unlink error as nothing.
        touched |= gone.is_ok();
    }
    touched
}

/// `_dest_state`: `{rel: [mtime_ns, size]}` for every file and folder (`rel/`) under `dest`.
fn dest_state(dest: &Path) -> Map<String, Value> {
    let mut out = Map::new();
    let mut stack = vec![(dest.to_path_buf(), String::new())];
    while let Some((folder, prefix)) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&folder) else { continue };
        for entry in entries.flatten() {
            let rel = format!("{prefix}{}", entry.file_name().to_string_lossy());
            let Ok(kind) = entry.file_type() else { continue };
            if kind.is_dir() {
                out.insert(format!("{rel}/"), json!([0, 0]));
                stack.push((entry.path(), format!("{rel}/")));
            } else if let Ok(meta) = entry.metadata() {
                let ns = meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(0, |d| d.as_nanos() as i64);
                out.insert(rel, json!([ns, meta.len()]));
            }
        }
    }
    out
}

/// `_source_key`: sha1 of the SKILL.md text and its references tree.
fn source_key(skill_md: &str, refs: Option<&Tree>) -> String {
    let mut digest = Sha1::new();
    digest.update(skill_md.as_bytes());
    if let Some((dirs, files)) = refs {
        for rel in dirs {
            digest.update(b"d\0");
            digest.update(rel.as_bytes());
            digest.update(b"\0");
        }
        for (rel, data) in files {
            digest.update(b"f\0");
            digest.update(rel.as_bytes());
            digest.update(b"\0");
            digest.update(data.as_deref().unwrap_or(&b"\x00unreadable"[..]));
        }
    }
    digest.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

/// `_prune_pack_root`: everything but SKILL.md and references/ removed; the names gone.
fn prune_pack_root(dest: &Path) -> Vec<String> {
    let mut removed = Vec::new();
    for child in sorted_children(dest) {
        let name = child.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        if name == PACK_FILE || name == REFERENCES_DIR {
            continue;
        }
        let gone = if child.is_dir() { std::fs::remove_dir_all(&child) } else { std::fs::remove_file(&child) };
        if gone.is_ok() {
            removed.push(name);
        }
    }
    removed
}

/// `json.dumps(doc, indent=2, sort_keys=True)`: non-ASCII as `\uXXXX`.
fn ledger_text(doc: &Value) -> String {
    let pretty = serde_json::to_string_pretty(&sorted(doc)).unwrap_or_default();
    let mut out = String::with_capacity(pretty.len());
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
    out + "\n"
}

fn read_ledger(root: &Path) -> Map<String, Value> {
    read(&root.join(DEPLOY_LEDGER)).and_then(|raw| serde_json::from_str::<Value>(&raw).ok()).and_then(|v| v.as_object().cloned()).unwrap_or_default()
}

/// `deploy_skill_folders`: every pack into `skills_root/<pack_id>/`; stale folders we own
/// pruned (managed SKILL.md, or named in our ledger). The log lines.
pub fn deploy_skill_folders(pass: &Pass, skills_root: &Path) -> Vec<String> {
    let mut logs = Vec::new();
    let pack_ids = pass.list_pack_ids();
    if let Err(e) = std::fs::create_dir_all(skills_root) {
        return vec![format!("Skill deploy skipped ({}): {e}", skills_root.display())];
    }
    let ledger = read_ledger(skills_root);
    let previously: BTreeSet<String> = ledger.get("packs").and_then(Value::as_array).into_iter().flatten().map(pystr).collect();
    let old_stamps: Map<String, Value> = ledger.get("stamps").and_then(Value::as_object).map(|m| m.iter().filter(|(_, v)| v.is_object()).map(|(k, v)| (k.clone(), v.clone())).collect()).unwrap_or_default();
    let (mut stamps, mut deployed) = (Map::new(), BTreeSet::new());
    for pack_id in &pack_ids {
        let Some(skill_md) = deployed_skill_md(pass, pack_id) else { continue };
        let dest = skills_root.join(pack_id);
        let refs_src = source_dir(pass, pack_id).map(|d| d.join(REFERENCES_DIR)).filter(|r| r.is_dir());
        let refs = refs_src.as_deref().map(read_tree);
        let src_key = source_key(&skill_md, refs.as_ref());
        let state = dest_state(&dest);
        // Unchanged since our last deploy: same source, and nobody touched the folder.
        if !state.is_empty() && old_stamps.get(pack_id) == Some(&json!({"src": src_key, "dest": state})) {
            stamps.insert(pack_id.clone(), old_stamps[pack_id].clone());
            deployed.insert(pack_id.clone());
            continue;
        }
        // Ownership before our own SKILL.md lands, or the check is circular.
        let owned = !dest.exists() || previously.contains(pack_id) || is_managed(&dest);
        let wrote = std::fs::create_dir_all(&dest).and_then(|_| write_if_changed(&dest.join(PACK_FILE), skill_md.as_bytes()));
        match wrote {
            Ok(mut touched) => {
                touched |= sync_references(refs.as_ref(), &dest.join(REFERENCES_DIR));
                if owned {
                    for name in prune_pack_root(&dest) {
                        touched = true;
                        logs.push(format!("Stale skill file pruned -> {}", dest.join(name).display()));
                    }
                }
                if touched {
                    logs.push(format!("Skill folder -> {}", dest.display()));
                }
                deployed.insert(pack_id.clone());
                stamps.insert(pack_id.clone(), json!({"src": src_key, "dest": dest_state(&dest)}));
            }
            Err(e) => logs.push(format!("Skill folder failed ({}): {e}", dest.display())),
        }
    }
    for child in sorted_children(skills_root) {
        let name = child.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        if !child.is_dir() || pack_ids.contains(&name) {
            continue;
        }
        if is_managed(&child) || previously.contains(&name) {
            let _ = std::fs::remove_dir_all(&child);
            logs.push(format!("Skill folder pruned -> {}", child.display()));
        }
    }
    let mut doc = json!({"packs": deployed.iter().collect::<Vec<_>>()});
    if !stamps.is_empty() {
        doc["stamps"] = Value::Object(stamps);
    }
    let _ = write_if_changed(&skills_root.join(DEPLOY_LEDGER), ledger_text(&doc).as_bytes());
    logs
}

/// `write_skill_beside_config`: the combined skill text beside an IDE config; the path
/// when it was written.
pub fn write_beside_config(config: &Path, combined: &str) -> Option<PathBuf> {
    let dest = config.parent()?.join(PROJECT_SKILL_FILENAME);
    std::fs::create_dir_all(dest.parent()?).ok()?;
    write_if_changed(&dest, combined.as_bytes()).ok()?.then_some(dest)
}

/// `sync_skill`'s deploy half (after the seed): the combined copy beside each config, and
/// every pack into each config's sibling `skills/` folder and each gateway plugin's
/// `skills_dir` (`gateway_dirs`), on one pass.
pub fn sync_for_configs(pass: &Pass, configs: &[PathBuf], gateway_dirs: &[PathBuf], combined: &str) -> Vec<String> {
    let mut logs = Vec::new();
    let mut roots: BTreeSet<PathBuf> = gateway_dirs.iter().cloned().collect();
    for cfg in configs {
        if let Some(beside) = write_beside_config(cfg, combined) {
            logs.push(format!("Skill copy -> {}", beside.display()));
        }
        roots.extend(cfg.parent().map(|p| p.join(SKILLS_DIRNAME)));
    }
    for root in roots {
        logs.extend(deploy_skill_folders(pass, &root));
    }
    logs
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ducky-skill-deploy-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn deploys_prunes_only_ours_and_skips_an_unchanged_pack() {
        let dir = temp("deploy");
        let (appdata, root) = (dir.join("appdata"), dir.join("skills"));
        let pack = appdata.join("skill_packs").join("alpha");
        std::fs::create_dir_all(pack.join("references")).unwrap();
        std::fs::write(pack.join("SKILL.md"), "---\nname: alpha\ndescription: A\n---\n\nBody\n").unwrap();
        std::fs::write(pack.join("references").join("one.md"), "---\nlabel: One\n---\nx\n").unwrap();
        std::fs::create_dir_all(root.join("mine")).unwrap();
        std::fs::write(root.join("mine").join("SKILL.md"), "---\nname: mine\n---\nkeep\n").unwrap();
        std::fs::create_dir_all(root.join("old")).unwrap();
        std::fs::write(root.join("old").join("SKILL.md"), "---\nname: old\nmetadata:\n  managed_by: uefn-ducky\n---\n").unwrap();
        let pass = Pass::with_bundled(&appdata, &HashSet::new(), None);
        let logs = deploy_skill_folders(&pass, &root);
        assert!(logs.iter().any(|l| l.starts_with("Skill folder -> ")), "{logs:?}");
        assert!(logs.iter().any(|l| l.starts_with("Skill folder pruned -> ") && l.ends_with("old")));
        assert!(root.join("mine").is_dir() && !root.join("old").exists());
        assert!(is_managed(&root.join("alpha")));
        assert_eq!(std::fs::read(root.join("alpha").join("references").join("one.md")).unwrap(), b"---\nlabel: One\n---\nx\n");
        let ledger = read_ledger(&root);
        assert_eq!(ledger["packs"], json!(["alpha"]));
        assert!(deploy_skill_folders(&pass, &root).is_empty());
        std::fs::write(root.join("alpha").join("stray.txt"), "x").unwrap();
        let again = deploy_skill_folders(&pass, &root);
        assert!(again.iter().any(|l| l.starts_with("Stale skill file pruned -> ")), "{again:?}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn ledger_text_matches_python_indent_two() {
        assert_eq!(ledger_text(&json!({"packs": ["a"], "stamps": {}})), "{\n  \"packs\": [\n    \"a\"\n  ],\n  \"stamps\": {}\n}\n");
        assert_eq!(ledger_text(&json!({"packs": ["é"]})), "{\n  \"packs\": [\n    \"\\u00e9\"\n  ]\n}\n");
    }
}
