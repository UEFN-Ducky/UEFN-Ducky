//! The header's project list (`project_switch.list_panel_projects`).

use std::path::Path;
use std::sync::Arc;

use serde_json::{json, Value};

use super::{Fields, Out};
use crate::api::chats::tools::project_rows;
use crate::api::project_paths::{documents_dir, has_uefnproject, island_mount_name, normalize, project_slug, UEFN};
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
