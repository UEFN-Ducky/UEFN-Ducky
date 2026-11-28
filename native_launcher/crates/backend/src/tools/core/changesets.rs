//! `changeset_list`, `changeset_contents` and `changeset_archive` (`changesets.py`): the
//! change journal R3's pipeline keeps, read through its [`Ledger`].
//!
//! ponytail: `changeset_revert` and `changeset_export` stay Python's (the Rust ledger has
//! no export and leaves editor entries to the editor bridge), as do the calls that need a
//! group's nested groups (`group_and_nested_ids`, no Rust port yet): a `group_id` filter,
//! and a team leader archiving. `tools::run` passes those through.

use std::collections::BTreeSet;
use std::sync::Arc;

use serde_json::{json, Map, Value};

use super::edit::Writing;
use super::{answer, arg_bool, arg_int, arg_str, tool_json};
use crate::files::journal::Ledger;
use crate::files::paths::pyrepr;
use crate::store::pyjson::{pystr, truthy};

/// The identity names its chat as the team's leader (`identity.from_env`'s `is_leader`).
pub fn leads(identity: &Value) -> bool {
    let (conv, lead) = (arg_str(identity, "conv_id"), arg_str(identity, "leader_conv_id"));
    !lead.trim().is_empty() && lead.trim() == conv.trim()
}

/// Calls whose answer needs nested group ids: Python's.
pub fn runs_here(name: &str, args: &Value, identity: &Value) -> bool {
    match name {
        "changeset_list" => arg_str(args, "group_id").trim().is_empty(),
        "changeset_archive" => arg_str(args, "group_id").trim().is_empty() && !leads(identity),
        _ => true,
    }
}

/// `_program_of`: `file`, or the program an editor entry changed.
fn program_of(entry: &Value) -> String {
    if entry["op"] != "editor" {
        return "file".into();
    }
    let program = if entry["editor"].is_object() { entry["editor"]["program"].clone() } else { Value::Null };
    if truthy(&program) {
        return pystr(&program);
    }
    let slot = entry.get("path").filter(|p| truthy(p)).map(pystr).unwrap_or_default();
    match slot.trim().split_once("://") {
        None => "file".into(),
        Some(("", _)) => "uefn".into(),
        Some((program, _)) => program.into(),
    }
}

/// `_summary`: one run as `changeset_list` shows it.
pub fn summary(run: &Value) -> Value {
    let empty = Vec::new();
    let entries = run["entries"].as_array().unwrap_or(&empty);
    let ok = |e: &&Value| e.get("outcome").is_none_or(|o| o == "ok");
    let applied: Vec<&Value> = entries.iter().filter(ok).collect();
    let editor: Vec<&Value> = applied.iter().copied().filter(|e| e["op"] == "editor").collect();
    let files: BTreeSet<String> = applied.iter().filter(|e| e["op"] != "editor").map(|e| pystr(&e["path"])).collect();
    let mut programs = Map::new();
    for entry in &applied {
        let count = programs.get(&program_of(entry)).and_then(Value::as_i64).unwrap_or(0);
        programs.insert(program_of(entry), json!(count + 1));
    }
    let get = |key: &str, default: Value| run.get(key).cloned().unwrap_or(default);
    let archived = run.get("archived").is_some_and(truthy);
    json!({
        "run_id": get("run_id", json!("")),
        "conv_id": get("conv_id", json!("")),
        "ducky_name": get("ducky_name", json!("")),
        "model": get("model", json!("")),
        "coding_agent": get("coding_agent", json!("")),
        "group_id": get("group_id", json!("")),
        "source": get("source", json!("")),
        "reverts_run_id": run.get("reverts_run_id").filter(|v| truthy(v)).cloned().unwrap_or(json!("")),
        "status": get("status", json!("")),
        "archived": archived,
        "revert_locked": archived,
        "started": get("started", json!(0.0)),
        "ended": get("ended", Value::Null),
        "lane": get("lane", Value::Null),
        "programs": programs,
        "files": files,
        "entries": entries.len(),
        "editor_changes": editor.len(),
        "editor_manual": editor.iter().filter(|e| e["editor"]["revertable"] != "auto").count(),
        "blocked": entries.len() - applied.len(),
        "conflicts": entries.iter().filter(|e| e.get("conflict").is_some_and(truthy)).count(),
        "out_of_lane": entries.iter().filter(|e| e["in_lane"] == Value::Bool(false)).count(),
    })
}

/// `_archived_filter`.
fn archived_filter(value: &str) -> Result<Option<bool>, String> {
    match value.trim().to_lowercase().as_str() {
        "" | "all" | "both" => Ok(None),
        "1" | "true" | "yes" | "archived" => Ok(Some(true)),
        "0" | "false" | "no" | "live" | "active" => Ok(Some(false)),
        _ => Err("archived must be all, live, or archived".into()),
    }
}

/// The journal and project root a call reads (`_journal`, `_project_root`), then `work`
/// off the async workers (the ledger waits on the store).
async fn with_journal(identity: &Value, work: impl FnOnce(&Writing, &Ledger) -> Result<Value, String> + Send + 'static) -> Result<Value, String> {
    let writing = Writing::of(identity).await?;
    let journal: Arc<Ledger> = writing.writer.journal.clone().ok_or("The change journal is disabled (Settings → Agent → Change journal).")?;
    if writing.writer.root.as_os_str().is_empty() {
        return Err("No UEFN project root configured.".into());
    }
    tokio::task::spawn_blocking(move || work(&writing, &journal)).await.map_err(|stopped| stopped.to_string())?
}

/// `require_revert_allowed` without the nested-group leader rule (those calls pass through).
fn require_allowed(writing: &Writing, run: &Value) -> Result<(), String> {
    let Some(ctx) = &writing.ctx else { return Ok(()) };
    if !ctx.conv_id.is_empty() && run["conv_id"] == ctx.conv_id.as_str() {
        return Ok(());
    }
    Err(format!(
        "Only the chat that made these changes, its group leader (or the lead of a team its group is nested in), or the user can revert run {}. Ask the leader in the group chat.",
        pyrepr(&run.get("run_id").map(pystr).unwrap_or_default())
    ))
}

pub async fn changeset_list(args: Value, identity: Value) -> Value {
    let pretty = arg_bool(&args, "pretty");
    let out = async {
        let limit = if args.get("limit").is_some() { arg_int(&args, "limit")? } else { 20 };
        let archived = archived_filter(&args.get("archived").map(pystr).unwrap_or_else(|| "all".into()))?;
        let conv_id = arg_str(&args, "conv_id").trim().to_string();
        let runs = with_journal(&identity, move |writing, journal| {
            let runs = journal.list_runs(&writing.writer.root, &conv_id, &[], limit.clamp(1, 200) as usize, archived, false)?;
            Ok(json!({"ok": true, "runs": runs.iter().map(summary).collect::<Vec<_>>()}))
        });
        runs.await.map(|v| tool_json(&v, pretty))
    };
    answer("changeset_list", out.await)
}

pub async fn changeset_contents(args: Value, identity: Value) -> Value {
    let pretty = arg_bool(&args, "pretty");
    let out = async {
        if args.get("seq").is_none() {
            return Err("seq is required".to_string());
        }
        let (run_id, seq) = (arg_str(&args, "run_id").trim().to_string(), arg_int(&args, "seq")?);
        let read = with_journal(&identity, move |writing, journal| journal.entry_contents(&writing.writer.root, &run_id, seq));
        read.await.map(|v| tool_json(&v, pretty))
    };
    answer("changeset_contents", out.await)
}

pub async fn changeset_archive(args: Value, identity: Value) -> Value {
    let pretty = arg_bool(&args, "pretty");
    let archived = args.get("archived").is_none() || arg_bool(&args, "archived");
    let (run_id, conv_id) = (arg_str(&args, "run_id").trim().to_string(), arg_str(&args, "conv_id").trim().to_string());
    let out = with_journal(&identity, move |writing, journal| {
        let root = &writing.writer.root;
        if !run_id.is_empty() {
            require_allowed(writing, &journal.get_run(root, &run_id)?)?;
        } else if writing.ctx.is_some() {
            return Err("Agents may archive one run_id they own. Bulk archive is for the user.".into());
        }
        let mut out = Map::from_iter([("ok".to_string(), json!(true))]);
        if let Value::Object(result) = journal.set_archived(root, &conv_id, &[], &run_id, archived)? {
            out.extend(result);
        }
        Ok(Value::Object(out))
    });
    answer("changeset_archive", out.await.map(|v| tool_json(&v, pretty)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_summary_counts_as_python_does() {
        let run = json!({
            "run_id": "r1", "conv_id": "c1", "status": "done", "started": 5.5, "archived": true,
            "entries": [
                {"seq": 1, "op": "write", "path": "b.txt"},
                {"seq": 2, "op": "write", "path": "a.txt", "conflict": "stale_base", "in_lane": false},
                {"seq": 3, "op": "write", "path": "c.txt", "outcome": "blocked"},
                {"seq": 4, "op": "editor", "path": "blender://cube", "editor": {"revertable": "auto"}},
                {"seq": 5, "op": "editor", "path": "slot", "editor": {"program": "uefn"}},
                {"seq": 6, "op": "editor", "path": "://x"},
            ],
        });
        let got = summary(&run);
        assert_eq!(got["files"], json!(["a.txt", "b.txt"]));
        assert_eq!(got["programs"], json!({"file": 2, "blender": 1, "uefn": 2}));
        assert_eq!(got["programs"].as_object().unwrap().keys().collect::<Vec<_>>(), ["file", "blender", "uefn"]);
        assert_eq!((got["entries"].clone(), got["editor_changes"].clone(), got["editor_manual"].clone()), (json!(6), json!(3), json!(2)));
        assert_eq!((got["blocked"].clone(), got["conflicts"].clone(), got["out_of_lane"].clone()), (json!(1), json!(1), json!(1)));
        assert_eq!((got["revert_locked"].clone(), got["ended"].clone(), got["reverts_run_id"].clone()), (json!(true), Value::Null, json!("")));
        assert_eq!(summary(&json!({}))["started"], json!(0.0));
    }

    #[test]
    fn the_archived_filter_reads_python_words() {
        assert_eq!(archived_filter("Live"), Ok(Some(false)));
        assert_eq!(archived_filter(""), Ok(None));
        assert!(archived_filter("maybe").is_err());
    }

    #[test]
    fn nested_group_calls_pass_through() {
        let lead = json!({"conv_id": "l1", "leader_conv_id": "l1"});
        assert!(!runs_here("changeset_list", &json!({"group_id": "g"}), &json!({})));
        assert!(runs_here("changeset_list", &json!({}), &lead));
        assert!(!runs_here("changeset_archive", &json!({"run_id": "r"}), &lead));
        assert!(runs_here("changeset_archive", &json!({"run_id": "r"}), &json!({"conv_id": "c", "leader_conv_id": "l1"})));
    }
}
