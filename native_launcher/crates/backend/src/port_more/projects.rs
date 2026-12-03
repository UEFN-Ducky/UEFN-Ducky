//! The header's project list (`project_switch.list_panel_projects`).

use std::path::Path;
use std::sync::Arc;

use serde_json::{json, Value};

use super::{Fields, Out};
use crate::api::chats::tools::project_rows;
use crate::api::project_paths::{documents_dir, has_uefnproject, has_uproject, island_mount_name, normalize, project_root_path, project_slug, resolve, text, Known, FOLDER, UEFN};
use crate::api::Api;
use crate::store::projects;
use crate::store::pyjson::{pystr, truthy};

/// `list_recent_projects`: the opened projects newest first, then the islands on disk, each
/// with its content mount (`_mount_for`: empty for a folder project).
pub async fn list_recent_projects(api: Arc<Api>, _args: Fields) -> Out {
    let (settings, mut known) = crate::api::project_files::known(&api).await?;
    let root = Some(settings.get("uefn_project_root")).filter(|v| truthy(v)).map(pystr).unwrap_or_default();
    let rows = tokio::task::spawn_blocking(move || {
        known.documents = documents_dir();
        project_rows(&known, &normalize(&root)).into_iter().map(with_mount).collect::<Vec<Value>>()
    });
    Ok(json!(rows.await.map_err(|e| e.to_string())?))
}

/// `inspect_project_folder(path)`: what Add project would open, its root, kind and any
/// islands one level down (`resolve_project_root`, `islands_inside`).
pub async fn inspect_project_folder(api: Arc<Api>, args: Fields) -> Out {
    let path = super::text(&args, "path");
    let (_settings, known) = crate::api::project_files::known(&api).await?;
    tokio::task::spawn_blocking(move || inspect(&known, &path)).await.map_err(|e| e.to_string())
}

#[allow(clippy::disallowed_methods)] // run by spawn_blocking
fn inspect(known: &Known, path: &str) -> Value {
    let root = match project_root_path(path) {
        Ok(root) => root,
        Err(error) => return json!({"ok": false, "error": error}),
    };
    // A project Ducky knows keeps its saved kind; a new one is an island only with a `.uefnproject`.
    let kind = if has_uefnproject(&root) {
        UEFN
    } else if has_uproject(&root) {
        FOLDER
    } else {
        match known.kinds.get(&project_slug(&normalize(&text(&root)))).map(String::as_str) {
            Some(UEFN) => UEFN,
            _ => FOLDER,
        }
    };
    let name = root.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let islands = if kind == FOLDER { islands_inside(&root, 12) } else { Vec::new() };
    json!({"ok": true, "path": text(&root), "name": name, "kind": kind, "islands": islands})
}

/// `islands_inside`: UEFN islands one level below `folder` (someone picked `Fortnite Projects`).
#[allow(clippy::disallowed_methods)] // run by spawn_blocking
fn islands_inside(folder: &Path, limit: usize) -> Vec<Value> {
    let mut children: Vec<_> = std::fs::read_dir(folder).into_iter().flatten().flatten().map(|entry| entry.path()).collect();
    children.sort_by_key(|child| child.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default());
    let islands = children.into_iter().filter(|child| child.is_dir() && has_uefnproject(child));
    islands.take(limit).map(|child| json!({"name": child.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(), "path": text(&resolve(&child))})).collect()
}

/// `set_project_root(path)`: the header's project switch (`switch_panel_project`, the
/// one `ducky_set_project` runs); an empty path clears it.
pub async fn set_project_root(_api: Arc<Api>, args: Fields) -> Out {
    let path = super::text(&args, "path");
    let resolved = if path.trim().is_empty() { String::new() } else { normalize(path.trim()) };
    if !path.trim().is_empty() && resolved.is_empty() {
        return Err(format!("Invalid project path: {}", crate::store::pyjson::repr(&json!(path))));
    }
    super::tool("ducky_set_project", json!({"path": resolved})).await
}

/// `delete_recent_project(path)` (`delete_panel_project`): off the recent list, its AppData
/// folders and Ducky's island init go (never the project folder). Deleting the selected
/// project switches to the newest one left.
/// ponytail: Python also drops the path from its in-memory deploy set; Rust's deploy
/// re-checks the init on disk, so there is nothing to forget.
pub async fn delete_recent_project(api: Arc<Api>, args: Fields) -> Out {
    let norm = normalize(super::text(&args, "path").trim());
    if norm.is_empty() {
        return Err("Invalid project path".into());
    }
    let slug = project_slug(&norm);
    let was_active = normalize(&super::project_root(&api).await) == norm;
    let store = api.repos.store().await.map_err(|e| e.0)?;
    projects::forget(store, slug.clone(), norm.clone()).await.map_err(|e| e.0)?;
    let data_dir = api.repos.data_dir().to_path_buf();
    let root = norm.clone();
    tokio::task::spawn_blocking(move || {
        crate::api::maintenance::delete_project_folders(&data_dir, &slug);
        remove_island_init(Path::new(&root));
    })
    .await
    .map_err(|e| e.to_string())?;
    if !was_active {
        return super::tool("ducky_get_local_project", json!({})).await;
    }
    let next = projects::recent_paths(store, 1).await.map_err(|e| e.0)?.into_iter().next().unwrap_or_default();
    super::tool("ducky_set_project", json!({"path": next})).await
}

/// `remove_project_init`: Ducky's own `Content/Python/init_unreal.py` (islands only), its
/// cache, and the folder when nothing else is left in it.
#[allow(clippy::disallowed_methods)] // run by spawn_blocking
fn remove_island_init(root: &Path) {
    if !has_uefnproject(root) {
        return;
    }
    let folder = root.join("Content").join("Python");
    let init = folder.join("init_unreal.py");
    if let Ok(text) = std::fs::read_to_string(&init) {
        let ours = ["UEFN-Ducky managed init", "from listener.bootstrap import run", "UEFN-Ducky user-level Python startup"];
        if ours.iter().any(|mark| text.contains(mark)) {
            let _ = std::fs::remove_file(&init);
        }
    }
    let _ = std::fs::remove_dir_all(folder.join("__pycache__"));
    // `remove_dir` refuses a folder that still has files: only an empty one goes.
    let _ = std::fs::remove_dir(&folder);
}

fn with_mount(mut row: Value) -> Value {
    let path = pystr(&row["path"]);
    let mount = if !path.is_empty() && row["kind"] == UEFN { island_mount_name(Path::new(&path)) } else { String::new() };
    row["mount"] = json!(mount);
    row
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_folder_of_islands_lists_them_and_an_island_is_one() {
        let dir = std::env::temp_dir().join(format!("ducky-inspect-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for island in ["b_island", "A_island"] {
            std::fs::create_dir_all(dir.join(island)).unwrap();
            std::fs::write(dir.join(island).join(format!("{island}.uefnproject")), "{}").unwrap();
        }
        std::fs::create_dir_all(dir.join("plain")).unwrap();
        let known = Known::default();
        let out = inspect(&known, &text(&dir));
        assert_eq!((&out["ok"], &out["kind"]), (&json!(true), &json!(FOLDER)), "{out}");
        let names: Vec<&str> = out["islands"].as_array().unwrap().iter().map(|i| i["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["A_island", "b_island"]);
        let island = inspect(&known, &text(&dir.join("A_island")));
        assert_eq!((&island["kind"], &island["islands"], &island["name"]), (&json!(UEFN), &json!([]), &json!("A_island")));
        assert_eq!(inspect(&known, "  "), json!({"ok": false, "error": "No project folder selected."}));
        let _ = std::fs::remove_dir_all(dir);
    }
}
