//! `pick_project_path` (`panel_api_window.py`): the launcher's own folder dialog, asked with
//! its `dialog` event and answered by its `__dialog_result` call ([`answer`]), the pick
//! turned into a project root (`_picked_project_root`).

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use serde_json::{json, Map, Value};
use tokio::sync::oneshot;

use crate::api::project_paths::project_root_path;
use crate::api::Api;

/// pywebview's `FileDialog.FOLDER`, as `dialogs::DialogKind::from_pywebview` reads it.
const FOLDER_DIALOG: i64 = 20;
/// A dialog left open longer than this answers "nothing picked".
const PICK_LIMIT: Duration = Duration::from_secs(30 * 60);

static PENDING: LazyLock<Mutex<HashMap<String, oneshot::Sender<Value>>>> = LazyLock::new(Default::default);
static NEXT: AtomicU64 = AtomicU64::new(1);

/// The project folder the person picked, or null (cancelled, or no launcher window).
pub async fn pick_project_path(_api: Arc<Api>, _args: Map<String, Value>) -> Result<Value, String> {
    if !crate::launcher_attached() {
        return Ok(Value::Null);
    }
    let id = format!("pick-{}", NEXT.fetch_add(1, Ordering::Relaxed));
    let (tx, rx) = oneshot::channel();
    PENDING.lock().unwrap().insert(id.clone(), tx);
    crate::launcher_event("dialog", json!({"id": id, "args": [FOLDER_DIALOG]}));
    let answer = tokio::time::timeout(PICK_LIMIT, rx).await;
    PENDING.lock().unwrap().remove(&id);
    Ok(match answer {
        Ok(Ok(value)) => first_path(&value).map_or(Value::Null, |picked| json!(project_root(&picked))),
        _ => Value::Null,
    })
}

/// The launcher's `__dialog_result` for dialog `id`: false when no pick waits on it.
pub fn answer(id: &Value, value: Value) -> bool {
    let key = match id {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    PENDING.lock().unwrap().remove(&key).is_some_and(|tx| tx.send(value).is_ok())
}

/// A folder dialog answers `[path]` (pywebview's shape); a bare path is taken too.
fn first_path(value: &Value) -> Option<String> {
    let path = match value {
        Value::Array(items) => items.first()?.as_str()?,
        Value::String(path) => path,
        _ => return None,
    };
    Some(path.to_string()).filter(|p| !p.trim().is_empty())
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
    fn a_folder_dialog_answers_its_first_path() {
        assert_eq!(first_path(&json!(["C:/Islands/Smash"])), Some("C:/Islands/Smash".into()));
        assert_eq!(first_path(&json!("C:/x")), Some("C:/x".into()));
        for nothing in [json!(null), json!([]), json!([""]), json!(7)] {
            assert_eq!(first_path(&nothing), None, "{nothing}");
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
    async fn the_launchers_result_wakes_the_pick_that_asked() {
        let (tx, rx) = oneshot::channel();
        PENDING.lock().unwrap().insert("pick-test".into(), tx);
        assert!(answer(&json!("pick-test"), json!(["C:/a"])));
        assert_eq!(rx.await.unwrap(), json!(["C:/a"]));
        assert!(!answer(&json!("pick-test"), json!(null)), "answered once");
    }
}
