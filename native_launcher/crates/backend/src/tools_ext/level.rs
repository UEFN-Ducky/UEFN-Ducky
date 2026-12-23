//! `uefn/level_viewport.py`'s tools not in `tools_uefn/simple.rs` (it has the two plain
//! reads, `get_project_info` and `get_level_info`): Unreal Revision Control's push and pull
//! with their Lore checks (`verse_editor/lore.rs`).

use std::collections::HashMap;
use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};

use crate::bridge::listener::{listener, BridgeError};
use crate::store::pyjson::{pystr, truthy};
use crate::tools::core::{answer, arg_bool, tool_json};
use crate::tools::Run;
use crate::tools_uefn::spec::{coerce, Arg, Ty};
use crate::verse_editor::lore;

pub fn tools() -> HashMap<&'static str, Run> {
    HashMap::from([
        ("revision_push", (|args, who| Box::pin(revision_push(args, who))) as Run),
        ("revision_pull", |args, who| Box::pin(revision_pull(args, who))),
    ])
}

/// `_REVISION_TIMEOUT`: saving, checking in and syncing run on the editor thread.
const REVISION_TIMEOUT_S: f64 = 180.0;
const CHECK_IN_RETRIES: usize = 2;
const CHECK_IN_RETRY_WAIT: Duration = Duration::from_secs(3);
/// `lore_cli`'s default per-call limit.
const LORE_S: f64 = 60.0;
/// How long a push waits for the clean-up a Verse move or delete left running.
const TIDY_WAIT: Duration = Duration::from_secs(30);
const TIDY_BUSY: &str = "Source control is still tidying up after the last move. Try again in a minute.";

/// None once the island's clean-up has ended (waiting up to `limit`), else the answer that
/// says so: a check-in made halfway through it fails to hash the files it drops.
fn tidied(root: &str, limit: Duration) -> Option<Value> {
    (!crate::files::editor::wait_lore_tidy(Path::new(root), limit)).then(|| failure(TIDY_BUSY))
}

const RESOLVE_STEPS: &str = "in the \"Conflict Resolution\" tab (\"Résolution des conflits\", next to Details) the person picks \"Keep All Current\" (\"Tout ce qui est actuel\": this PC's version) or \"Take All Incoming\" (\"Tout ce qui est entrant\": the other PC's), or \"Resolve in VS Code\" (\"Résoudre dans VS Code\") per file, then clicks \"Resolve Conflict\" (\"Résoudre conflit\"); then push (revision_push).";

fn conflict_dialog_hint() -> String {
    format!("UEFN is showing its \"Conflicting Changes\" dialog (\"Modifications en conflit\") and is blocked until the person acts; never press it. The person clicks \"Review Conflicts\" (\"Examiner les conflits\"), then {RESOLVE_STEPS}")
}

/// An answer built in Python's key order.
fn obj(pairs: Vec<(&str, Value)>) -> Map<String, Value> {
    pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect()
}

/// `{"ok": ok, **head, **_remote_state(state), **rest}`, in that order.
fn remote_answer(ok: bool, head: Vec<(&str, Value)>, state: &Value, rest: Vec<(&str, Value)>) -> Value {
    let mut out = obj(vec![("ok", ok.into())]);
    out.extend(obj(head));
    for key in ["in_sync", "behind", "ahead"] {
        out.insert(key.into(), state.get(key).cloned().unwrap_or(Value::Null));
    }
    out.extend(obj(rest));
    Value::Object(out)
}

fn with_remote(ok: bool, state: &Value, rest: Vec<(&str, Value)>) -> Value {
    remote_answer(ok, vec![], state, rest)
}

fn failure(error: impl Into<String>) -> Value {
    json!({"ok": false, "error": error.into()})
}

fn text_of(value: &Value, key: &str) -> String {
    if truthy(&value[key]) { pystr(&value[key]) } else { String::new() }
}

fn paths_of(value: &Value) -> Vec<String> {
    value["paths"].as_array().into_iter().flatten().map(pystr).collect()
}

async fn send(identity: &Value, command: &str, params: Value, timeout: f64) -> Result<Value, BridgeError> {
    listener().send_as(identity, command, &params, timeout).await
}

/// `_island_root`: the island UEFN has open (Lore must read the repository it checks in to).
async fn island_root(identity: &Value) -> Result<String, String> {
    let status = send(identity, "revision_status", json!({}), crate::bridge::listener::REQUEST_TIMEOUT_S).await.map_err(|e| e.message().to_string())?;
    let island = text_of(&status, "island");
    Ok(if island.is_empty() { island } else { island.replace('/', "\\").trim_end_matches('\\').to_string() })
}

fn rel(root: &str, path: &str) -> String {
    let base = format!("{}/", root.replace('\\', "/").trim_end_matches('/'));
    if path.to_lowercase().starts_with(&base.to_lowercase()) { path[base.len()..].to_string() } else { path.rsplit('/').next().unwrap_or(path).to_string() }
}

/// `island_locks.locked_files`: `[{file, owner}]` another PC holds; [] when unknown.
async fn locked_files(island: &str, paths: &[String]) -> Vec<Value> {
    let Some(api) = crate::bridge::island_host::app() else { return Vec::new() };
    let locks = crate::verse_editor::island_watch::others_locks(api, island).await;
    let Some(locks) = locks.as_object().filter(|l| !l.is_empty()) else { return Vec::new() };
    paths
        .iter()
        .filter_map(|path| locks.get(&crate::verse_editor::island_watch::norm_path(path)).map(|owner| json!({"file": path, "owner": pystr(owner)})))
        .collect()
}

/// UEFN's popups on screen (Windows; elsewhere none yet).
async fn uefn_popups() -> Vec<Map<String, Value>> {
    #[cfg(windows)]
    {
        tokio::task::spawn_blocking(crate::tools_window::popups::list_uefn_popups).await.unwrap_or_default()
    }
    #[cfg(not(windows))]
    {
        Vec::new()
    }
}

/// `uefn_popups.blocked_call_hint`. ponytail: only native modals (`blocking`) are named; the
/// "dialog while a command sits in a window" case and the Mac wording stay Python's.
async fn blocked_call_hint() -> String {
    let titles: Vec<String> = uefn_popups().await.iter().filter(|p| p.get("blocking").is_some_and(truthy)).map(|p| pystr(p.get("title").unwrap_or(&Value::Null))).collect();
    let act = "call `uefn_popups` (a capture with its buttons numbered; `uefn_window_capture` for any other UEFN window), pick the button, then `uefn_popup_press(hwnd, n)`. Do not wait it out or retry the call first.";
    if titles.is_empty() {
        format!("UEFN may be behind a popup: {act}")
    } else {
        let names: Vec<String> = titles.iter().take(3).map(|t| format!("'{t}'")).collect();
        format!("UEFN is showing a popup that holds the editor ({}): {act}", names.join(", "))
    }
}

async fn conflict_dialog_open() -> bool {
    uefn_popups().await.iter().any(|p| crate::tools_window::popups::is_conflict_title(&pystr(p.get("title").unwrap_or(&Value::Null))))
}

/// `_counted`: the anonymous usage count of one push or pull (outcome words only).
async fn counted(op: &str, started: Instant, out: Value) -> Value {
    if let Some(api) = crate::bridge::island_host::app() {
        crate::api::usage_events::revision(api, op, &out, started.elapsed().as_secs_f64()).await;
    }
    out
}

const DESCRIPTION: Arg = Arg { name: "description", ty: Ty::Str, nullable: false, default: None };
const FORCE: Arg = Arg { name: "force", ty: Ty::Bool, nullable: false, default: Some("false") };
const BOTH: Arg = Arg { name: "allow_both_changed", ty: Ty::Bool, nullable: false, default: Some("false") };

async fn revision_push(args: Value, identity: Value) -> Value {
    let pretty = arg_bool(&args, "pretty");
    let out = async {
        let description = pystr(&coerce(&DESCRIPTION, args.get("description"))?);
        if description.trim().is_empty() {
            return Ok(tool_json(&failure("description is required (the check-in message)"), pretty));
        }
        let started = Instant::now();
        let done = push(&identity, &description).await?;
        Ok(tool_json(&counted("push", started, done).await, pretty))
    };
    answer("revision_push", out.await)
}

async fn check_in(identity: &Value, files: Vec<String>, description: &str) -> Result<Value, BridgeError> {
    send(identity, "revision_check_in", json!({"files": files, "description": description}), REVISION_TIMEOUT_S).await
}

/// `_push`.
async fn push(identity: &Value, description: &str) -> Result<Value, String> {
    let root = island_root(identity).await?;
    if root.is_empty() {
        return Ok(failure("UEFN has no island open"));
    }
    let island = root.clone();
    if let Some(busy) = tokio::task::spawn_blocking(move || tidied(&island, TIDY_WAIT)).await.unwrap_or_default() {
        return Ok(busy);
    }
    let before = lore::repo_state(&root, LORE_S).await;
    if truthy(&before["ok"]) && truthy(&before["behind"]) {
        return Ok(with_remote(false, &before, vec![("error", "the remote has changes this island doesn't have: pull them first (revision_pull), then push".into())]));
    }
    let pending = lore::pending_paths(&root, LORE_S).await;
    if !truthy(&pending["ok"]) {
        let error = text_of(&pending, "error");
        return Ok(failure(if error.is_empty() { "could not list pending files".to_string() } else { error }));
    }
    let paths = paths_of(&pending);
    let listed = paths.clone();
    let marked: Vec<String> = tokio::task::spawn_blocking(move || lore::conflict_marked(&listed)).await.unwrap_or_default().iter().map(|p| rel(&root, p)).collect();
    if let Some(first) = marked.first() {
        let error = format!("{first} still has conflict markers from a merge: resolve it (UEFN's Conflict resolution tab or VS Code) before pushing");
        return Ok(Value::Object(obj(vec![("ok", false.into()), ("conflict_markers", json!(marked)), ("error", error.into())])));
    }
    let locked = locked_files(&root, &paths).await;
    if let Some(first) = locked.first() {
        let file = pystr(&first["file"]);
        let owner = text_of(first, "owner");
        let error = format!(
            "{} is being edited on the other PC by {}: wait until they push it, pull, then push again",
            file.rsplit('/').next().unwrap_or(&file),
            if owner.is_empty() { "someone else" } else { &owner }
        );
        return Ok(Value::Object(obj(vec![("ok", false.into()), ("locked_by_other", json!(locked)), ("error", error.into())])));
    }
    let checked = async {
        let mut result = check_in(identity, paths, description).await?;
        let saved = result["saved"].as_array().cloned().unwrap_or_default();
        // Right after a save UEFN still backs it up on its personal branch, and a check-in
        // made then fails with no message; the same one passes seconds later.
        for _ in 0..(if saved.is_empty() { 1 } else { CHECK_IN_RETRIES }) {
            if truthy(&result["ok"]) || !truthy(&result["targets"]) {
                break;
            }
            tokio::time::sleep(CHECK_IN_RETRY_WAIT).await;
            let targets = result["targets"].as_array().into_iter().flatten().map(pystr).collect();
            result = check_in(identity, targets, description).await?;
        }
        Ok::<_, BridgeError>((result, saved.len()))
    };
    let (result, saved) = match checked.await {
        // A conflict dialog (or any popup) holds the editor: name it, never wait it out.
        Ok(done) => done,
        Err(BridgeError::Timeout(msg)) => return Ok(failure(format!("{msg} {}", blocked_call_hint().await))),
        Err(err) => return Err(err.message().to_string()),
    };
    let state = lore::repo_state(&root, LORE_S).await;
    crate::bridge::island_host::wake();
    let checked_in = result["checked_in"].as_array().map_or(0, Vec::len);
    let error = [text_of(&result, "error"), text_of(&state, "error")].into_iter().find(|e| !e.is_empty()).unwrap_or_default();
    Ok(remote_answer(truthy(&result["ok"]), vec![("checked_in", checked_in.into()), ("saved", saved.into())], &state, vec![("error", error.into())]))
}

async fn revision_pull(args: Value, identity: Value) -> Value {
    let pretty = arg_bool(&args, "pretty");
    let out = async {
        let force = coerce(&FORCE, args.get("force"))? == json!(true);
        let both = coerce(&BOTH, args.get("allow_both_changed"))? == json!(true);
        let started = Instant::now();
        let done = pull(&identity, force, both).await?;
        Ok(tool_json(&counted("pull", started, done).await, pretty))
    };
    answer("revision_pull", out.await)
}

/// `_pull`.
async fn pull(identity: &Value, force: bool, allow_both_changed: bool) -> Result<Value, String> {
    let root = island_root(identity).await?;
    if root.is_empty() {
        return Ok(failure("UEFN has no island open"));
    }
    let before = lore::repo_state(&root, LORE_S).await;
    if !truthy(&before["ok"]) {
        let error = text_of(&before, "error");
        return Ok(failure(if error.is_empty() { "could not read the repository".to_string() } else { error }));
    }
    if !truthy(&before["behind"]) {
        return Ok(remote_answer(true, vec![("up_to_date", true.into())], &before, vec![]));
    }
    // A file changed both here and on the other PC: never let the pull pick a side unasked.
    let both = lore::overlap(&root, Some(before.clone()), LORE_S).await;
    let files: Vec<Value> = both["files"].as_array().cloned().unwrap_or_default();
    let both_changed: Vec<Value> = files.iter().map(|f| json!({"rel": f["rel"], "local": f["local"], "remote": f["remote"]})).collect();
    if !allow_both_changed && !truthy(&both["ok"]) {
        return Ok(failure(format!(
            "could not check which files changed on both PCs ({}): tell the person, pull with allow_both_changed=true only if they agree",
            pystr(&both["error"])
        )));
    }
    if !allow_both_changed && !both_changed.is_empty() {
        let names: Vec<String> = both_changed.iter().take(3).map(|f| pystr(&f["rel"])).collect();
        let mut joined = names.join(", ");
        if both_changed.len() > 3 {
            joined.push_str(" …");
        }
        let n = both_changed.len();
        let error = format!(
            "{n} file{} changed on both PCs ({joined}): nothing was pulled. Ask the person what to do with each: keep this PC's version, take the other PC's, or merge by hand; then pull with allow_both_changed=true",
            if n != 1 { "s" } else { "" }
        );
        return Ok(Value::Object(obj(vec![("ok", false.into()), ("both_changed", json!(both_changed)), ("error", error.into())])));
    }
    let result = match send(identity, "revision_sync", json!({"force": force}), REVISION_TIMEOUT_S).await {
        Ok(result) => result,
        Err(err) => failure(err.message()),
    };
    // A merged file makes UEFN ask the person in a modal dialog; the sync waits on it.
    if !truthy(&result["ok"]) && !truthy(&result["needs_save"]) && conflict_dialog_open().await {
        return Ok(Value::Object(obj(vec![("ok", false.into()), ("conflict_dialog", true.into()), ("both_changed", json!(both_changed)), ("hint", conflict_dialog_hint().into())])));
    }
    if truthy(&result["needs_save"]) {
        let error = "UEFN has unsaved changes: ask the person to push them first (revision_push) or to pull anyway (force=true, the map is then not reloaded)";
        return Ok(Value::Object(obj(vec![("ok", false.into()), ("needs_save", result["needs_save"].clone()), ("error", error.into())])));
    }
    let after = lore::repo_state(&root, LORE_S).await;
    crate::bridge::island_host::wake();
    let error = [text_of(&result, "error"), text_of(&after, "error")].into_iter().find(|e| !e.is_empty()).unwrap_or_default();
    let mut out = obj(vec![("ok", truthy(&result["ok"]).into()), ("reloaded", truthy(&result["reloaded"]).into()), ("seconds", result.get("seconds").cloned().unwrap_or(Value::Null))]);
    for key in ["in_sync", "behind", "ahead"] {
        out.insert(key.into(), after.get(key).cloned().unwrap_or(Value::Null));
    }
    out.insert("error".into(), error.into());
    if !both_changed.is_empty() {
        out.insert("both_changed".into(), json!(both_changed));
        out.extend(conflicts(identity, &files).await);
    }
    Ok(Value::Object(out))
}

/// `_conflicts`: after a forced pull over files changed on both PCs, which ones UEFN marks.
async fn conflicts(identity: &Value, files: &[Value]) -> Map<String, Value> {
    let paths: Vec<Value> = files.iter().map(|f| f["path"].clone()).collect();
    let (marked, error): (Vec<String>, String) = match send(identity, "revision_conflicts", json!({"paths": paths}), 60.0).await {
        Ok(res) => (res["conflicted"].as_array().into_iter().flatten().map(|p| pystr(p).replace('\\', "/").to_lowercase()).collect(), text_of(&res, "error")),
        Err(err) => (Vec::new(), err.message().to_string()),
    };
    let conflicted: Vec<Value> = files.iter().filter(|f| marked.contains(&pystr(&f["path"]).to_lowercase())).map(|f| f["rel"].clone()).collect();
    let hint = if !conflicted.is_empty() {
        format!("UEFN marks these files conflicted: {RESOLVE_STEPS}")
    } else {
        format!(
            "UEFN marks none of them conflicted{}: have the person check each file kept both PCs' changes before pushing (a text file Lore merged has <<<<<<< / >>>>>>> markers to resolve, and ~base/~mine/~theirs copies beside it).",
            if error.is_empty() { String::new() } else { format!(" (could not ask: {error})") }
        )
    };
    obj(vec![("conflicted", json!(conflicted)), ("hint", hint.into())])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pending_path_is_named_inside_the_island() {
        assert_eq!(rel("C:\\Isle\\", "c:/isle/Content/Verse/a.verse"), "Content/Verse/a.verse");
        assert_eq!(rel("C:\\Isle", "D:/other/b.verse"), "b.verse");
    }

    #[test]
    #[allow(clippy::disallowed_methods)]
    fn a_check_in_waits_for_a_running_clean_up_and_goes_on_when_it_ends() {
        use crate::files::editor::{drop_lore_orphans_with, tests::StuckLore, Lore};
        let root = std::env::temp_dir().join(format!("ducky-level-tidy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".lore")).unwrap();
        let (lore, let_go) = StuckLore::stuck();
        assert!(drop_lore_orphans_with(&root, &["Content/Verse/A".into()], Some(lore.clone() as Lore)));
        lore.wait_called();
        // UEFN names the island with backslashes and no trailing one.
        let plain = root.to_string_lossy().into_owned();
        let island = if cfg!(windows) { plain.replace('/', "\\").trim_end_matches('\\').to_string() } else { plain };
        assert_eq!(tidied(&island, Duration::from_millis(50)), Some(failure(TIDY_BUSY)));
        let started = Instant::now();
        let ends = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            drop(let_go);
        });
        assert_eq!(tidied(&island, Duration::from_secs(5)), None);
        assert!(started.elapsed() >= Duration::from_millis(150), "it waited for the clean-up");
        ends.join().unwrap();
        assert_eq!(tidied(&island, Duration::ZERO), None, "nothing running: no wait");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_remote_state_rides_between_ok_and_the_rest() {
        let out = with_remote(false, &json!({"behind": true, "in_sync": false, "ahead": false, "x": 1}), vec![("error", "e".into())]);
        let keys: Vec<&String> = out.as_object().unwrap().keys().collect();
        assert_eq!(keys, ["ok", "in_sync", "behind", "ahead", "error"]);
    }
}
