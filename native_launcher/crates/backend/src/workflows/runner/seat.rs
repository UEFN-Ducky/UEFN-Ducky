//! What the Agent and Finish steps ask of the chats (`runner.py`'s `_post_to_chat`,
//! `_ensure_pipeline_group`, `_existing_pipeline_ducky`, `_create_pipeline_ducky`,
//! `_seat_agent_cluster` and `_run_message_and_wait`), answered by the Rust chat and team
//! code directly rather than by panel methods nobody else calls.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::{artifacts, Fields};
use crate::agent::plans::team::chat;
use crate::agent::turn::agents;
use crate::agent::turn::run::{BoxFuture, Cancel};
use crate::agent::turn::state::RUNS;
use crate::agent_host::run_folders;
use crate::api::Api;
use crate::store::pyjson::{pystr, truthy};
use crate::tools::panel::permission::{note_started_by, Kv, Rows};

fn s(v: &Value, name: &str) -> String {
    v.get(name).filter(|x| !x.is_null()).map(pystr).unwrap_or_default().trim().to_string()
}

fn fields<const N: usize>(pairs: [(&str, Value); N]) -> Fields {
    pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect()
}

fn refused(why: impl Into<String>) -> Value {
    json!({"ok": false, "error": why.into()})
}

/// `_post_to_chat`: the message into the chat as it is. False: the chat is gone.
pub async fn post(api: &Api, conv_id: &str, message: Value) -> Result<bool, String> {
    crate::agent::teams::tools::append_message(api, conv_id, message).await
}

/// The newest chat (not a group) titled `title` among sidebar rows.
fn titled(rows: &Value, title: &str) -> Option<String> {
    rows.as_array()?.iter().find(|r| s(r, "title") == title && !truthy(&r["is_group"])).map(|r| s(r, "id"))
}

/// `post_workflow_message`: `text` into the caller's chat, else into the chat titled `title`
/// (made the first time). `{conv_id, title, created}`.
pub async fn report(api: &Arc<Api>, caller: &str, title: &str, text: &str) -> Result<Value, String> {
    let message = json!({"role": "assistant", "content": text, "text": text, "ts": crate::store::now()});
    if !caller.is_empty() && post(api, caller, message.clone()).await? {
        return Ok(json!({"conv_id": caller, "title": "", "created": false}));
    }
    let rows = crate::api::chats::list_conversations(Arc::clone(api), Fields::new()).await?;
    let (id, created) = match titled(&rows, title) {
        Some(id) => (id, false),
        None => (crate::api::chats::for_teams::create_conversation(api, &fields([("title", json!(title))])).await?.get("id").map(pystr).unwrap_or_default(), true),
    };
    if id.is_empty() || !post(api, &id, message).await? {
        return Err(format!("Could not post into the {title} chat"));
    }
    Ok(json!({"conv_id": id, "title": title, "created": created}))
}

/// `_caller_group`: (hub, its folder) of the group the calling chat is or sits in.
async fn caller_group(api: &Api, caller: &str) -> Option<(String, String)> {
    let conv = chat(api, caller).await?;
    if truthy(&conv["is_group"]) {
        return Some((caller.to_string(), s(&conv, "folder_id")));
    }
    let parent = s(&conv, "parent_conv_id");
    let hub = chat(api, &parent).await.filter(|p| truthy(&p["is_group"]))?;
    Some((parent, s(&hub, "folder_id")))
}

/// `_ensure_pipeline_group`: the run's group, else the caller's own, else one named after
/// the workflow beside the calling chat (reused every run). Never nested in the caller's.
async fn ensure_group(api: &Arc<Api>, asked: &Value) -> Result<(String, String), String> {
    let (gid, folder) = (s(asked, "group_id"), s(asked, "group_folder_id"));
    if !gid.is_empty() {
        return Ok((gid, folder));
    }
    let caller = s(asked, "caller_conv_id");
    if let Some(own) = caller_group(api, &caller).await {
        return Ok(own);
    }
    let beside = chat(api, &caller).await.map(|c| s(&c, "folder_id")).unwrap_or_default();
    let name = Some(s(asked, "workflow_name")).filter(|n| !n.is_empty()).unwrap_or_else(|| "Workflow".into());
    // ponytail: the hub's leader pointer (Python set it to the caller) is left as the group has it.
    let made = crate::api::chats::group_find_or_create(Arc::clone(api), fields([("name", json!(name)), ("folder_id", json!(beside)), ("open_tab", json!(false))])).await?;
    if made["ok"] != true || s(&made, "id").is_empty() {
        return Err(Some(s(&made, "error")).filter(|e| !e.is_empty()).unwrap_or_else(|| "workflow group_create failed".into()));
    }
    Ok((s(&made, "id"), s(&made, "folder_id")))
}

/// The Agent step's seat: `{ok, conv_id, group_id, group_folder_id}` or `{ok: false, error}`.
/// `ducky` is `chat:<id>` (that chat), blank / `__new__` / `__blank__` (a new chat in the
/// run's group) or a ducky profile (its idle seat in the group, else a new one).
pub async fn seat(api: &Arc<Api>, asked: &Value) -> Result<Value, String> {
    let ducky = s(asked, "ducky");
    if let Some(id) = ducky.strip_prefix("chat:") {
        let id = id.trim();
        let Some(conv) = chat(api, id).await.filter(|c| !truthy(&c["is_group"])) else {
            return Ok(refused("Assigned ducky is unavailable. Choose another in the Agent node."));
        };
        if id == s(asked, "caller_conv_id") {
            return Ok(refused("This ducky is running the workflow. Assign another ducky or choose Create new when workflow runs."));
        }
        if RUNS.is_running(id) {
            return Ok(refused("Assigned ducky is busy. Try again when it finishes or choose Create new when workflow runs."));
        }
        return Ok(json!({"ok": true, "conv_id": s(&conv, "id")}));
    }
    let (gid, folder) = ensure_group(api, asked).await?;
    if matches!(ducky.as_str(), "" | "__new__" | "__blank__") {
        let title = Some(s(asked, "title")).filter(|t| !t.is_empty()).unwrap_or_else(|| "Workflow ducky".into());
        let args = fields([("folder_id", json!(folder)), ("title", json!(title)), ("ducky_name", json!("Ducky")), ("model", json!(s(asked, "model"))), ("parent_conv_id", json!(gid))]);
        let made = crate::api::chats::for_teams::create_conversation(api, &args).await?;
        return Ok(json!({"ok": true, "conv_id": made.get("id").map(pystr).unwrap_or_default(), "group_id": gid, "group_folder_id": folder}));
    }
    let args = fields([("group_id", json!(gid)), ("profile_id", json!(ducky)), ("model", json!(s(asked, "model")))]);
    let seated = crate::agent::teams::seats::group_seat_profile(Arc::clone(api), args).await?;
    if seated["ok"] != true {
        return Ok(refused(Some(s(&seated, "error")).filter(|e| !e.is_empty()).unwrap_or_else(|| "group_invite failed".into())));
    }
    Ok(json!({"ok": true, "conv_id": s(&seated["member"], "member_conv_id"), "group_id": gid, "group_folder_id": folder}))
}

/// The run's named folders, lent to the step's ducky while it works: taken back when this
/// goes, a Stop included.
struct Lent {
    data_dir: PathBuf,
    key: String,
}

impl Drop for Lent {
    fn drop(&mut self) {
        let _ = run_folders::release(&self.data_dir, &self.key);
    }
}

fn items(value: &Value) -> Vec<Value> {
    value.as_array().cloned().unwrap_or_default()
}

/// What the step's ducky gets before its turn: the approvals of the chat that ran the
/// workflow (`started_by`; null for a chat that was there before), the run's files in its own
/// folder, and the folders the workflow names.
fn hand_over(rows: &dyn Rows, data_dir: &Path, conv_id: &str, wait: &Value, timeout: f64) -> Result<Option<Lent>, String> {
    if let Some(starter) = wait["started_by"].as_str() {
        note_started_by(rows, conv_id, starter);
    }
    artifacts::copy_files_into(&items(&wait["files"]), &artifacts::chat_dir(data_dir, conv_id));
    let folders: Vec<String> = items(&wait["run_folders"]).iter().map(pystr).collect();
    let key = run_folders::grant(data_dir, conv_id, &folders, timeout + 60.0)?;
    Ok(key.map(|key| Lent { data_dir: data_dir.to_path_buf(), key }))
}

/// The step's files once its ducky is done: the run's own and what it left in its folder,
/// copied to the run's folder (`artifact_dir`) when it has one.
fn gather(data_dir: &Path, conv_id: &str, artifact_dir: &str) -> Vec<Value> {
    let left = artifacts::list_files(&artifacts::chat_dir(data_dir, conv_id));
    if artifact_dir.is_empty() { left } else { artifacts::copy_files_into(&left, Path::new(artifact_dir)) }
}

/// How long an approval card of the step's ducky waits: a little less than the step does, so
/// the ducky can still answer that nobody was there. Past it a yes would come too late: the
/// step has failed, the next run finds the ducky busy, and a retry would send the mail twice.
fn card_time(timeout: f64) -> Duration {
    Duration::from_secs_f64((timeout - 15.0).max(timeout / 2.0).max(0.0))
}

/// The ducky's turn for a step of `timeout` seconds, its cards limited to [`card_time`].
fn step_turn(conv_id: &str, mode: &str, pictures: Vec<Value>, timeout: f64) -> impl FnOnce(String, Cancel) -> BoxFuture<'static, ()> {
    let (conv, turn) = (conv_id.to_string(), agents::chat_turn_with(conv_id, mode, pictures));
    move |text, cancel| {
        // The run is this step's own from here: a busy chat never gets this far.
        RUNS.limit_cards(&conv, Instant::now() + card_time(timeout));
        turn(text, cancel)
    }
}

/// `_run_message_and_wait`: the seat's turn and its reply, `{status, conv_id, assistant_text}`,
/// with `files` ([`gather`]) when it finished.
/// ponytail: the step's model is the seat's; a chat that was there before keeps its own.
pub async fn run_and_wait(api: &Api, wait: &Value) -> Result<Value, String> {
    let conv_id = s(wait, "conv_id");
    let mode = Some(s(wait, "mode")).filter(|m| !m.is_empty()).unwrap_or_else(|| "agent".into());
    let timeout = wait["timeout_sec"].as_f64().unwrap_or(180.0);
    if wait["allow_web"] == true {
        crate::tools_web::allow_web_for(&conv_id).await; // nobody watches a workflow's ducky: it must not stop to ask
    }
    let (kv, data_dir, conv, asked) = (Kv::open().await, api.repos.data_dir().to_path_buf(), conv_id.clone(), wait.clone());
    // Held to the end of the turn, or until a Stop drops this call.
    let _lent = tokio::task::spawn_blocking(move || hand_over(&kv, &data_dir, &conv, &asked, timeout)).await.map_err(|e| e.to_string())??;
    let turn = step_turn(&conv_id, &mode, items(&wait["attachments"]), timeout);
    let mut out = crate::agent::teams::tools::run_turn_and_wait(api, &conv_id, &pystr(&wait["text"]), &s(wait, "parent"), timeout, false, turn).await;
    if out["status"] == "done" {
        let (data_dir, conv, run) = (api.repos.data_dir().to_path_buf(), conv_id, s(wait, "artifact_dir"));
        out["files"] = json!(tokio::task::spawn_blocking(move || gather(&data_dir, &conv, &run)).await.map_err(|e| e.to_string())?);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_trimmed_fields() {
        let v = json!({"a": " x ", "n": null, "i": 3});
        assert_eq!(s(&v, "a"), "x");
        assert_eq!(s(&v, "n"), "");
        assert_eq!(s(&v, "missing"), "");
        assert_eq!(s(&v, "i"), "3");
        assert_eq!(refused("no")["ok"], false);
    }

    #[derive(Default)]
    struct Mem(std::cell::RefCell<std::collections::HashMap<String, Value>>);

    impl Rows for Mem {
        fn get(&self, key: &str) -> Result<Option<Value>, String> {
            Ok(self.0.borrow().get(key).cloned())
        }
        fn set(&self, key: &str, value: Value) -> Result<(), String> {
            self.0.borrow_mut().insert(key.into(), value);
            Ok(())
        }
        fn delete(&self, key: &str) -> Result<(), String> {
            self.0.borrow_mut().remove(key);
            Ok(())
        }
        fn chat_exists(&self, _: &str) -> bool {
            true
        }
        fn title(&self, _: &str) -> String {
            String::new()
        }
        fn everywhere(&self) -> bool {
            false
        }
    }

    /// The step's ducky works with the run's files and folders and under the approvals of the
    /// chat that ran the workflow; its own files come back; the folders are lent only meanwhile.
    #[test]
    #[allow(clippy::disallowed_methods)]
    fn an_agent_step_hands_over_files_folders_and_approvals_and_takes_the_folders_back() {
        use crate::tools::panel::permission::{allows_everything, remember};
        let base = std::env::temp_dir().join(format!("ducky-seat-{}", crate::api::uuid4()));
        std::fs::create_dir_all(&base).unwrap();
        std::fs::write(base.join("shot.png"), "p").unwrap();
        let (rows, out) = (Mem::default(), base.join("runs/r1").to_string_lossy().into_owned());
        remember(&rows, "caller", "*");
        let wait = json!({"files": [{"path": base.join("shot.png")}], "run_folders": ["F:/out"], "started_by": "caller"});
        let lent = hand_over(&rows, &base, "seat", &wait, 30.0).unwrap();
        assert!(lent.is_some() && allows_everything(&rows, "seat"));
        assert_eq!(run_folders::granted(&base, "seat", &[]), ["F:/out"]);
        std::fs::write(artifacts::chat_dir(&base, "seat").join("made.txt"), "t").unwrap();
        let names = |files: Vec<Value>| files.iter().map(|f| s(f, "name")).collect::<Vec<_>>();
        assert_eq!(names(gather(&base, "seat", &out)), ["made.txt", "shot.png"]);
        assert!(base.join("runs/r1/made.txt").is_file(), "copied to the run's folder");
        drop(lent);
        assert!(run_folders::granted(&base, "seat", &[]).is_empty());
        // A chat that was there before keeps its own approvals; no folder named, none lent.
        assert!(hand_over(&rows, &base, "seat", &json!({"started_by": null}), 30.0).unwrap().is_none());
        assert!(allows_everything(&rows, "seat"));
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn a_steps_card_ends_a_little_before_the_step() {
        for (step, card) in [(180.0, 165.0), (3600.0, 3585.0), (30.0, 15.0), (20.0, 10.0), (1.0, 0.5), (0.0, 0.0)] {
            assert_eq!(card_time(step), Duration::from_secs_f64(card), "{step} s");
        }
    }

    /// The limit is the step's own run's: a chat that is busy with someone else's keeps none.
    #[tokio::test]
    async fn a_steps_card_limit_is_on_the_run_it_starts() {
        let conv = format!("step-turn-{}", crate::api::uuid4());
        RUNS.start(&conv, "persons", |cancel| async move { cancel.wait().await }).unwrap();
        assert_eq!(agents::start_message(&conv, "hi", "", step_turn(&conv, "agent", Vec::new(), 180.0)), "queued");
        assert_eq!(RUNS.cards_until(&conv), None);
        RUNS.cancel(&conv, true);
        assert!(RUNS.wait_for_idle(&conv, Duration::from_secs(5)).await);

        let mut limit = None;
        let turn = step_turn(&conv, "agent", Vec::new(), 180.0);
        RUNS.start(&conv, "steps", |cancel| {
            let work = turn("hi".into(), cancel);
            limit = RUNS.cards_until(&conv);
            work
        })
        .unwrap();
        let left = limit.expect("set before the turn begins").saturating_duration_since(Instant::now());
        assert!(left > Duration::from_secs(150) && left <= Duration::from_secs(165), "{left:?}");
        assert!(RUNS.wait_for_idle(&conv, Duration::from_secs(5)).await);
        assert_eq!(RUNS.cards_until(&conv), None);
    }

    #[test]
    fn reports_go_to_the_chat_with_that_title_never_a_group() {
        let rows = json!([
            {"id": "g", "title": "Workflow reports", "is_group": true},
            {"id": "other", "title": "Something else"},
            {"id": "r", "title": "Workflow reports", "is_group": false},
        ]);
        assert_eq!(titled(&rows, "Workflow reports").as_deref(), Some("r"));
        assert_eq!(titled(&rows, "Missing"), None);
        assert_eq!(titled(&json!(null), "Workflow reports"), None);
    }

    /// The installed apps before this answered none of these panel methods, so a step
    /// that called them failed with "This backend doesn't answer this yet".
    #[test]
    fn workflow_steps_call_no_unanswered_chat_methods() {
        let steps = include_str!("steps.rs");
        for name in ["seat_workflow_ducky", "run_message_and_wait", "append_chat_message", "post_workflow_message"] {
            assert!(!steps.contains(&format!("\"{name}\"")), "steps.rs still calls the panel method {name}");
        }
    }
}
