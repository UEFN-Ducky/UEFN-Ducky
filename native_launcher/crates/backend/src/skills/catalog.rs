//! What the Skills screen reads (`manifest.list_skill_packs`, `read_subskill_body`,
//! `authoring.get_skill_pack_files` / `get_skill_pack_graph`), all through one [`Pass`].
//! Blocking: call these inside `spawn_blocking`.

use serde_json::{json, Map, Value};

use super::discovery::{normalize_id, skill_version, Pass, PACK_FILE, REFERENCES_DIR};
use super::frontmatter::{parse, read};
use crate::store::pyjson::{pystr, truthy};

type Fields = Map<String, Value>;

/// `str(value or "")`.
fn text(v: Option<&Value>) -> String {
    v.filter(|v| truthy(v)).map(pystr).unwrap_or_default()
}

/// `str(value or "") or None`.
fn text_or_null(v: Option<&Value>) -> Value {
    Some(text(v)).filter(|t| !t.is_empty()).map_or(Value::Null, Value::from)
}

fn flag(v: Option<&Value>) -> bool {
    v.is_some_and(truthy)
}

/// `list_subskills`: the manifest's sub-skills that have an id.
pub fn subskills(manifest: &Fields) -> Vec<&Fields> {
    manifest.get("subskills").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_object).filter(|s| s.get("id").is_some_and(truthy)).collect()
}

fn sub_file(sub: &Fields) -> String {
    let id = sub.get("id").map(pystr).unwrap_or_default();
    Some(text(sub.get("file"))).filter(|f| !f.is_empty()).unwrap_or_else(|| format!("{id}.md"))
}

fn rel_path(file: &str) -> String {
    let file = file.replace('\\', "/");
    if file == PACK_FILE || file.contains('/') { file } else { format!("{REFERENCES_DIR}/{file}") }
}

/// `read_subskill_body`: the sub-skill's markdown without its frontmatter.
pub fn read_subskill_body(pass: &Pass, pack_id: &str, subskill_id: &str) -> Option<String> {
    let manifest = pass.load_pack_manifest(pack_id)?;
    let sub = subskills(&manifest).into_iter().find(|s| s.get("id").map(pystr).as_deref() == Some(subskill_id))?;
    let rel = rel_path(&sub_file(sub));
    let owner = Some(text(manifest.get("id"))).filter(|id| !id.is_empty()).unwrap_or_else(|| pack_id.to_string());
    pass.pack_roots(&owner).iter().find_map(|root| read(&root.join(&rel))).map(|raw| parse(&raw).1)
}

fn pack_path(pass: &Pass, pack_id: &str) -> String {
    pass.packs_dir().join(pack_id).display().to_string()
}

/// `list_skill_packs`: every pack with its sub-skill index (bodies with `include_text`).
pub fn list_skill_packs(pass: &Pass, include_text: bool) -> Vec<Value> {
    const KEPT: [&str; 10] = ["license", "author", "copyright", "homepage", "contact", "allow_redistribute", "source_plugin_id", "source", "store_slug", "origin"];
    let mut out = Vec::new();
    for pack_id in pass.list_pack_ids() {
        let Some(manifest) = pass.load_pack_manifest(&pack_id) else { continue };
        let mut entry = json!({
            "id": pack_id,
            "label": Some(text(manifest.get("label"))).filter(|l| !l.is_empty()).unwrap_or_else(|| pack_id.clone()),
            "description": text(manifest.get("description")),
            "kind": Some(text(manifest.get("kind"))).filter(|k| !k.is_empty()).unwrap_or_else(|| "custom".into()),
            "version": skill_version(manifest.get("version")),
            "path": pack_path(pass, &pack_id),
        });
        for key in KEPT {
            if let Some(v) = manifest.get(key) {
                entry[key] = v.clone();
            }
        }
        let mut subs = Vec::new();
        for sub in subskills(&manifest) {
            let sid = sub.get("id").map(pystr).unwrap_or_default();
            let mut item = json!({
                "id": sid,
                "label": Some(text(sub.get("label"))).filter(|l| !l.is_empty()).unwrap_or_else(|| sid.clone()),
                "description": text(sub.get("description")),
                "default_enabled": flag(sub.get("default_enabled")),
                "always_on": flag(sub.get("always_on")),
                "parent_id": sub.get("parent_id").filter(|p| !p.is_null() && p.as_str() != Some("")).map_or(Value::Null, |p| pystr(p).into()),
                "load_condition": text_or_null(sub.get("load_condition")),
                "file": sub_file(sub),
            });
            if sub.get("origin").is_some_and(truthy) {
                item["origin"] = pystr(&sub["origin"]).into();
            }
            if include_text {
                item["text"] = read_subskill_body(pass, &pack_id, &sid).unwrap_or_default().into();
            }
            subs.push(item);
        }
        entry["subskills"] = subs.into();
        out.push(entry);
    }
    out
}

/// `get_skill_pack_files`: one pack's sub-skills with their bodies.
pub fn get_skill_pack_files(pass: &Pass, pack_id: &str) -> Result<Fields, String> {
    let pid = normalize_id(pack_id).ok_or("Pack id must be lowercase letters, numbers, _ or -")?;
    let manifest = pass.load_pack_manifest(&pid).ok_or_else(|| format!("Pack not found: {pid}"))?;
    let files: Vec<Value> = subskills(&manifest)
        .into_iter()
        .map(|sub| {
            let sid = sub.get("id").map(pystr).unwrap_or_default();
            json!({
                "id": sid,
                "file": sub_file(sub),
                "label": Some(text(sub.get("label"))).filter(|l| !l.is_empty()).unwrap_or_else(|| sid.clone()),
                "description": text(sub.get("description")),
                "default_enabled": flag(sub.get("default_enabled")),
                "always_on": flag(sub.get("always_on")),
                "load_condition": text_or_null(sub.get("load_condition")),
                "text": read_subskill_body(pass, &pid, &sid).unwrap_or_default(),
            })
        })
        .collect();
    let info = json!({
        "pack_id": pid,
        "label": Some(text(manifest.get("label"))).filter(|l| !l.is_empty()).unwrap_or_else(|| pid.clone()),
        "description": text(manifest.get("description")),
        "kind": Some(text(manifest.get("kind"))).filter(|k| !k.is_empty()).unwrap_or_else(|| "custom".into()),
        "version": skill_version(manifest.get("version")),
        "path": pack_path(pass, &pid),
        "files": files,
    });
    Ok(info.as_object().cloned().unwrap_or_default())
}

/// `get_skill_pack_graph`: the old shape, the files again as flat nodes.
pub fn get_skill_pack_graph(pass: &Pass, pack_id: &str) -> Result<Fields, String> {
    let mut info = get_skill_pack_files(pass, pack_id)?;
    let nodes: Vec<Value> = info["files"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|f| {
            let mut node = f.clone();
            for (k, v) in [("parent_id", Value::Null), ("type", "skill".into()), ("x", 0.0.into()), ("y", 0.0.into())] {
                node[k] = v;
            }
            node
        })
        .collect();
    info.insert("layout".into(), json!({}));
    info.insert("nodes".into(), nodes.into());
    Ok(info)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sub_paths() {
        assert_eq!(rel_path("a.md"), "references/a.md");
        assert_eq!(rel_path("SKILL.md"), "SKILL.md");
        assert_eq!(rel_path("x\\b.md"), "x/b.md");
    }
}
