//! The change record of editor commands (`backend/workspace/editor_record.py` and its
//! `JournalEditorObserver`): every listener command that changes the project, or tried
//! to, becomes one row in the calling run's change journal, and the panel hears an
//! `editor_op` event. Recording never fails or delays a command: [`record`] runs after
//! the command, beside it.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};

use serde_json::{json, Map, Value};

use super::editor_ops::{classify, slot_path, usable_ident, OpSpec, MUT_OPAQUE, MUT_READ, REVERT_AUTO, REVERT_MANUAL, REVERT_NONE};
use crate::files::paths::content_hash;
use crate::files::writer::{Ctx, Decision, WriteRecord, SOURCE_AGENT};
use crate::store::pyjson::{pystr, truthy};

pub const OK: &str = "ok";
pub const BLOCKED: &str = "blocked";
pub const FAILED: &str = "failed";
const REFUSAL_MARKERS: &[&str] = &["refused:", "never delete"];
const WRITER_KEYS: [&str; 7] = ["run_id", "conv_id", "profile_id", "ducky_name", "model", "group_id", "coding_agent"];
const OPAQUE_RUNS_KEPT: usize = 256;

static OPAQUE_COUNTS: LazyLock<Mutex<HashMap<String, u64>>> = LazyLock::new(Mutex::default);
static OPAQUE_FALLBACK: AtomicU64 = AtomicU64::new(1);

/// One editor command that changed, or tried to change, the project (`EditorChange`).
#[derive(Clone, Debug, PartialEq)]
pub struct EditorChange {
    pub command: String,
    pub kind: String,
    pub slot: String,
    pub outcome: &'static str,
    pub params: Value,
    pub spec: OpSpec,
    pub targets: Vec<Value>,
    pub before: Value,
    pub after: Value,
    pub inverse: Vec<Value>,
    pub created: Vec<Value>,
    pub revertable: String,
    pub reason: String,
    pub summary: String,
    pub program: String,
}

fn outcome(ok: bool, error: &str) -> &'static str {
    if ok {
        return OK;
    }
    let lowered = error.to_lowercase();
    if REFUSAL_MARKERS.iter().any(|m| lowered.contains(m)) {
        BLOCKED
    } else {
        FAILED
    }
}

fn opaque_slot(command: &str, run_id: &str) -> String {
    if run_id.is_empty() {
        return slot_path("opaque", &format!("{command}/user-{}", OPAQUE_FALLBACK.fetch_add(1, Ordering::Relaxed)), "", "uefn");
    }
    let count = {
        let mut counts = OPAQUE_COUNTS.lock().unwrap_or_else(|e| e.into_inner());
        if counts.len() >= OPAQUE_RUNS_KEPT && !counts.contains_key(run_id) {
            counts.clear(); // ponytail: Python drops the oldest; the number only has to be unique within its run
        }
        let count = counts.entry(run_id.to_string()).or_insert(0);
        *count += 1;
        *count
    };
    slot_path("opaque", &format!("{command}/{run_id}-{count}"), "", "uefn")
}

/// `_target_id`: a real guid, else the Unreal path.
fn target_id(targets: &[Value], params: &Value) -> String {
    for target in targets {
        for key in ["guid", "id", "path"] {
            let ident = usable_ident(&target.get(key).filter(|v| truthy(v)).map(pystr).unwrap_or_default());
            if !ident.is_empty() {
                return ident;
            }
        }
    }
    for key in ["actor_path", "child_path", "asset_path", "material_path", "data_table_path", "path", "source_path", "entity_path", "id"] {
        if let Some(value) = params[key].as_str() {
            if !usable_ident(value).is_empty() {
                return value.trim().to_string();
            }
        }
    }
    String::new()
}

fn maps(value: &Value) -> Vec<Value> {
    match value {
        Value::Object(_) => vec![value.clone()],
        Value::Array(items) => items.iter().filter(|v| v.is_object()).cloned().collect(),
        _ => Vec::new(),
    }
}

fn text(side: &Value, key: &str) -> String {
    side.get(key).filter(|v| truthy(v)).map(pystr).unwrap_or_default()
}

/// `build`: one dispatched command as an [`EditorChange`]; None for a read.
pub fn build(command: &str, params: &Value, sidecar: &Value, ok: bool, error: &str, run_id: &str) -> Option<EditorChange> {
    let spec = classify(command);
    if spec.mutates == MUT_READ {
        return None;
    }
    let params = if params.is_object() { params.clone() } else { json!({}) };
    let side = if sidecar.is_object() { sidecar.clone() } else { json!({}) };
    let has_side = side.as_object().is_some_and(|s| !s.is_empty());
    let targets = maps(&side["targets"]);
    let (inverse, created) = (maps(&side["inverse"]), maps(&side["created"]));
    let mut revertable = Some(text(&side, "revertable")).filter(|r| !r.is_empty()).unwrap_or_else(|| spec.revertable.to_string());
    let mut reason = text(&side, "reason");
    if !ok {
        revertable = REVERT_NONE.into();
        reason = Some(error.trim().to_string()).filter(|e| !e.is_empty()).unwrap_or(reason);
    } else if revertable == REVERT_AUTO && inverse.is_empty() && created.is_empty() {
        revertable = REVERT_MANUAL.into();
        if reason.is_empty() {
            reason = "the editor did not report how to undo this".into();
        }
    } else if spec.mutates == MUT_OPAQUE && !has_side {
        if reason.is_empty() {
            reason = if spec.note.is_empty() { "this command's effects cannot be modelled".into() } else { spec.note.into() };
        }
    } else if revertable == REVERT_NONE && reason.is_empty() {
        reason = spec.note.into();
    }
    let kind = Some(text(&side, "kind")).filter(|k| !k.is_empty()).unwrap_or_else(|| spec.kind.to_string());
    let facet = Some(text(&side, "facet")).filter(|f| !f.is_empty()).unwrap_or_else(|| spec.slot.to_string());
    let program = Some(text(&side, "program").trim().to_string()).filter(|p| !p.is_empty()).unwrap_or_else(|| "uefn".into());
    let explicit = text(&side, "slot").trim().to_string();
    let slot = if !explicit.is_empty() {
        explicit
    } else if spec.mutates == MUT_OPAQUE && program == "uefn" {
        opaque_slot(command, run_id)
    } else {
        slot_path(&kind, &target_id(&targets, &params), &facet, &program)
    };
    let summary = Some(text(&side, "summary")).filter(|s| !s.is_empty()).unwrap_or_else(|| command.replace('_', " "));
    Some(EditorChange {
        command: command.to_string(),
        kind,
        slot,
        outcome: outcome(ok, error),
        params,
        spec,
        targets,
        before: side["before"].clone(),
        after: side["after"].clone(),
        inverse,
        created,
        revertable,
        reason,
        summary,
        program,
    })
}

/// `_dumps`: `json.dumps(v, ensure_ascii=False, sort_keys=True)`.
fn dumps(value: &Value) -> String {
    crate::store::pyjson::dumps(&crate::store::pyjson::sorted(value))
}

/// The journal's `editor` payload (`JournalEditorObserver._payload`).
pub fn payload(change: &EditorChange) -> Value {
    json!({
        "command": change.command,
        "kind": change.kind,
        "facet": change.spec.slot,
        "params": change.params,
        "targets": change.targets,
        "inverse": change.inverse,
        "created": change.created,
        "revertable": change.revertable,
        "reason": change.reason,
        "summary": change.summary,
        "program": change.program,
    })
}

/// The run's `editor_op` event for the panel.
pub fn event(change: &EditorChange, conv_id: &str, run_id: &str) -> Value {
    let label = change.targets.first().map(|t| ["label", "path", "id"].iter().map(|k| text(t, k)).find(|v| !v.is_empty()).unwrap_or_default()).unwrap_or_default();
    json!({
        "command": change.command,
        "kind": change.kind,
        "slot": change.slot,
        "summary": change.summary,
        "revertable": change.revertable,
        "outcome": change.outcome,
        "target_label": label,
        "conv_id": conv_id,
        "run_id": run_id,
        "tool": change.command,
        "type": "editor_op",
    })
}

fn field(identity: &Value, key: &str) -> String {
    text(identity, key).trim().to_string()
}

/// True when `command` would be recorded for `identity`: a change, inside an agent run
/// (the panel's own editor calls are the person's, and are not journaled).
pub fn records(identity: &Value, command: &str) -> bool {
    !field(identity, "run_id").is_empty() && classify(command).mutates != MUT_READ
}

/// The journal's record of `change`: what it did, and (`editor`) how to undo it.
pub fn write_record(change: &EditorChange, writer: Map<String, Value>, ctx: Option<Ctx>, project_root: PathBuf) -> WriteRecord {
    let before = if change.before.is_null() { String::new() } else { dumps(&change.before) };
    let after = if change.outcome == OK { dumps(&json!({"params": change.params, "after": change.after, "created": change.created})) } else { String::new() };
    WriteRecord {
        op: "editor".into(),
        path: change.slot.clone(),
        from_path: String::new(),
        before_hash: if before.is_empty() { String::new() } else { content_hash(&before) },
        after_hash: if after.is_empty() { String::new() } else { content_hash(&after) },
        existed_before: !change.before.is_null(),
        before,
        after,
        tool: change.command.clone(),
        writer,
        ctx,
        ts: std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or_default(),
        lines_added: 0,
        lines_removed: 0,
        decision: Decision::allow(),
        project_root,
        abs_path: Default::default(),
        trash_token: String::new(),
        outcome: change.outcome.into(),
        reason: change.reason.clone(),
        editor: payload(change),
    }
}

/// `record` + `JournalEditorObserver.on_editor_change`. Never fails the command.
pub async fn record(identity: Value, command: String, params: Value, body: Value, ok: bool, error: String) {
    if !records(&identity, &command) {
        return;
    }
    let run_id = field(&identity, "run_id");
    let Some(change) = build(&command, &params, &body["_ducky"], ok, &error, &run_id) else { return };
    let Ok(writing) = crate::tools::core::edit::Writing::of(&identity).await else { return };
    let (Some(journal), root) = (writing.writer.journal.clone(), writing.writer.root.clone()) else { return };
    if root.as_os_str().is_empty() {
        return;
    }
    let mut writer = Map::new();
    writer.insert("source".into(), json!(SOURCE_AGENT));
    for key in WRITER_KEYS {
        let value = match (key, &writing.ctx) {
            ("coding_agent", Some(ctx)) => ctx.coding_agent.clone(),
            _ => field(&identity, key),
        };
        writer.insert(key.into(), json!(value));
    }
    writer.insert("tool".into(), json!(command));
    let record = write_record(&change, writer, writing.ctx.clone(), root);
    let journaled = tokio::task::spawn_blocking(move || journal.record(&record)).await;
    if !matches!(journaled, Ok(Ok(_))) {
        return;
    }
    if let Some(api) = super::island_host::app() {
        api.publish(vec![event(&change, &field(&identity, "conv_id"), &run_id)]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_read_is_no_change_and_a_refusal_is_blocked() {
        assert!(build("get_all_actors", &json!({}), &Value::Null, true, "", "r").is_none());
        let refused = build("delete_actors", &json!({"actor_paths": ["a"]}), &Value::Null, false, "refused: held by PC2", "r").unwrap();
        assert_eq!((refused.outcome, refused.revertable.as_str(), refused.reason.as_str()), (BLOCKED, REVERT_NONE, "refused: held by PC2"));
        assert_eq!(build("spawn_actor", &json!({}), &Value::Null, false, "boom", "r").unwrap().outcome, FAILED);
    }

    #[test]
    fn slots_follow_the_target() {
        let moved = build("set_actor_transform", &json!({"actor_path": "/Game/Map.Map:Cube_2"}), &Value::Null, true, "", "r").unwrap();
        assert_eq!(moved.slot, "uefn://actor/Game/Map.Map:Cube_2/transform");
        assert_eq!((moved.revertable.as_str(), moved.reason.as_str()), (REVERT_MANUAL, "the editor did not report how to undo this"));
        let side = json!({"targets": [{"guid": "0000", "path": "/Game/X"}], "inverse": [{"command": "set_actor_transform"}]});
        let undoable = build("set_actor_transform", &json!({}), &side, true, "", "r").unwrap();
        assert_eq!((undoable.slot.as_str(), undoable.revertable.as_str()), ("uefn://actor/Game/X/transform", REVERT_AUTO));
        let one = build("execute_python", &json!({}), &Value::Null, true, "", "run9").unwrap();
        let two = build("execute_python", &json!({}), &Value::Null, true, "", "run9").unwrap();
        assert_eq!((one.slot.as_str(), two.slot.as_str()), ("uefn://opaque/execute_python/run9-1", "uefn://opaque/execute_python/run9-2"));
        // Its spec is auto (a snapshot names what it spawned); with no sidecar, manual, as Python's.
        assert_eq!((one.revertable.as_str(), one.reason.as_str()), (REVERT_MANUAL, "the editor did not report how to undo this"));
    }

    #[test]
    fn only_agent_runs_are_journaled() {
        assert!(records(&json!({"run_id": "r1"}), "spawn_actor"));
        assert!(!records(&json!({"conv_id": "c"}), "spawn_actor"));
        assert!(!records(&json!({"run_id": "r1"}), "get_all_actors"));
    }
}
