//! `project_sources.py`: Projects-window tabs plugins add (a Roblox plugin lists its Rojo
//! projects).
//!
//! A plugin declares `contributes['project.sources'] = [{id, label, icon?, rpc}]` and
//! registers that panel RPC; it returns `[{path, name, thumbnail_url?}]`. Rows land in the
//! plugin's tab; a folder Ducky already lists moves to that tab.

#![allow(clippy::disallowed_methods)] // sync file work only: async callers wrap it in spawn_blocking

use std::path::Path;

use serde_json::{json, Value};

use super::text;
use crate::api::file_kinds::file_name;
use crate::api::project_paths::{project_slug, resolve, text as path_text, Known, UEFN};
use crate::store::pyjson::{pystr, truthy};

/// `_row`: one listed item as a project row of tab `source_id`; `None` drops it.
pub fn row(item: &Value, source_id: &str, known: &Known) -> Option<Value> {
    let item = item.as_object()?;
    let raw = text(item.get("path")).trim().to_string();
    if raw.is_empty() {
        return None;
    }
    let path = path_text(&resolve(Path::new(&raw)));
    let name = Some(text(item.get("name"))).filter(|name| !name.is_empty()).unwrap_or_else(|| file_name(&path));
    let flavor = Some(text(item.get("flavor"))).filter(|flavor| !flavor.is_empty()).unwrap_or_else(|| flavor(known, &path).to_string());
    Some(json!({
        "path": path,
        "name": name,
        "slug": project_slug(&path),
        "kind": "folder",
        "flavor": flavor,
        "mount": "",
        "source": source_id,
        "last_opened": 0.0,
        "has_thumbnail": false,
        "thumbnail_url": text(item.get("thumbnail_url")),
        "active": false,
    }))
}

/// `list_plugin_projects` on each source's RPC answer (in the same order): `(tabs, rows)`.
/// A source that failed keeps its tab with no rows: one broken plugin never empties the
/// window.
pub fn listing(sources: &[Value], replies: Vec<Result<Value, String>>, known: &Known) -> (Vec<Value>, Vec<Value>) {
    let (mut tabs, mut rows) = (Vec::new(), Vec::new());
    for (source, reply) in sources.iter().zip(replies) {
        let sid = format!("{}:{}", pystr(&source["plugin_id"]), pystr(&source["id"]));
        let label = Some(text(source.get("label"))).filter(|label| !label.is_empty()).unwrap_or_else(|| pystr(&source["id"]));
        let icon = source.get("icon").filter(|icon| truthy(icon)).cloned().unwrap_or_else(|| json!(""));
        tabs.push(json!({"id": sid, "label": label, "icon": icon}));
        let Ok(Value::Array(listed)) = reply else { continue };
        rows.extend(listed.iter().filter_map(|item| row(item, &sid, known)));
    }
    (tabs, rows)
}

/// `project_flavor`: what a project is, for its icon.
// ponytail: a copy of the private `chats::tools::flavor` (as `panel_rest::editor_tools`
// has one); make that one `pub` and use it when its owner next touches it.
pub(super) fn flavor(known: &Known, root: &str) -> &'static str {
    if root.trim().is_empty() {
        return "";
    }
    if known.kind(root) == UEFN {
        return UEFN;
    }
    let path = Path::new(root);
    let names: Vec<String> = std::fs::read_dir(path).into_iter().flatten().flatten().filter(|e| e.path().is_file()).map(|e| e.file_name().to_string_lossy().to_lowercase()).collect();
    let ends = |suffix: &str| names.iter().any(|name| name.ends_with(suffix));
    let markers = ["default.project.json", "wally.toml", "aftman.toml", "rokit.toml", "foreman.toml"];
    if markers.iter().any(|m| path.join(m).is_file()) || ends(".rbxl") || ends(".rbxlx") {
        "roblox"
    } else if ends(".uproject") {
        "unreal"
    } else if path.join("Assets").is_dir() && path.join("ProjectSettings").is_dir() {
        "unity"
    } else if path.join("project.godot").is_file() {
        "godot"
    } else {
        "folder"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn items_become_rows_and_a_failed_source_keeps_its_tab() {
        let dir = std::env::temp_dir().join(format!("ducky-sources-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("default.project.json"), "{}").unwrap();
        let sources = [json!({"id": "rojo", "label": "Rojo", "rpc": "list", "plugin_id": "roblox"}), json!({"id": "x", "rpc": "boom", "plugin_id": "bad"})];
        let replies = vec![Ok(json!([{"path": dir.to_string_lossy()}, {"path": "  "}, "junk"])), Err("crashed".to_string())];
        let (tabs, rows) = listing(&sources, replies, &Known::default());
        assert_eq!(tabs, vec![json!({"id": "roblox:rojo", "label": "Rojo", "icon": ""}), json!({"id": "bad:x", "label": "x", "icon": ""})]);
        assert_eq!(rows.len(), 1);
        assert_eq!((&rows[0]["flavor"], &rows[0]["source"]), (&json!("roblox"), &json!("roblox:rojo")));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
