//! Files dropped from Explorer or the Finder (`frontend/ui_web/file_drop_import.py` and
//! `panel_api_project`'s drop target).
//!
//! Only the window sees a dropped file's real path. The Content tree reports the folder a
//! drag is over ([`set_import_drop_target`]); on drop the window sends the paths to
//! [`file_drop_import`], which consumes that target and says what the drop does: nothing
//! (the chat composer attached them itself), open them in the editor, or copy them into the
//! folder. The copy is `import_external_entries`' (its name dedupe and skips).

use std::sync::{Arc, Mutex, MutexGuard};

use serde_json::{json, Map, Value};

use crate::api::Api;
use crate::store::pyjson::pystr;

/// The editor's drop zone: open the files in place instead of copying them into Content.
/// Mirrored in web/src/utils/osFileDrag.ts.
pub const OPEN_EXTERNAL_TARGET: &str = ":open-external:";
/// The chat composer attached the files from its own FileList: nothing to do here.
pub const CHAT_ATTACH_TARGET: &str = ":chat-attach:";

static TARGET: Mutex<String> = Mutex::new(String::new());

fn target() -> MutexGuard<'static, String> {
    TARGET.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// What one drop does.
#[derive(Debug, PartialEq)]
pub enum Dropped {
    Nothing,
    OpenExternal,
    Import(String),
}

/// `_on_drop`'s routing: no target opens the files in the editor, as dropping anywhere does.
pub fn route(dest: &str, paths: &[String]) -> Dropped {
    match dest {
        _ if paths.is_empty() => Dropped::Nothing,
        CHAT_ATTACH_TARGET => Dropped::Nothing,
        "" | OPEN_EXTERNAL_TARGET => Dropped::OpenExternal,
        folder => Dropped::Import(folder.to_string()),
    }
}

/// The folder an OS-file drag is over (`""` = none).
pub async fn set_import_drop_target(_api: Arc<Api>, args: Map<String, Value>) -> Result<Value, String> {
    *target() = args.get("dest_parent_relative").map(pystr).unwrap_or_default().trim().to_string();
    Ok(Value::Null)
}

pub async fn read_import_drop_target(_api: Arc<Api>, _args: Map<String, Value>) -> Result<Value, String> {
    Ok(json!(target().clone()))
}

/// `{action, paths, errors}`: `action` is `none`, `open_external` (`paths` = the dropped
/// files, for `ducky:external-files-open`) or `imported` (`paths` = what was created,
/// for `ducky:project-files-imported`). The target is used up either way, so it never
/// sends a later drop elsewhere.
pub async fn file_drop_import(api: Arc<Api>, args: Map<String, Value>) -> Result<Value, String> {
    let dest = std::mem::take(&mut *target());
    let paths: Vec<String> = args.get("paths").and_then(Value::as_array).into_iter().flatten().map(pystr).filter(|p| !p.is_empty()).collect();
    let folder = match route(&dest, &paths) {
        Dropped::Nothing => return Ok(json!({"action": "none", "paths": [], "errors": []})),
        Dropped::OpenExternal => {
            crate::files::paths::allow_outside(&paths);
            return Ok(json!({"action": "open_external", "paths": paths, "errors": []}));
        }
        Dropped::Import(folder) => folder,
    };
    let Some(import) = crate::api::methods().remove("import_external_entries") else {
        return Ok(json!({"action": "imported", "paths": [], "errors": ["Importing files is not available."]}));
    };
    let mut call = Map::new();
    call.insert("dest_parent_relative".into(), json!(folder));
    call.insert("source_paths".into(), json!(paths));
    let (made, errors) = match (import.run)(api, call).await {
        Ok(answer) if answer["error"].is_string() && answer["paths"].is_null() => (json!([]), json!([answer["error"]])),
        Ok(answer) => (or_list(&answer["paths"]), or_list(&answer["errors"])),
        Err(error) => (json!([]), json!([error])),
    };
    Ok(json!({"action": "imported", "paths": made, "errors": errors}))
}

/// `result.get(key) or []`.
fn or_list(value: &Value) -> Value {
    if value.as_array().is_some_and(|list| !list.is_empty()) { value.clone() } else { json!([]) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drops_route_as_the_window_did() {
        let some = vec!["C:/a.png".to_string()];
        assert_eq!(route("Content/Art", &[]), Dropped::Nothing);
        assert_eq!(route(CHAT_ATTACH_TARGET, &some), Dropped::Nothing);
        assert_eq!(route("", &some), Dropped::OpenExternal);
        assert_eq!(route(OPEN_EXTERNAL_TARGET, &some), Dropped::OpenExternal);
        assert_eq!(route("Content/Art", &some), Dropped::Import("Content/Art".into()));
        assert_eq!(or_list(&json!(null)), json!([]));
        assert_eq!(or_list(&json!(["x"])), json!(["x"]));
    }
}
