//! File dialogs: only the window can show one. The backend asks with a `dialog` event, the
//! window answers with its `__dialog_result` call ([`answer`]), and whoever asked gets the
//! picked paths ([`dialog`]). `pick_project_path` (`panel_api_window.py`) turns its folder
//! into a project root (`_picked_project_root`).

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use serde_json::{json, Map, Value};
use tokio::sync::oneshot;

use crate::api::project_paths::project_root_path;
use crate::api::Api;

/// pywebview's `FileDialog` values, as `dialogs::DialogKind::from_pywebview` reads them.
pub const OPEN: i64 = 10;
pub const FOLDER: i64 = 20;
pub const SAVE: i64 = 30;
pub const ALL_FILES: &str = "All files (*.*)";
/// A dialog left open longer than this answers "nothing picked".
const PICK_LIMIT: Duration = Duration::from_secs(30 * 60);

static PENDING: LazyLock<Mutex<HashMap<String, oneshot::Sender<Value>>>> = LazyLock::new(Default::default);
static NEXT: AtomicU64 = AtomicU64::new(1);

/// The window's file dialog, with the arguments of pywebview's `create_file_dialog`
/// (`[kind, folder, several, file name, [filters]]`, the later ones left out as needed): the
/// picked paths, none when it was cancelled. None: no window is there to show it.
pub async fn dialog(args: Value) -> Option<Vec<String>> {
    if !crate::launcher_attached() {
        return None;
    }
    let id = format!("pick-{}", NEXT.fetch_add(1, Ordering::Relaxed));
    let (tx, rx) = oneshot::channel();
    PENDING.lock().unwrap().insert(id.clone(), tx);
    crate::launcher_event("dialog", json!({"id": id, "args": args}));
    let answer = tokio::time::timeout(PICK_LIMIT, rx).await;
    PENDING.lock().unwrap().remove(&id);
    Some(match answer {
        Ok(Ok(value)) => paths(&value),
        _ => Vec::new(),
    })
}

/// The project folder the person picked, or null (cancelled, or no window).
pub async fn pick_project_path(_api: Arc<Api>, _args: Map<String, Value>) -> Result<Value, String> {
    let picked = dialog(json!([FOLDER])).await.unwrap_or_default();
    Ok(picked.first().map_or(Value::Null, |folder| json!(project_root(folder))))
}

/// The window's `__dialog_result` for dialog `id`: false when nobody waits on it.
pub fn answer(id: &Value, value: Value) -> bool {
    let key = match id {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    PENDING.lock().unwrap().remove(&key).is_some_and(|tx| tx.send(value).is_ok())
}

/// Open and folder dialogs answer a list, a save box one path, a cancelled one null.
fn paths(value: &Value) -> Vec<String> {
    let all: Vec<&str> = match value {
        Value::Array(items) => items.iter().filter_map(Value::as_str).collect(),
        Value::String(path) => vec![path],
        _ => Vec::new(),
    };
    all.into_iter().filter(|path| !path.trim().is_empty()).map(String::from).collect()
}

/// `_picked_project_root`: the project root, or the pick as it is so
/// `inspect_project_folder` / `set_project_root` can say why it won't open.
fn project_root(picked: &str) -> String {
    project_root_path(picked).map_or_else(|_| picked.to_string(), |root| root.to_string_lossy().into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_kind_of_dialog_answers_its_paths() {
        assert_eq!(paths(&json!(["C:/Islands/Smash"])), ["C:/Islands/Smash"]);
        assert_eq!(paths(&json!(["C:/a.png", "C:/b.png"])), ["C:/a.png", "C:/b.png"]);
        assert_eq!(paths(&json!("C:/x.zip")), ["C:/x.zip"]);
        for nothing in [json!(null), json!([]), json!([""]), json!(7)] {
            assert!(paths(&nothing).is_empty(), "{nothing}");
        }
    }

    #[test]
    fn an_islands_content_folder_picks_the_island() {
        let dir = std::env::temp_dir().join(format!("ducky-pick-{}", std::process::id()));
        let content = dir.join("Content");
        std::fs::create_dir_all(&content).unwrap();
        std::fs::write(dir.join("Smash.uefnproject"), "{}").unwrap();
        let picked = project_root(&content.to_string_lossy());
        assert_eq!(std::path::Path::new(&picked).file_name(), dir.file_name());
        assert_eq!(project_root("Z:/no/such/folder"), "Z:/no/such/folder");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn the_windows_result_wakes_the_pick_that_asked() {
        let (tx, rx) = oneshot::channel();
        PENDING.lock().unwrap().insert("pick-test".into(), tx);
        assert!(answer(&json!("pick-test"), json!(["C:/a"])));
        assert_eq!(rx.await.unwrap(), json!(["C:/a"]));
        assert!(!answer(&json!("pick-test"), json!(null)), "answered once");
    }
}
