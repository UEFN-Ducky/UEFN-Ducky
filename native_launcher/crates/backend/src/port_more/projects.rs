//! The header's project list (`project_switch.list_panel_projects`).

use std::path::Path;
use std::sync::Arc;

use serde_json::{json, Value};

use super::{Fields, Out};
use crate::api::chats::tools::project_rows;
use crate::api::project_paths::{documents_dir, island_mount_name, normalize, UEFN};
use crate::api::Api;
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

fn with_mount(mut row: Value) -> Value {
    let path = pystr(&row["path"]);
    let mount = if !path.is_empty() && row["kind"] == UEFN { island_mount_name(Path::new(&path)) } else { String::new() };
    row["mount"] = json!(mount);
    row
}
