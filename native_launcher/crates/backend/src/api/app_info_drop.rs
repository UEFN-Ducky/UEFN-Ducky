//! Files dropped from Explorer or the Finder (`frontend/ui_web/file_drop_import.py` and
//! `panel_api_project`'s drop target).
//!
//! Only the window sees a dropped file's real path. The Content tree reports the folder a
//! drag is over ([`set_import_drop_target`], the one drop target: `port_more::shell` serves
//! it from here); on drop the launcher sends the paths to [`file_drop_import`] (a window
//! call, `shim.js` fires the page event from its answer), which consumes that target and
//! says what the drop does: nothing (the chat composer attached them itself), open them in
//! the editor, or copy them into the folder. The copy is `import_external_entries`' (its
//! name dedupe and skips).

use std::future::Future;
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
    *target() = args.get("dest_parent_relative").filter(|v| crate::store::pyjson::truthy(v)).map(pystr).unwrap_or_default().trim().to_string();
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
    let paths: Vec<String> = args.get("paths").and_then(Value::as_array).into_iter().flatten().map(pystr).filter(|p| !p.is_empty()).collect();
    drop_with(paths, |call| async move {
        match crate::api::methods().remove("import_external_entries") {
            Some(import) => (import.run)(api, call).await,
            None => Ok(json!({"error": "Importing files is not available."})),
        }
    })
    .await
}

/// [`file_drop_import`] with its copy (`import_external_entries`' arguments in, its answer out).
async fn drop_with<F, Fut>(paths: Vec<String>, import: F) -> Result<Value, String>
where
    F: FnOnce(Map<String, Value>) -> Fut,
    Fut: Future<Output = Result<Value, String>>,
{
    let dest = std::mem::take(&mut *target());
    let folder = match route(&dest, &paths) {
        Dropped::Nothing => return Ok(json!({"action": "none", "paths": [], "errors": []})),
        Dropped::OpenExternal => {
            crate::files::paths::allow_outside(&paths);
            return Ok(json!({"action": "open_external", "paths": paths, "errors": []}));
        }
        Dropped::Import(folder) => folder,
    };
    let mut call = Map::new();
    call.insert("dest_parent_relative".into(), json!(folder));
    call.insert("source_paths".into(), json!(paths));
    let (made, errors) = match import(call).await {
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

    fn set(dest: &str) {
        *target() = dest.to_string();
    }

    /// Every case in one test: they share the one drop target.
    #[tokio::test]
    async fn a_drop_copies_into_the_folder_opens_on_the_editor_and_leaves_the_chat_alone() {
        let dropped = vec!["C:/in/a.png".to_string(), "C:/in/b.txt".to_string()];
        let seen: Arc<Mutex<Vec<Map<String, Value>>>> = Arc::default();
        let copy = |answer: Value| {
            let seen = Arc::clone(&seen);
            move |call: Map<String, Value>| {
                seen.lock().unwrap().push(call);
                async move { Ok(answer) }
            }
        };

        // On a folder of the tree: copied there, the new paths answered.
        set("Content/Art");
        let made = json!({"paths": ["Content/Art/a.png", "Content/Art/b.txt"], "errors": []});
        let out = drop_with(dropped.clone(), copy(made)).await.unwrap();
        assert_eq!(out, json!({"action": "imported", "paths": ["Content/Art/a.png", "Content/Art/b.txt"], "errors": []}));
        assert_eq!(seen.lock().unwrap().pop().unwrap(), json!({"dest_parent_relative": "Content/Art", "source_paths": dropped.clone()}).as_object().unwrap().clone());
        assert_eq!(target().as_str(), "", "the target is used up");

        // A refused copy keeps its reason.
        set("Content/Art");
        let out = drop_with(dropped.clone(), copy(json!({"error": "no project"}))).await.unwrap();
        assert_eq!(out, json!({"action": "imported", "paths": [], "errors": ["no project"]}));
        assert_eq!(seen.lock().unwrap().drain(..).count(), 1);

        // On the editor, or where no zone said anything: opened, nothing copied.
        for dest in [OPEN_EXTERNAL_TARGET, ""] {
            set(dest);
            let out = drop_with(dropped.clone(), copy(json!({}))).await.unwrap();
            assert_eq!(out, json!({"action": "open_external", "paths": dropped.clone(), "errors": []}));
        }

        // On the chat: the page attached them itself.
        set(CHAT_ATTACH_TARGET);
        let out = drop_with(dropped.clone(), copy(json!({}))).await.unwrap();
        assert_eq!(out, json!({"action": "none", "paths": [], "errors": []}));
        assert!(seen.lock().unwrap().is_empty(), "only the folder drops copy");
        assert_eq!(target().as_str(), "");
    }
}
