//! The Changes drawer's methods (`frontend/ui_web/changesets_api.py`, reached through
//! `panel_api_project.py`): the change journal's runs of every project, read, archived and
//! cleared as the person; reverted only in the open project, the one the writer reaches.
//! The work is `files::journal::Ledger`'s; this is the adapter.
//!
//! ponytail: the live runs are this backend's (`agent::turn::state::RUNS`). Route these
//! methods here only once agent turns run here too: while turns run in Python, a list
//! would close their open rows as orphans.
//! A closed orphan's chat is healed (`panel_chats::saves::heal_killed_coding_turn`): its
//! page shows the turn as interrupted.

use std::path::PathBuf;
use std::sync::Arc;

use serde_json::{json, Map, Value};

use crate::agent::turn::state::RUNS;
use crate::api::Api;
use crate::files::editor::{Editor, Uefn};
use crate::files::journal::Ledger;
use crate::files::writer::{Writer, SOURCE_USER};
use crate::store::pyjson::{pystr, truthy};
use crate::tools::core::edit::Writing;
use crate::tools::core::REPOS;

type Fields = Map<String, Value>;

const DISABLED: &str = "The change journal is disabled.";
const NO_PROJECT: &str = "No project selected.";
const LIVE_REVERT: &str = "Stop the agent first — this run is still going.";
/// `identity.WRITER_KEYS`: the person's attribution leaves each one empty.
const WRITER_KEYS: [&str; 7] = ["run_id", "conv_id", "profile_id", "ducky_name", "model", "group_id", "coding_agent"];

fn text(args: &Fields, name: &str) -> String {
    args.get(name).filter(|v| !v.is_null()).map(pystr).unwrap_or_default().trim().to_string()
}

fn flag(args: &Fields, name: &str, default: bool) -> bool {
    args.get(name).map_or(default, truthy)
}

/// Python's `int(value)` on an argument.
fn int(value: Option<&Value>, default: i64) -> Result<i64, String> {
    match value {
        None | Some(Value::Null) if default != i64::MIN => Ok(default),
        Some(Value::Bool(b)) => Ok(i64::from(*b)),
        Some(Value::Number(n)) => n.as_i64().or_else(|| n.as_f64().map(|f| f.trunc() as i64)).ok_or_else(|| format!("invalid int: {n}")),
        Some(Value::String(s)) => s.trim().parse().map_err(|_| format!("invalid literal for int() with base 10: '{s}'")),
        other => Err(format!("int() argument must be a string or a number, not {:?}", other.cloned().unwrap_or(Value::Null))),
    }
}

/// The person's pipeline: its project root and the journal, or None when it is off.
struct Open {
    root: PathBuf,
    writer: Arc<Writer>,
    journal: Option<Arc<Ledger>>,
}

async fn open() -> Result<Open, String> {
    let writing = Writing::of(&json!({})).await?;
    let journal = match writing.writer.journal {
        None => None,
        Some(_) => Some(Ledger::new(REPOS.store().await.map_err(|err| err.to_string())?.clone(), tokio::runtime::Handle::current())),
    };
    // A revert reaches UEFN for `.verse` and editor entries, and builds through the app.
    let editor = Uefn::current("").map(|uefn| Arc::new(uefn) as Arc<dyn Editor>);
    let app = crate::bridge::island_host::app().cloned();
    let writer = Arc::new(Writer { editor, app, ..(*writing.writer).clone() });
    Ok(Open { root: writer.root.clone(), writer, journal })
}

/// `journal.group_ids`: the group and those nested in it; none when no group was asked for.
/// ponytail: the same lookup as `tools::core::changesets::group_ids`, which is private there.
async fn group_ids(api: &Api, group_id: &str) -> Vec<String> {
    if group_id.is_empty() {
        return Vec::new();
    }
    let chats = crate::agent::plans::team::all_chats(api).await;
    let roots = crate::api::project_files::lane_roots(api).await.unwrap_or_default();
    let mut ids = vec![group_id.to_string()];
    for id in crate::agent::teams::groups::group_and_nested_ids(&chats, group_id, &roots) {
        if !id.is_empty() && !ids.contains(&id) {
            ids.push(id);
        }
    }
    ids
}

/// `user_writer(tool="changeset_revert")`.
fn person() -> Map<String, Value> {
    let mut out: Map<String, Value> = WRITER_KEYS.iter().map(|k| (k.to_string(), json!(""))).collect();
    out.insert("source".into(), json!(SOURCE_USER));
    out.insert("tool".into(), json!("changeset_revert"));
    out
}

fn live_run_ids() -> Vec<String> {
    RUNS.live_run_ids().into_iter().collect()
}

/// `_refuse_live_run`: the refusal while this run (or its chat) is still going.
fn refuse_live(journal: &Ledger, root: &std::path::Path, run_id: &str) -> Option<Value> {
    if run_id.is_empty() {
        return None;
    }
    let run = journal.get_run(root, run_id).ok()?;
    let conv = pystr(&run["conv_id"]).trim().to_string();
    let live = live_run_ids().iter().any(|id| id == run_id) || (!conv.is_empty() && RUNS.is_running(&conv));
    live.then(|| json!({"ok": false, "run_id": run_id, "reverted": [], "skipped_modified": [], "errors": [LIVE_REVERT]}))
}

async fn blocking<T: Send + 'static>(work: impl FnOnce() -> Result<T, String> + Send + 'static) -> Result<T, String> {
    tokio::task::spawn_blocking(work).await.map_err(|stopped| stopped.to_string())?
}

/// The journal for a call that needs one, with the pipeline it reverts through.
async fn journal() -> Result<(Open, Arc<Ledger>), String> {
    let open = open().await?;
    let journal = open.journal.clone().ok_or(DISABLED)?;
    project(&open)?;
    Ok((open, journal))
}

/// `_project_root`: Python asks for the journal first, then the project.
fn project(open: &Open) -> Result<(), String> {
    if open.root.as_os_str().is_empty() { Err(NO_PROJECT.into()) } else { Ok(()) }
}

pub async fn list_changesets(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let limit = int(args.get("limit"), 50)?.clamp(1, 500) as usize;
    let (conv_id, archived) = (text(&args, "conv_id"), flag(&args, "archived", false));
    let open = open().await?;
    let Some(journal) = open.journal.clone() else { return Ok(json!([])) };
    project(&open)?;
    let groups = group_ids(&api, &text(&args, "group_id")).await;
    let live = live_run_ids();
    let (closed, listed) = blocking(move || {
        // `_close_orphans`: a failed close never fails the list.
        let closed = journal.close_orphan_runs(&open.root, &live).unwrap_or_default();
        Ok((closed, journal.list_all_runs(&open.root, &conv_id, &groups, limit, Some(archived))))
    })
    .await?;
    heal(&api, &closed).await;
    listed.map(Value::from)
}

/// `_close_orphans`' heal: each closed run's chat gets its interrupted row. Errors are
/// ignored, as Python's.
async fn heal(api: &Api, closed: &[Value]) {
    if closed.is_empty() {
        return;
    }
    let (Ok(chats), Ok(who)) = (api.repos.chats().await, api.repos.who().await) else { return };
    for row in closed {
        let _ = crate::panel_chats::saves::heal_killed_coding_turn(chats, &who, &pystr(&row["conv_id"]), &pystr(&row["run_id"])).await;
    }
}

pub async fn get_changeset(_api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let run_id = text(&args, "run_id");
    let (open, journal) = journal().await?;
    blocking(move || journal.find_run(&open.root, &run_id)).await
}

pub async fn get_changeset_entry_contents(_api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let (run_id, seq) = (text(&args, "run_id"), int(args.get("seq"), i64::MIN)?);
    let (open, journal) = journal().await?;
    blocking(move || journal.entry_contents(&open.root, &run_id, seq)).await
}

pub async fn revert_changeset_entry(_api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let (run_id, seq) = (text(&args, "run_id"), int(args.get("seq"), i64::MIN));
    let (force, step) = (flag(&args, "force", false), flag(&args, "step", false));
    let (open, journal) = journal().await?;
    blocking(move || {
        if let Some(refused) = refuse_live(&journal, &open.root, &run_id) {
            return Ok(refused);
        }
        journal.revert_entry(&open.writer, &open.root, &run_id, seq?, force, &person(), step)
    })
    .await
}

pub async fn revert_changeset(_api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let (run_id, program, force) = (text(&args, "run_id"), text(&args, "program"), flag(&args, "force", false));
    let (open, journal) = journal().await?;
    blocking(move || {
        if let Some(refused) = refuse_live(&journal, &open.root, &run_id) {
            return Ok(refused);
        }
        journal.revert_run(&open.writer, &open.root, &run_id, force, &person(), &program)
    })
    .await
}

pub async fn archive_changesets(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let (conv_id, run_id, archived) = (text(&args, "conv_id"), text(&args, "run_id"), flag(&args, "archived", true));
    let (open, journal) = journal().await?;
    let groups = group_ids(&api, &text(&args, "group_id")).await;
    blocking(move || journal.set_archived_everywhere(&open.root, &conv_id, &groups, &run_id, archived)).await
}

pub async fn delete_changeset_entries(_api: Arc<Api>, args: Fields) -> Result<Value, String> {
    // Python passes `run_id` on untrimmed here.
    let run_id = args.get("run_id").map(pystr).unwrap_or_default();
    let seqs = args.get("seqs").and_then(Value::as_array).cloned().unwrap_or_default();
    let seqs = seqs.iter().map(|s| int(Some(s), i64::MIN)).collect::<Result<Vec<i64>, String>>()?;
    let (open, journal) = journal().await?;
    blocking(move || journal.delete_entries(&open.root, &run_id, &seqs)).await
}

pub async fn clear_changesets(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let (conv_id, run_id, archived_only) = (text(&args, "conv_id"), text(&args, "run_id"), flag(&args, "archived_only", false));
    let (open, journal) = journal().await?;
    let groups = group_ids(&api, &text(&args, "group_id")).await;
    blocking(move || journal.delete_runs_everywhere(&open.root, &conv_id, &groups, &run_id, archived_only)).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ints_read_as_python_reads_them() {
        assert_eq!(int(None, 50), Ok(50));
        assert_eq!(int(Some(&json!("7")), 50), Ok(7));
        assert_eq!(int(Some(&json!(true)), 0), Ok(1));
        assert!(int(None, i64::MIN).is_err());
        assert!(int(Some(&json!("x")), 0).is_err());
    }

    #[test]
    fn the_person_signs_a_revert_with_empty_writer_keys() {
        let me = person();
        assert_eq!((me["source"].clone(), me["tool"].clone(), me["conv_id"].clone()), (json!("user"), json!("changeset_revert"), json!("")));
        assert_eq!(me.len(), WRITER_KEYS.len() + 2);
    }
}
