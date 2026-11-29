//! Phase 2 (`importers/phase2.py`): `chats/projects/<slug>/` (folders and conversations)
//! and the flat layout from before projects (`chats/folders.json`,
//! `chats/conversations/<id>.json`). Each chat is written, read back and compared; its
//! source then moves under `legacy/chats/...`. Attachment folders stay where they are.
#![allow(clippy::disallowed_methods)] // every file call below runs inside `blocking`

use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};

use super::{children, load, to_legacy, with_ext};
use crate::files::session_files::session_stats;
use crate::store::chat_messages::Save;
use crate::store::chats::Chats;
use crate::store::duckies::Who;
use crate::store::pyjson::{py_eq, pystr, truthy};
use crate::store::{blocking, Error, Result};

const LEGACY_FLAT_PROJECT: &str = "_no_project";

/// What the chats import writes with: the repo, the account, and
/// `Conversation.from_dict(doc).to_dict()` without its messages.
pub struct Chat<'a> {
    pub chats: &'a Chats,
    pub who: Who,
    pub canonical: &'a (dyn Fn(&Value) -> Map<String, Value> + Send + Sync),
}

async fn import_folders(chat: &Chat<'_>, project_id: &str, path: PathBuf) -> Result<usize> {
    let raw = match load(path).await? {
        Some(Value::Object(data)) => data.get("folders").cloned(),
        other => other,
    };
    let Some(Value::Array(raw)) = raw else { return Ok(0) };
    let rows: Vec<Value> = raw.into_iter().filter(|f| f.is_object() && truthy(&f["id"])).collect();
    let n = rows.len();
    chat.chats.folders_replace(chat.who.clone(), project_id.into(), rows).await?;
    Ok(n)
}

fn bump(report: &mut Value, key: &str, by: usize) {
    report[key] = json!(report[key].as_u64().unwrap_or(0) + by as u64);
}

async fn import_conversation(chat: &Chat<'_>, project_id: &str, doc_path: PathBuf, report: &mut Value) -> Result<bool> {
    let data = match load(doc_path).await? {
        Some(data) if data.is_object() && truthy(&data["id"]) => data,
        _ => {
            bump(report, "skipped_unreadable", 1);
            return Ok(false);
        }
    };
    // ponytail: messages go in as the file has them; the comparison below is the
    // chat's fields and its message count.
    let messages: Vec<Value> = data["messages"].as_array().cloned().unwrap_or_default();
    let mut doc = (chat.canonical)(&data);
    let stats = session_stats(&messages);
    doc.insert("tool_call_count".into(), stats["tool_call_count"].clone());
    doc.insert("file_count".into(), stats["file_count"].clone());
    let id = pystr(&doc["id"]);
    let n = messages.len();
    let save = Save { project_id: project_id.into(), doc: doc.clone(), messages: Some(messages), dirty_from: None, expect_rev: None, base_hashes: None, dirty_rows: vec![] };
    chat.chats.conv_save(chat.who.clone(), save).await?;
    let Some(back) = chat.chats.conv_get(chat.who.clone(), id.clone(), Some(project_id.into()), true).await? else {
        return Err(Error(format!("import verification: {id} not readable")));
    };
    let canon = (chat.canonical)(&back);
    let mut diff: Vec<&String> = doc.keys().chain(canon.keys()).filter(|k| !py_eq(doc.get(*k).unwrap_or(&Value::Null), canon.get(*k).unwrap_or(&Value::Null))).collect();
    if back["messages"].as_array().map_or(0, Vec::len) != n {
        diff.push(&id);
    }
    if !diff.is_empty() {
        diff.sort();
        diff.dedup();
        return Err(Error(format!("import verification failed for {id}: fields {diff:?}")));
    }
    bump(report, "conversations", 1);
    bump(report, "messages", n);
    Ok(true)
}

/// `(slug, folders.json if it is a file, conversation.json of each chat folder)` per project.
type Layout = Vec<(String, Option<PathBuf>, Vec<(String, PathBuf)>)>;

fn project_layout(projects_root: &Path) -> Layout {
    let mut out = Layout::new();
    for project_dir in children(projects_root).into_iter().filter(|p| p.is_dir()) {
        let slug = project_dir.file_name().unwrap_or_default().to_string_lossy().into_owned();
        let folders = Some(project_dir.join("folders.json")).filter(|f| f.is_file());
        let convs = children(&project_dir.join("conversations"))
            .into_iter()
            .filter(|c| c.is_dir() && c.join("conversation.json").is_file())
            .map(|c| (c.file_name().unwrap_or_default().to_string_lossy().into_owned(), c.join("conversation.json")))
            .collect();
        out.push((slug, folders, convs));
    }
    out
}

pub async fn import_chats(chat: &Chat<'_>, root: &Path) -> Result<Value> {
    let mut report = json!({"projects": 0, "folders": 0, "conversations": 0, "messages": 0, "skipped_unreadable": 0});
    let at = root.to_path_buf();
    let (layout, flat_folders, flat_convs) = blocking(move || {
        let flat = at.join("chats").join("folders.json");
        Ok((project_layout(&at.join("chats").join("projects")), flat.is_file().then_some(flat), with_ext(&at.join("chats").join("conversations"), "json")))
    })
    .await?;
    for (slug, folders, convs) in layout {
        bump(&mut report, "projects", 1);
        if let Some(file) = folders {
            let n = import_folders(chat, &slug, file.clone()).await?;
            bump(&mut report, "folders", n);
            to_legacy(root, file, &format!("chats/projects/{slug}")).await?;
        }
        for (name, doc_path) in convs {
            if import_conversation(chat, &slug, doc_path.clone(), &mut report).await? {
                to_legacy(root, doc_path, &format!("chats/projects/{slug}/conversations/{name}")).await?;
            }
        }
    }
    if let Some(file) = flat_folders {
        let n = import_folders(chat, LEGACY_FLAT_PROJECT, file.clone()).await?;
        bump(&mut report, "folders", n);
        to_legacy(root, file, "chats").await?;
    }
    for doc_path in flat_convs {
        if import_conversation(chat, LEGACY_FLAT_PROJECT, doc_path.clone(), &mut report).await? {
            to_legacy(root, doc_path, "chats/conversations").await?;
        }
    }
    Ok(report)
}
