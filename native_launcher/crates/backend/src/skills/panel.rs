//! The Skills screen's and studio's panel methods (`panel_api_store.py`): each runs on one
//! skills pass off the async workers, answers as Python does (an `Err` is where Python
//! raises), and asks the search index to catch up after a change.
//! ponytail: the packs reach the other programs' skill folders when the app starts
//! (`ship_newest` → `skill_deploy::sync_for_configs`), not after each change as Python's
//! `sync_skill_all_ides` did, so an edit shows there after the next start; `logs` is
//! always empty here.

use std::collections::HashMap;
use std::sync::Arc;

use serde_json::{json, Map, Value};

use super::{archive, authoring, catalog, on_pass, seeding, text_arg};
use crate::api::{Api, Method, Reach};
use crate::search::indexer;
use crate::store::pyjson::{pystr, truthy};

type Fields = Map<String, Value>;
type Answer = Result<Value, String>;

macro_rules! method {
    ($name:ident) => {
        (stringify!($name), Method { run: |api, args| Box::pin($name(api, args)), reach: Reach::Anyone })
    };
}

pub fn methods() -> HashMap<&'static str, Method> {
    HashMap::from([
        method!(get_skill_info),
        method!(save_subskill),
        method!(create_skill_pack),
        method!(delete_skill_pack),
        method!(create_subskill),
        method!(create_skill_node),
        method!(save_pack_manifest),
        method!(save_skill_node),
        method!(save_skill_layout),
        method!(export_skill_pack),
        method!(import_skill_pack_bytes),
        method!(delete_subskill),
        method!(reset_skill_pack),
    ])
}

fn changed(api: &Api) {
    indexer::request_refresh(&api.repos);
}

fn patch_arg(args: &Fields, name: &str) -> Fields {
    args.get(name).and_then(Value::as_object).cloned().unwrap_or_default()
}

fn path_text(path: &std::path::Path) -> String {
    path.display().to_string()
}

pub async fn get_skill_info(api: Arc<Api>, _args: Fields) -> Answer {
    let settings = crate::api::settings::load(&api).await?;
    let version = crate::api::site::app_version().to_string();
    let (packs, packs_dir, exists, seeded) = on_pass(&api, move |pass| {
        let (_, seeded) = seeding::seed_skill_packs(pass, false, &version);
        let dir = pass.packs_dir();
        #[allow(clippy::disallowed_methods)] // inside spawn_blocking
        let exists = dir.is_dir();
        // The catalog only: a pack's markdown loads with get_skill_pack_files when it opens.
        (catalog::list_skill_packs(pass, false), dir, exists, seeded)
    })
    .await?;
    if seeded {
        changed(&api);
    }
    let dir = path_text(&packs_dir);
    let appdata = packs_dir.parent().map(path_text).unwrap_or_default();
    let ids: Vec<Value> = packs.iter().filter(|p| truthy(&p["id"])).map(|p| json!(pystr(&p["id"]))).collect();
    let denied = settings.get("default_disabled_packs").as_array().cloned().unwrap_or_default();
    // The *_text and catalog keys stay, empty, for old readers. ponytail: the catalog walk
    // can't fail here, so `error` is always empty and Python's fallback id list never shows.
    Ok(json!({
        "text": "", "primary_text": "", "active_source": "appdata", "version": 0, "path": dir,
        "appdata_dir": appdata, "skills_dir": dir, "skill_packs_dir": dir, "appdata_exists": exists,
        "appdata_text": "", "appdata_version": 0, "bundled_path": "", "bundled_text": "", "bundled_version": 0,
        "is_custom": false, "files": [], "packs": packs, "primary_filename": "uefn", "catalog": [],
        "default_disabled_packs": denied,
        "default_enabled_packs": ids, "default_enabled_subskills": {}, "default_enabled_skills": ids, "error": "",
    }))
}

pub async fn save_subskill(api: Arc<Api>, args: Fields) -> Answer {
    let [pack, sub, text] = ["pack_id", "subskill_id", "text"].map(|k| text_arg(&args, k));
    let asked = pack.clone();
    let path = on_pass(&api, move |pass| authoring::save_subskill(pass, &pack, &sub, &text)).await??;
    changed(&api);
    let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    Ok(json!({"ok": true, "path": path_text(&path), "version": 0, "filename": format!("{asked}/{name}"), "logs": []}))
}

pub async fn create_skill_pack(api: Arc<Api>, args: Fields) -> Answer {
    let [pack, label, description] = ["pack_id", "label", "description"].map(|k| text_arg(&args, k));
    let path = on_pass(&api, move |pass| authoring::create_skill_pack(pass, &pack, &label, &description)).await??;
    changed(&api);
    let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    Ok(json!({"ok": true, "path": path_text(&path), "pack_id": name}))
}

pub async fn delete_skill_pack(api: Arc<Api>, args: Fields) -> Answer {
    let pack = text_arg(&args, "pack_id");
    let asked = pack.clone();
    Ok(match on_pass(&api, move |pass| authoring::delete_skill_pack(pass, &asked)).await? {
        Ok(deleted) => {
            if deleted {
                changed(&api);
            }
            json!({"ok": deleted, "pack_id": pack})
        }
        Err(error) => json!({"ok": false, "error": error, "pack_id": pack}),
    })
}

/// `create_subskill`. ponytail: `parent_id` is taken and not used, as sub-skills are flat.
pub async fn create_subskill(api: Arc<Api>, args: Fields) -> Answer {
    let [pack, sub, label, description, condition] = ["pack_id", "subskill_id", "label", "description", "load_condition"].map(|k| text_arg(&args, k));
    let asked = sub.clone();
    let path = on_pass(&api, move |pass| authoring::create_subskill(pass, &pack, &sub, &label, &description, &condition)).await??;
    changed(&api);
    Ok(json!({"ok": true, "path": path_text(&path), "subskill_id": asked}))
}

pub async fn create_skill_node(api: Arc<Api>, args: Fields) -> Answer {
    create_subskill(api, args).await
}

pub async fn save_pack_manifest(api: Arc<Api>, args: Fields) -> Answer {
    let (pack, patch) = (text_arg(&args, "pack_id"), patch_arg(&args, "patch"));
    let asked = pack.clone();
    Ok(match on_pass(&api, move |pass| authoring::save_pack_manifest(pass, &asked, &patch)).await? {
        Ok(path) => {
            changed(&api);
            json!({"ok": true, "path": path_text(&path), "pack_id": pack})
        }
        Err(error) => json!({"ok": false, "error": error, "pack_id": pack}),
    })
}

pub async fn save_skill_node(api: Arc<Api>, args: Fields) -> Answer {
    let (pack, node, patch) = (text_arg(&args, "pack_id"), text_arg(&args, "node_id"), patch_arg(&args, "patch"));
    let asked = node.clone();
    Ok(match on_pass(&api, move |pass| authoring::save_skill_node(pass, &pack, &asked, &patch)).await? {
        Ok(path) => {
            changed(&api);
            json!({"ok": true, "path": path_text(&path), "node_id": node})
        }
        Err(error) => json!({"ok": false, "error": error, "node_id": node}),
    })
}

pub async fn save_skill_layout(api: Arc<Api>, args: Fields) -> Answer {
    let pack = text_arg(&args, "pack_id");
    Ok(match on_pass(&api, move |pass| authoring::save_skill_layout(pass, &pack)).await? {
        Ok(path) => json!({"ok": true, "path": path_text(&path)}),
        Err(error) => json!({"ok": false, "error": error}),
    })
}

pub async fn export_skill_pack(api: Arc<Api>, args: Fields) -> Answer {
    let pid = authoring::pack_id(&text_arg(&args, "pack_id"))?;
    let asked = pid.clone();
    let when = super::memory::iso_now();
    Ok(match on_pass(&api, move |pass| archive::export_pack(pass, &asked, &when)).await? {
        Ok(payload) => json!({"ok": true, "pack_id": pid, "filename": payload["filename"], "data_base64": payload["data_base64"]}),
        Err(error) => json!({"ok": false, "error": error, "pack_id": pid}),
    })
}

/// `import_skill_pack_bytes`.
/// ponytail: an archive that names its pack nowhere (no export.json, no `name:`) is
/// refused for its id; Python names it after its random temp file.
pub async fn import_skill_pack_bytes(api: Arc<Api>, args: Fields) -> Answer {
    use base64::Engine;
    // Python's `b64decode` drops every character outside the alphabet before decoding.
    let kept: String = text_arg(&args, "data_base64").chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '=')).collect();
    let raw = match base64::engine::general_purpose::STANDARD.decode(kept) {
        Ok(raw) => raw,
        Err(e) => return Ok(json!({"ok": false, "error": format!("Invalid file data: {e}")})),
    };
    if raw.is_empty() {
        return Ok(json!({"ok": false, "error": "Empty file"}));
    }
    let how = archive::Import { pack_id: text_arg(&args, "pack_id"), replace: args.get("replace").is_some_and(truthy), ..archive::Import::default() };
    Ok(match on_pass(&api, move |pass| archive::import_pack(pass, raw, "", &how)).await? {
        Ok((result, wrote)) => {
            if wrote {
                changed(&api);
            }
            result
        }
        Err(error) => json!({"ok": false, "error": error}),
    })
}

pub async fn delete_subskill(api: Arc<Api>, args: Fields) -> Answer {
    let [pack, sub] = ["pack_id", "subskill_id"].map(|k| text_arg(&args, k));
    let asked = sub.clone();
    match on_pass(&api, move |pass| authoring::delete_subskill(pass, &pack, &asked)).await? {
        Ok(deleted) => {
            if deleted {
                changed(&api);
            }
            Ok(json!({"ok": deleted, "subskill_id": sub}))
        }
        // A missing pack is Python's FileNotFoundError, which it does not catch here.
        Err(error) if error.starts_with("Pack not found") => Err(error),
        Err(error) => Ok(json!({"ok": false, "error": error})),
    }
}

pub async fn reset_skill_pack(api: Arc<Api>, args: Fields) -> Answer {
    let pack = text_arg(&args, "pack_id");
    let dest = on_pass(&api, move |pass| authoring::reset_skill_pack(pass, &pack)).await??;
    changed(&api);
    Ok(json!({"ok": dest.is_some(), "path": dest.as_deref().map(path_text).unwrap_or_default(), "logs": []}))
}
