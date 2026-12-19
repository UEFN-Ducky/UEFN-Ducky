//! A skill pack as a `.ducky-skill-pack` zip, out and back in (`backend/skills/archive.py`).
//! Archives are made and read in memory (Python goes through a temp file). Blocking:
//! call inside `spawn_blocking`, with the call's one [`Pass`].
#![allow(clippy::disallowed_methods)] // the whole module runs inside spawn_blocking

use std::io::{Cursor, Read, Write};

use serde_json::{json, Map, Value};
use zip::write::SimpleFileOptions;

use super::authoring::pack_id;
use super::discovery::{skill_version, version_key, Pass, PACK_FILE, REFERENCES_DIR};
use super::frontmatter::{is_user_origin_file, license_text, meta_map, metadata_mut, parse, serialize, stamp_ref_origin, strip, text_or_empty, write_text, ORIGIN_STORE};
use super::seeding::{materialize, LICENSE_FILE};
use crate::store::pyjson::{pystr, repr, truthy};

pub const EXPORT_FORMAT: &str = "ducky-skill-pack";
pub const EXPORT_FORMAT_VERSION: i64 = 3;
pub const EXPORT_META_FILE: &str = "export.json";
const SOURCE_STORE: &str = "store";
const SOURCE_IMPORT: &str = "import";

type Fields = Map<String, Value>;

fn io(e: impl std::fmt::Display) -> String {
    e.to_string()
}

/// What an archive holds: its pack id, label, files and `export.json`.
pub struct Contents {
    pub pack_id: String,
    pub label: String,
    pub files: Vec<String>,
    pub export_meta: Option<Fields>,
    names: Vec<String>,
    zip: zip::ZipArchive<Cursor<Vec<u8>>>,
}

impl Contents {
    fn bytes(&mut self, name: &str) -> Result<Vec<u8>, String> {
        let mut out = Vec::new();
        self.zip.by_name(name).map_err(io)?.read_to_end(&mut out).map_err(io)?;
        Ok(out)
    }
}

/// A member as `bytes.decode("utf-8")`: newlines as stored.
fn text(raw: Vec<u8>) -> Result<String, String> {
    String::from_utf8(raw).map_err(|_| "'utf-8' codec can't decode the archive member".to_string())
}

/// A `references/` entry's file name: the last part whichever slash it uses, a `.md` that is
/// never `..`, a drive (`C:x.md`) or a stream (`x.md:y`). None: the entry is not taken, so a
/// pack never writes outside its own references folder (`references/..\..\CLAUDE.md`).
fn ref_name(entry: &str) -> Option<String> {
    let base = entry.rsplit(['/', '\\']).next()?.trim();
    let plain = base.len() > 3 && base.ends_with(".md") && !base.contains(':') && !base.starts_with("..");
    plain.then(|| base.to_string())
}

/// `validate_skill_pack_archive`. `stem` names the pack when nothing inside does.
pub fn validate(data: Vec<u8>, stem: &str) -> Result<Contents, String> {
    let mut zip = zip::ZipArchive::new(Cursor::new(data)).map_err(|_| "File is not a zip file".to_string())?;
    let names: Vec<String> = (0..zip.len()).filter_map(|i| zip.by_index(i).ok().and_then(|f| f.name().ok().map(|n| n.to_string()))).collect();
    let mut contents = Contents { pack_id: String::new(), label: String::new(), files: Vec::new(), export_meta: None, names, zip };
    if contents.names.iter().any(|n| n == EXPORT_META_FILE) {
        let raw = contents.bytes(EXPORT_META_FILE)?;
        contents.export_meta = serde_json::from_slice::<Value>(&raw).ok().and_then(|v| v.as_object().cloned());
    }
    if !contents.names.iter().any(|n| n == PACK_FILE) {
        return Err("Invalid archive: missing SKILL.md".into());
    }
    let (meta, _) = parse(&text(contents.bytes(PACK_FILE)?)?);
    let md = meta_map(&meta);
    let from_export = contents.export_meta.as_ref().map(|m| text_or_empty(m.get("pack_id"))).unwrap_or_default();
    contents.pack_id = [from_export, text_or_empty(meta.get("name")), stem.to_string()].into_iter().find(|s| !s.is_empty()).unwrap_or_default();
    contents.label = [text_or_empty(md.get("label")), text_or_empty(meta.get("name")), contents.pack_id.clone()].into_iter().find(|s| !s.is_empty()).unwrap_or_default();
    let refs = format!("{REFERENCES_DIR}/");
    contents.files = contents.names.iter().filter(|n| n.as_str() == PACK_FILE || (n.starts_with(&refs) && ref_name(n).is_some())).cloned().collect();
    Ok(contents)
}

/// `export_skill_pack_bytes`: the pack zipped, as `{pack_id, filename, data_base64}`.
/// `exported_at` is `%Y-%m-%dT%H:%M:%SZ` now.
pub fn export_pack(pass: &Pass, raw_id: &str, exported_at: &str) -> Result<Value, String> {
    use base64::Engine;
    let pid = pack_id(raw_id)?;
    if let Some(owner) = pass.plugin_owner(&pid) {
        return Err(format!("Cannot export plugin-owned skill {} — owned by plugin {}", repr(&json!(pid)), repr(&json!(owner))));
    }
    materialize(pass, &pid);
    let src = pass.packs_dir().join(&pid);
    if !src.join(PACK_FILE).is_file() {
        return Err(format!("Pack not found: {pid}"));
    }
    let manifest = pass.load_pack_manifest(&pid).unwrap_or_default();
    let get = |key: &str| text_or_empty(manifest.get(key));
    let label = Some(get("label")).filter(|l| !l.is_empty()).unwrap_or_else(|| pid.clone());
    let export_meta = json!({
        "format": EXPORT_FORMAT, "format_version": EXPORT_FORMAT_VERSION, "exported_at": exported_at,
        "pack_id": pid, "label": label, "description": get("description"), "version": skill_version(manifest.get("version")),
        "license": get("license"), "author": get("author"), "copyright": get("copyright"), "homepage": get("homepage"),
        "contact": get("contact"), "allow_redistribute": manifest.get("allow_redistribute").is_some_and(truthy),
    });
    let mut with_id = manifest.clone();
    with_id.insert("id".into(), json!(pid));
    let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
    let deflated = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
    let mut put = |name: &str, bytes: &[u8]| -> Result<(), String> {
        zip.start_file(name, deflated).map_err(io)?;
        zip.write_all(bytes).map_err(io)
    };
    put(EXPORT_META_FILE, format!("{}\n", serde_json::to_string_pretty(&export_meta).map_err(io)?).as_bytes())?;
    put(LICENSE_FILE, license_text(&with_id).as_bytes())?;
    put(PACK_FILE, &std::fs::read(src.join(PACK_FILE)).map_err(io)?)?;
    for md in super::discovery::sorted_children(&src.join(REFERENCES_DIR)).into_iter().filter(|p| super::discovery::is_md(p)) {
        let name = md.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        put(&format!("{REFERENCES_DIR}/{name}"), &std::fs::read(&md).map_err(io)?)?;
    }
    // Store catalog icons: the Store plugin takes these out of the zip.
    for rel in ["icon.png", "icon.svg", "assets/icon.png", "assets/icon.svg"] {
        if src.join(rel).is_file() {
            put(rel, &std::fs::read(src.join(rel)).map_err(io)?)?;
        }
    }
    let data = zip.finish().map_err(io)?.into_inner();
    Ok(json!({"pack_id": pid, "filename": format!("{pid}.ducky-skill-pack"), "data_base64": base64::engine::general_purpose::STANDARD.encode(data)}))
}

/// `_apply_export_meta_commercial`: missing publishing fields filled from `export.json`.
fn apply_export_meta(meta: &mut Fields, export: Option<&Fields>) {
    let Some(export) = export.filter(|e| !e.is_empty()) else { return };
    let license_missing = !meta.get("license").is_some_and(truthy);
    if license_missing && export.get("license").is_some_and(truthy) {
        meta.insert("license".into(), json!(pystr(&export["license"])));
    }
    let md = metadata_mut(meta);
    for key in ["author", "copyright", "homepage", "contact"] {
        if !md.get(key).is_some_and(truthy) && export.get(key).is_some_and(truthy) {
            md.insert(key.into(), json!(pystr(&export[key])));
        }
    }
    if !md.contains_key("allow_redistribute") {
        if let Some(allow) = export.get("allow_redistribute") {
            md.insert("allow_redistribute".into(), json!(truthy(allow)));
        }
    }
    let export_ver = skill_version(export.get("version"));
    if version_key(&export_ver) > version_key(&skill_version(md.get("version"))) {
        md.insert("version".into(), export_ver);
    }
}

/// How an archive is brought in (`import_skill_pack_from_zip`'s keywords).
#[derive(Default)]
pub struct Import {
    pub pack_id: String,
    pub replace: bool,
    pub source: String,
    pub store_slug: String,
    pub store_version: Option<Value>,
}

/// `import_skill_pack_from_bytes`: the result Python gives; `changed` says a pack was written.
pub fn import_pack(pass: &Pass, data: Vec<u8>, stem: &str, how: &Import) -> Result<(Value, bool), String> {
    let mut info = validate(data, stem)?;
    let target = pack_id(if how.pack_id.is_empty() { &info.pack_id } else { &how.pack_id })?;
    let dest = pass.packs_dir().join(&target);
    let exists = dest.is_dir() && dest.join(PACK_FILE).is_file();
    if exists && !how.replace {
        return Ok((json!({"ok": false, "conflict": true, "existing_id": target, "label": info.label}), false));
    }
    if pass.is_bundled(&target) {
        return Ok((json!({"ok": false, "conflict": true, "existing_id": target, "error": "Cannot replace bundled pack — choose a different id"}), false));
    }
    let kind = Some(strip(&how.source).to_lowercase()).filter(|k| !k.is_empty()).unwrap_or_else(|| SOURCE_IMPORT.into());
    if let Some(owner) = pass.plugin_owner(&target) {
        // Plugin ownership wins: a Store install is a no-op success, a file import an error.
        let (t, o) = (repr(&json!(target)), repr(&json!(owner)));
        return Ok((
            if kind == SOURCE_STORE {
                json!({"ok": true, "skipped": true, "pack_id": target, "owned_by_plugin": owner, "message": format!("Skill {t} is provided by plugin {o}")})
            } else {
                json!({"ok": false, "conflict": true, "existing_id": target, "error": format!("Skill {t} is owned by plugin {o} — uninstall that plugin first")})
            },
            false,
        ));
    }
    let slug = Some(strip(&how.store_slug).to_string()).filter(|s| !s.is_empty()).unwrap_or_else(|| if kind == SOURCE_STORE { target.clone() } else { String::new() });
    // A fresh install may wipe; an update merges, so the person's own refs stay.
    if exists && how.replace {
        std::fs::create_dir_all(&dest).map_err(io)?;
    } else {
        if dest.exists() {
            std::fs::remove_dir_all(&dest).map_err(io)?;
        }
        std::fs::create_dir_all(&dest).map_err(io)?;
    }
    let store_ver = how.store_version.as_ref().filter(|v| !strip(&pystr(v)).is_empty() && !v.is_null()).map(|v| skill_version(Some(v)));
    let export_meta = info.export_meta.clone();
    for name in info.files.clone() {
        let raw = text(info.bytes(&name)?)?;
        if name == PACK_FILE {
            let (mut meta, body) = parse(&raw);
            meta.insert("name".into(), json!(target));
            apply_export_meta(&mut meta, export_meta.as_ref());
            let md = metadata_mut(&mut meta);
            if let Some(ver) = &store_ver {
                if version_key(ver) > version_key(&skill_version(md.get("version"))) {
                    md.insert("version".into(), ver.clone());
                }
            }
            md.insert("source".into(), json!(kind));
            if !slug.is_empty() {
                md.insert("store_slug".into(), json!(slug));
            }
            if kind == SOURCE_STORE {
                md.shift_remove("origin");
            }
            write_text(&dest.join(PACK_FILE), &serialize(&meta, &body)).map_err(io)?;
        } else {
            let Some(base) = ref_name(&name) else { continue };
            let out = dest.join(REFERENCES_DIR).join(base);
            if !out.starts_with(dest.join(REFERENCES_DIR)) {
                continue;
            }
            if out.is_file() && is_user_origin_file(&out) {
                continue;
            }
            std::fs::create_dir_all(dest.join(REFERENCES_DIR)).map_err(io)?;
            write_text(&out, &stamp_ref_origin(&raw, ORIGIN_STORE)).map_err(io)?;
        }
    }
    if info.names.iter().any(|n| n == LICENSE_FILE) {
        let _ = std::fs::write(dest.join(LICENSE_FILE), info.bytes(LICENSE_FILE)?);
    }
    let manifest = pass.load_pack_manifest(&target).unwrap_or_default();
    let label = Some(text_or_empty(manifest.get("label"))).filter(|l| !l.is_empty()).unwrap_or_else(|| target.clone());
    let mut result = json!({"ok": true, "pack_id": target, "path": dest.display().to_string(), "label": label});
    if let Some(allow) = manifest.get("allow_redistribute") {
        result["allow_redistribute"] = truthy(allow).into();
    }
    for key in ["license", "author", "store_slug", "source"] {
        if manifest.get(key).is_some_and(truthy) {
            result[key] = text_or_empty(manifest.get(key)).into();
        }
    }
    Ok((result, true))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reference_never_leaves_the_packs_folder() {
        let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
        for name in [PACK_FILE, "references/ok.md", "references/..\\..\\..\\x\\CLAUDE.md", "references/C:evil.md", "references/a.md:evil", "references/../up.md", "references/sub/deep.md"] {
            zip.start_file(name, SimpleFileOptions::default()).unwrap();
            zip.write_all(b"---\nname: p\n---\nx\n").unwrap();
        }
        let contents = validate(zip.finish().unwrap().into_inner(), "p").unwrap();
        assert!(contents.files.iter().any(|n| n == "references/ok.md"));
        assert!(!contents.files.iter().any(|n| n.contains(':')), "{:?}", contents.files);
        // Only an entry's own name is kept, so every path lands in the pack's references folder.
        assert_eq!(ref_name("references/..\\..\\..\\x\\CLAUDE.md").as_deref(), Some("CLAUDE.md"));
        assert_eq!(ref_name("references/../up.md").as_deref(), Some("up.md"));
        assert_eq!(ref_name("references/sub/deep.md").as_deref(), Some("deep.md"));
        for bad in ["references/C:evil.md", "references/a.md:evil", "references/..", "references/.md", "references/x.txt"] {
            assert_eq!(ref_name(bad), None, "{bad}");
        }
    }
}
