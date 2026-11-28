//! A queued answer for the next file picker, so an agent can check a plugin's import flow
//! (`frontend/ui_web/picker_queue.py`).
//!
//! The file picker needs a person at the PC. An agent queues the next picker's answer
//! instead: files that exist, or a cancel. It is used once and expires after [`QUEUE_S`];
//! the picker opens normally otherwise.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use serde_json::{json, Map, Value};

use super::Api;
use crate::store::pyjson::{pystr, truthy};

pub const QUEUE_S: f64 = 120.0;

/// The queued paths (empty = cancel) and when they expire.
static QUEUED: Mutex<Option<(Vec<String>, f64)>> = Mutex::new(None);

/// `str(Path(p))`: the path in this system's separators.
fn as_path(raw: &str) -> String {
    let path = PathBuf::from(raw);
    let text = path.display().to_string();
    if cfg!(windows) {
        text.replace('/', "\\")
    } else {
        text
    }
}

/// `queue_pick`.
pub fn queue_pick(paths: &[String], cancel: bool) -> Value {
    let files: Vec<String> = paths.iter().filter(|p| !p.trim().is_empty()).map(|p| as_path(p)).collect();
    if let Some(missing) = files.iter().find(|p| !PathBuf::from(p).is_file()) {
        return json!({"ok": false, "error": format!("not a file: {missing}")});
    }
    if files.is_empty() && !cancel {
        return json!({"ok": false, "error": "pass the files to pick, or cancel=true"});
    }
    let next = if cancel { json!("cancel") } else { json!(files) };
    *QUEUED.lock().unwrap_or_else(|e| e.into_inner()) = Some((if cancel { Vec::new() } else { files }, crate::store::now() + QUEUE_S));
    json!({"ok": true, "next_pick": next, "expires_in_s": QUEUE_S as i64})
}

/// `take_queued_pick`: the queued answer (empty = cancel), once; None when none is queued.
pub fn take_queued_pick() -> Option<Vec<String>> {
    let (paths, until) = QUEUED.lock().unwrap_or_else(|e| e.into_inner()).take()?;
    (until >= crate::store::now()).then_some(paths)
}

/// Panel method `queue_file_pick(paths, cancel)`.
pub async fn queue_file_pick(_api: Arc<Api>, args: Map<String, Value>) -> Result<Value, String> {
    let paths: Vec<String> = args.get("paths").and_then(Value::as_array).into_iter().flatten().map(pystr).collect();
    Ok(queue_pick(&paths, args.get("cancel").is_some_and(truthy)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pick_is_used_once_and_missing_files_are_refused() {
        assert_eq!(queue_pick(&[], false)["error"], "pass the files to pick, or cancel=true");
        assert!(queue_pick(&["no/such/file.png".into()], false)["error"].as_str().unwrap().starts_with("not a file: "));
        assert_eq!(queue_pick(&[], true)["next_pick"], "cancel");
        assert_eq!(take_queued_pick(), Some(Vec::new()));
        assert_eq!(take_queued_pick(), None);
    }
}
