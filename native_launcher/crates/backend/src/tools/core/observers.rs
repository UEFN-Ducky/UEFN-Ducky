//! The write pipeline's UI glue (`workspace_bootstrap.FileHistoryObserver` and
//! `EditorSyncObserver`): every applied write leaves a restore point and an attributed
//! version, and an agent's Verse write walks through its diff in the editor.
//! Both run on the writer's blocking thread and never fail a write.

use serde_json::{json, Map, Value};
use tokio::runtime::Handle;

use super::REPOS;
use crate::files::writer::{Observer, WriteRecord, WriteResult, SOURCE_AGENT, SOURCE_USER};
use crate::store::history::{self, File, Version};
use crate::store::ledger::hash;
use crate::store::now;
use crate::store::pyjson::{pystr, truthy};

const TEXT_OPS: [&str; 2] = ["write", "create"];
const SCHEMA_VERSION: i64 = 2;
/// `file_history.ATTRIBUTION_KEYS`.
const ATTRIBUTION: [&str; 8] = ["run_id", "conv_id", "profile_id", "ducky_name", "model", "tool", "group_id", "coding_agent"];

fn field(writer: &Map<String, Value>, key: &str) -> String {
    writer.get(key).filter(|v| truthy(v)).map(pystr).unwrap_or_default()
}

/// `_preview_line`: the first line that is not blank, cut at 120 characters.
/// ponytail: the same as `api::file_history::preview`, private there.
fn preview(content: &str) -> String {
    let breaks = |c: char| matches!(c, '\n' | '\r' | '\x0b' | '\x0c' | '\x1c'..='\x1e') || [0x85, 0x2028, 0x2029].contains(&(c as u32));
    let blank = |c: char| c.is_whitespace() || ('\x1c'..='\x1f').contains(&c);
    content.split(breaks).map(|line| line.trim_matches(blank)).find(|line| !line.is_empty()).map(|line| line.chars().take(120).collect()).unwrap_or_default()
}

/// `_write_snapshot_rows`: keep `content` as a version unless the newest one holds it.
/// `who` = the writer's attribution, None for an unattributed restore point.
async fn snapshot(file: File, content: String, who: Option<&Map<String, Value>>) -> Result<(), String> {
    let store = REPOS.store().await.map_err(|e| e.to_string())?;
    let digest = hash(&content);
    if let Some(newest) = history::newest(store, file.clone()).await.map_err(|e| e.0)? {
        if newest.get("content_hash").map(pystr).unwrap_or_default() == digest {
            return Ok(());
        }
    }
    let mut id = (now() * 1000.0) as i64;
    while history::exists(store, file.clone(), id.to_string()).await.map_err(|e| e.0)? {
        id += 1;
    }
    let mut attribution = Map::new();
    if let Some(writer) = who {
        for key in ATTRIBUTION {
            if let Some(Value::String(value)) = writer.get(key).filter(|v| v.as_str().is_some_and(|s| !s.is_empty())) {
                attribution.insert(key.into(), json!(value));
            }
        }
        attribution.insert("source".into(), json!(source(writer)));
    }
    let version = Version {
        entry_id: id.to_string(),
        preview: preview(&content),
        saved_at: now() as i64,
        attribution: Value::Object(attribution),
        schema_version: SCHEMA_VERSION,
        content_hash: Some(digest),
        content,
    };
    history::put(store, file, version).await.map(drop).map_err(|e| e.0)
}

fn source(writer: &Map<String, Value>) -> String {
    Some(field(writer, "source")).filter(|s| !s.is_empty()).unwrap_or_else(|| SOURCE_AGENT.into())
}

/// `file_history.record_write`, and a deleted file's text kept as a restore point.
pub struct FileHistory;

impl Observer for FileHistory {
    fn on_write(&self, record: &WriteRecord, _result: &WriteResult) -> Result<(), String> {
        let rt = Handle::try_current().map_err(|e| e.to_string())?;
        let file = File { project_id: crate::api::project_paths::project_slug(&record.project_root.to_string_lossy()), path: record.path.trim().replace('\\', "/") };
        rt.block_on(async {
            if TEXT_OPS.contains(&record.op.as_str()) {
                let before = if record.existed_before { record.before.as_str() } else { "" };
                if !before.is_empty() && before != record.after {
                    snapshot(file.clone(), before.to_string(), None).await?;
                }
                if source(&record.writer) != SOURCE_USER {
                    snapshot(file, record.after.clone(), Some(&record.writer)).await?;
                }
            } else if record.op == "delete" && !record.before.is_empty() {
                snapshot(file, record.before.clone(), None).await?;
            }
            Ok(())
        })
    }
}

/// `EditorSyncObserver`: an agent's write shown in the editor (a `.verse` file only;
/// `agent_sync` decides). Nothing without the app.
pub struct EditorSync;

impl Observer for EditorSync {
    fn on_write(&self, record: &WriteRecord, _result: &WriteResult) -> Result<(), String> {
        if !TEXT_OPS.contains(&record.op.as_str()) || field(&record.writer, "source") == SOURCE_USER {
            return Ok(());
        }
        let (Some(api), Ok(rt)) = (crate::bridge::island_host::app(), Handle::try_current()) else { return Ok(()) };
        use crate::verse_editor::agent_sync::{emit_editor_events, is_write_tool};
        let tool = if is_write_tool(&record.tool) { record.tool.clone() } else { "workspace_write_file".into() };
        let args = json!({"relative_path": record.path, "content": record.after});
        let result = json!({"data": {
            "relative_path": record.path,
            "before_content": record.before,
            "lines_added": record.lines_added,
            "lines_removed": record.lines_removed,
        }});
        let conv_id = field(&record.writer, "conv_id");
        rt.spawn(async move { emit_editor_events(api, &conv_id, &tool, &args, &result).await });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_preview_and_a_source_read_as_python() {
        assert_eq!(preview("\n  using { /Verse.org }  \nnext"), "using { /Verse.org }");
        assert_eq!(source(&Map::new()), "agent");
        assert_eq!(source(&Map::from_iter([("source".to_string(), json!("user"))])), "user");
    }
}
