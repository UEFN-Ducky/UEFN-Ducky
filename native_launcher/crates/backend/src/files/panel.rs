//! The Content pane's file changes as panel methods (`panel_api_project.py`): each one is
//! [`Ops::call`](super::project_ops::Ops::call) on the open project, made as the person
//! through the pipeline (journal, UEFN for Verse and assets). A rename or move then tells
//! the windows (`file_renamed`) and the chats opened on the file follow it; a delete tells
//! them `file_deleted`.

use std::collections::HashMap;
use std::sync::Arc;

use serde_json::{json, Map, Value};

use super::tools::Call;
use crate::api::{Api, Method, Reach};
use crate::store::chat_messages::Save;
use crate::store::pyjson::{pystr, truthy};

type Fields = Map<String, Value>;

/// Where every chat is stored (`chats.store.ONE_LIST_SLUG`).
const ONE_LIST: &str = "_no_project";

pub fn methods() -> HashMap<&'static str, Method> {
    macro_rules! table {
        ($($name:literal,)*) => {
            HashMap::from([$(($name, Method { run: |api, args| Box::pin(call(api, $name, args)), reach: Reach::Anyone }),)*])
        };
    }
    let mut methods = table! {
        "create_project_folder",
        "create_project_file",
        "create_project_verse_file",
        "copy_project_entry",
        "move_project_entry",
        "rename_project_entry",
        "delete_project_entry",
        "restore_trashed_entry",
        "import_external_entries",
        "write_project_file",
    };
    // Copies any file on this PC into the project, where a tree read then shows it.
    if let Some(method) = methods.get_mut("import_external_entries") {
        method.reach = Reach::ThisPc;
    }
    methods
}

fn arg(args: &Fields, name: &str) -> String {
    args.get(name).filter(|v| truthy(v)).map(pystr).unwrap_or_default()
}

fn slashed(path: &str) -> String {
    path.replace('\\', "/")
}

async fn call(api: Arc<Api>, method: &'static str, args: Fields) -> Result<Value, String> {
    let settings = crate::api::settings::load(&api).await?;
    let done = if truthy(settings.get("uefn_project_root")) {
        let pipeline = Call::of(&json!({}), method).await?;
        let asked = args.clone();
        tokio::task::spawn_blocking(move || pipeline.ops().call(method, &asked)).await.map_err(|stopped| stopped.to_string())?
    } else {
        Err("No project selected.".to_string())
    };
    let done = match (method, done) {
        // The panel's delete answers a path already gone (UEFN deleted it), or any path with
        // no project open (`content_entry_exists` is False then), as deleted.
        ("delete_project_entry", Err(err)) if err.starts_with("Not found: ") || err == "No project selected." => {
            let rel = arg(&args, "relative_path").trim().replace('\\', "/");
            let name = rel.trim_end_matches('/').rsplit('/').next().unwrap_or_default().to_string();
            Ok(json!({"path": rel.trim_matches('/'), "name": name}))
        }
        (_, done) => done,
    }?;
    match method {
        "rename_project_entry" | "move_project_entry" => {
            let (from, to) = (arg(&args, "source_relative"), pystr(&done["path"]));
            remap_chats(&api, &from, &to).await;
            api.publish(vec![json!({"type": "file_renamed", "old_path": slashed(&from), "new_path": slashed(&to)})]);
        }
        "delete_project_entry" => {
            let rel = arg(&args, "relative_path").trim().replace('\\', "/");
            api.publish(vec![json!({"type": "file_deleted", "old_path": rel})]);
        }
        _ => {}
    }
    Ok(done)
}

/// `norm_file_path`.
fn norm(path: &str) -> String {
    path.trim().replace('\\', "/")
}

/// `remap_conversation_file_path`: a chat's file path after `from` moved to `to`.
fn remapped(path: &str, from: &str, to: &str) -> String {
    let (path, from, to) = (norm(path), norm(from), norm(to));
    let (src, dst) = (from.trim_end_matches('/'), to.trim_end_matches('/'));
    if path.is_empty() || src.is_empty() {
        return path;
    }
    if path == src {
        return dst.to_string();
    }
    match path.strip_prefix(&format!("{src}/")) {
        Some(rest) => format!("{dst}/{rest}"),
        None => path,
    }
}

/// `remap_conversation_file_paths`: the chats opened on the file follow it (saved without
/// touching `updated`). A failure leaves the chats as they were; the move stands.
async fn remap_chats(api: &Api, from: &str, to: &str) {
    let (Ok(chats), Ok(who)) = (api.repos.chats().await, api.repos.who().await) else { return };
    let Ok(stored) = chats.conv_list(who.clone(), ONE_LIST.into(), false).await else { return };
    for doc in stored {
        let was = norm(&doc["file_path"].as_str().map(str::to_string).unwrap_or_default());
        let next = remapped(&was, from, to);
        let Some(mut doc) = doc.as_object().cloned().filter(|_| next != was) else { continue };
        doc.insert("file_path".into(), json!(next));
        let project_id = chats.conv_project_id(who.id.clone(), pystr(&doc["id"])).await.ok().flatten().unwrap_or_else(|| ONE_LIST.into());
        let save = Save { project_id, doc, messages: None, dirty_from: None, expect_rev: None, base_hashes: None, dirty_rows: Vec::new() };
        let _ = chats.conv_save(who.clone(), save).await;
    }
}

#[cfg(test)]
mod tests {
    use super::remapped;

    #[test]
    fn a_chat_follows_its_file_or_folder() {
        assert_eq!(remapped("Content\\a.txt", "Content/a.txt", "Content/b.txt"), "Content/b.txt");
        assert_eq!(remapped("Content/Dir/x.verse", "Content/Dir/", "Content/New"), "Content/New/x.verse");
        assert_eq!(remapped("Content/Dirty.txt", "Content/Dir", "Content/New"), "Content/Dirty.txt");
        assert_eq!(remapped("", "Content/a", "Content/b"), "");
    }
}
