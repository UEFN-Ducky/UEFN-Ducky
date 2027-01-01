//! The agent tools on the pipeline's own code (`system.py`, `changesets.py`):
//! `workspace_move_file`, `workspace_delete_file` (to the undo trash; `.verse` through
//! UEFN's VerseToolset when it has the island open), `changeset_revert` (editor entries
//! through the listener or their program's plugin) and `changeset_export`; and the
//! custom Verse template tools ([`verse_templates`]).
//!
//! ponytail: `require_revert_allowed` without the nested-group leader rule
//! (`group_and_nested_ids` has no Rust port); a leader's revert of a member's run is refused here.

use std::collections::HashMap;
use std::sync::Arc;

use serde_json::{json, Map, Value};

use super::editor::{Editor, Uefn};
use super::ignore::require_ai_path_operation;
use super::journal::Ledger;
use super::paths::{island_root, pyrepr, real_path, rel_from_root};
use super::project_ops::Ops;
use super::verse_templates;
use super::writer::{self, Decision, WriteError, Writer};
use crate::api::project_paths::has_uefnproject;
use crate::store::pyjson::{pystr, truthy};
use crate::tools::core::edit::{path_arg, Writing};
use crate::tools::core::{answer, arg_bool, arg_int, arg_str, tool_json, REPOS};
use crate::tools::Run;

const WRITER_KEYS: [&str; 7] = ["run_id", "conv_id", "profile_id", "ducky_name", "model", "group_id", "coding_agent"];
const JOURNAL_OFF: &str = "The change journal is disabled (Settings → Agent → Change journal).";
const NO_ROOT: &str = "No UEFN project root configured.";

pub fn tools() -> HashMap<&'static str, Run> {
    HashMap::from([
        ("workspace_move_file", (|args, who| Box::pin(workspace_move_file(args, who))) as Run),
        ("workspace_delete_file", |args, who| Box::pin(workspace_delete_file(args, who))),
        ("changeset_revert", |args, who| Box::pin(changeset_revert(args, who))),
        ("changeset_export", |args, who| Box::pin(changeset_export(args, who))),
        ("ducky_verse_template_list", |args, who| Box::pin(verse_templates::ducky_verse_template_list(args, who))),
        ("ducky_verse_template_get", |args, who| Box::pin(verse_templates::ducky_verse_template_get(args, who))),
        ("ducky_verse_template_save", |args, who| Box::pin(verse_templates::ducky_verse_template_save(args, who))),
        ("ducky_verse_template_delete", |args, who| Box::pin(verse_templates::ducky_verse_template_delete(args, who))),
        ("ducky_verse_template_apply", |args, who| Box::pin(verse_templates::ducky_verse_template_apply(args, who))),
    ])
}

/// One call's pipeline, with UEFN as the editor, and who the journal credits.
pub(super) struct Call {
    writing: Writing,
    writer: Arc<Writer>,
    meta: Map<String, Value>,
}

impl Call {
    pub(super) async fn of(identity: &Value, tool: &str) -> Result<Call, String> {
        let writing = Writing::of(identity).await?;
        let conv = writing.ctx.as_ref().map(|ctx| ctx.conv_id.clone()).unwrap_or_default();
        let editor = Uefn::current(&conv).map(|uefn| Arc::new(uefn) as Arc<dyn Editor>);
        let app = crate::bridge::island_host::app().cloned();
        let writer = Arc::new(Writer { editor, app, ..(*writing.writer).clone() });
        let meta = current_writer(&writing, identity, tool);
        Ok(Call { writing, writer, meta })
    }

    pub(super) fn ops(&self) -> Ops<'_> {
        let folder = !has_uefnproject(&island_root(&self.writer.root));
        Ops::new(&self.writer, folder, self.writing.ctx.clone()).with_meta(self.meta.clone())
    }

    /// `ops` of the root that holds `full`: the open project, or another root the write tools
    /// reach (another project, this chat's own sandbox). Dec 11 2026: a sandbox file could be
    /// written but not deleted ("Outside the open project, so read-only here").
    pub(super) fn ops_for(&self, full: &std::path::Path) -> Ops<'_> {
        let ops = self.ops();
        if ops.rel_in(full).is_some() {
            return ops;
        }
        let real = real_path(full);
        match self.writer.other_roots.iter().find(|root| rel_from_root(&real, &real_path(root)).is_some()) {
            Some(root) => Ops::at(&self.writer, root, self.writing.ctx.clone()).with_meta(self.meta.clone()),
            None => ops,
        }
    }
}

fn field(identity: &Value, name: &str) -> String {
    identity.get(name).filter(|v| truthy(v)).map(pystr).unwrap_or_default().trim().to_string()
}

/// `identity.current_writer(tool=...)`.
fn current_writer(writing: &Writing, identity: &Value, tool: &str) -> Map<String, Value> {
    let mut out = Map::new();
    out.insert("source".into(), json!(if writing.ctx.is_some() { writer::SOURCE_AGENT } else { writer::SOURCE_USER }));
    for key in WRITER_KEYS {
        let value = match (key, &writing.ctx) {
            (_, None) => String::new(),
            ("coding_agent", Some(ctx)) => ctx.coding_agent.clone(),
            _ => field(identity, key),
        };
        out.insert(key.into(), json!(value));
    }
    out.insert("tool".into(), json!(tool));
    out
}

async fn blocking<T: Send + 'static>(work: impl FnOnce() -> Result<T, String> + Send + 'static) -> Result<T, String> {
    crate::bridge::stuck_watch::blocking(work).await.map_err(|stopped| stopped.to_string())?
}

fn allowed(decision: Result<Decision, WriteError>) -> Result<(), String> {
    match decision {
        Ok(d) if d.allow => Ok(()),
        Ok(d) => Err(if d.reason.is_empty() { d.hint } else { d.reason }),
        Err(err) => Err(err.to_string()),
    }
}

fn split(rel: &str) -> (String, String) {
    match rel.rsplit_once('/') {
        Some((parent, name)) => (parent.to_string(), name.to_string()),
        None => (String::new(), rel.to_string()),
    }
}

fn joined(parent: &str, name: &str) -> String {
    if parent.is_empty() { name.to_string() } else { format!("{parent}/{name}") }
}

fn rel_in(ops: &Ops, full: &std::path::Path) -> Result<String, String> {
    let rel = ops.rel_in(full).ok_or_else(|| format!("Outside the open project, so read-only here: {}.", full.display()))?;
    Ok(if rel.is_empty() { ".".into() } else { rel })
}

pub async fn workspace_move_file(args: Value, identity: Value) -> Value {
    let pretty = arg_bool(&args, "pretty");
    let out = async {
        let norm = |name: &str| arg_str(&args, name).trim().replace('\\', "/").trim_matches('/').to_string();
        let (src, dst) = (norm("source"), norm("destination"));
        if src.is_empty() || dst.is_empty() {
            return Err("source and destination are required".to_string());
        }
        let call = Call::of(&identity, "workspace_move_file").await?;
        blocking(move || {
            let (access, writer) = (&call.writing.access, &call.writer);
            let (full_src, full_dst) = (access.resolve(&src)?, access.resolve(&dst)?);
            require_ai_path_operation(&writer.ignore, &writer.protected, &full_src, Some(&full_dst))?;
            let ((src_parent, src_name), (dst_parent, dst_name)) = (split(&src), split(&dst));
            let intermediate = joined(&dst_parent, &src_name);
            let across = src_parent != dst_parent;
            let paths = if across { vec![src.clone(), intermediate.clone(), dst.clone()] } else { vec![src.clone(), dst.clone()] };
            allowed(writer.preflight("move", &paths, "workspace_move_file", call.writing.ctx.clone()))?;
            let ops = call.ops_for(&full_src);
            let (mut path, mut via) = (rel_in(&ops, &full_src)?, Value::Null);
            if across {
                require_ai_path_operation(&writer.ignore, &writer.protected, &full_src, Some(&access.resolve(&intermediate)?))?;
                let into = full_dst.parent().map(|p| p.to_path_buf()).unwrap_or_default();
                let done = ops.relocate(&path, &rel_in(&ops, &into)?, false)?;
                (path, via) = (pystr(&done["path"]), done["via"].clone());
            }
            if src_name != dst_name {
                let done = ops.rename(&path, &dst_name)?;
                path = pystr(&done["path"]);
                if via.is_null() {
                    via = done["via"].clone();
                }
            }
            let mut out = json!({"path": path, "from": src});
            if !via.is_null() {
                out["via"] = via;
            }
            Ok(out)
        })
        .await
    };
    answer("workspace_move_file", out.await.map(|v| tool_json(&v, pretty)))
}

pub async fn workspace_delete_file(args: Value, identity: Value) -> Value {
    let pretty = arg_bool(&args, "pretty");
    let out = async {
        let rel = path_arg(&arg_str(&args, "relative_path"), &arg_str(&args, "path"))?;
        let call = Call::of(&identity, "workspace_delete_file").await?;
        blocking(move || {
            let full = call.writing.access.resolve(&rel)?;
            require_ai_path_operation(&call.writer.ignore, &call.writer.protected, &full, None)?;
            let ops = call.ops_for(&full);
            let done = ops.delete(&rel_in(&ops, &full)?)?;
            let mut out = json!({"path": done["path"], "deleted": true, "restorable": true});
            if !done["via"].is_null() {
                out["via"] = done["via"].clone();
            }
            Ok(out)
        })
        .await
    };
    answer("workspace_delete_file", out.await.map(|v| tool_json(&v, pretty)))
}

/// The ledger a changeset call reads, as [`Writing::of`] builds it.
async fn ledger(call: &Call) -> Result<Arc<Ledger>, String> {
    if call.writer.journal.is_none() {
        return Err(JOURNAL_OFF.into());
    }
    if call.writer.root.as_os_str().is_empty() {
        return Err(NO_ROOT.into());
    }
    let store = REPOS.store().await.map_err(|err| err.to_string())?.clone();
    Ok(Ledger::new(store, tokio::runtime::Handle::current()))
}

/// `require_revert_allowed`: the chat that made the run, or the person.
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

pub async fn changeset_revert(args: Value, identity: Value) -> Value {
    let pretty = arg_bool(&args, "pretty");
    let out = async {
        let seq = if args.get("seq").is_some() { arg_int(&args, "seq")? } else { 0 };
        let (force, step) = (arg_bool(&args, "force"), arg_bool(&args, "step"));
        let (run_id, program) = (arg_str(&args, "run_id").trim().to_string(), arg_str(&args, "program"));
        let call = Call::of(&identity, "changeset_revert").await?;
        let journal = ledger(&call).await?;
        blocking(move || {
            let root = call.writer.root.clone();
            require_allowed(&call.writing, &journal.get_run(&root, &run_id)?)?;
            let mut result = if seq > 0 {
                journal.revert_entry(&call.writer, &root, &run_id, seq, force, &call.meta, step)?
            } else {
                journal.revert_run(&call.writer, &root, &run_id, force, &call.meta, &program)?
            };
            if !force && result["skipped_modified"].as_array().is_some_and(|s| !s.is_empty()) {
                result["next"] = json!("Some files changed since this run; re-run with force=true to restore them anyway.");
            }
            Ok(result)
        })
        .await
    };
    answer("changeset_revert", out.await.map(|v| tool_json(&v, pretty)))
}

pub async fn changeset_export(args: Value, identity: Value) -> Value {
    let pretty = arg_bool(&args, "pretty");
    let out = async {
        let run_id = arg_str(&args, "run_id").trim().to_string();
        let call = Call::of(&identity, "changeset_export").await?;
        let journal = ledger(&call).await?;
        blocking(move || journal.export_run(&call.writer.root, &run_id)).await
    };
    answer("changeset_export", out.await.map(|v| tool_json(&v, pretty)))
}
