//! Archived and deleted chats stop working (`chats/archive_stop.py`): their turns are
//! stopped as a person's Stop (nothing automatic starts them again) and every terminal
//! they opened closes, running commands and all. A deleted chat's "Allow everything" and
//! its sandbox go too (`delete_conversation`, `delete_local_chats`).

use std::collections::HashMap;
use std::time::Duration;

use super::Api;
use crate::agent::turn::agents::stop_agent;
use crate::agent::turn::state::RUNS;
use crate::sandbox::vm::engine::{kept_machines, Machine};
use crate::sandbox::{own_machine, paths};
use crate::sandbox::teardown::{self, Why};
use crate::store::now;
use crate::terminals::manager::MANAGER;
use crate::tools::panel::permission::{forget_chat, Kv};

/// `_STOP_BEFORE_DELETE_S`: a stop stuck on a process finishes on its own after this.
const STOP_BEFORE_DELETE: Duration = Duration::from_secs(3);

/// The ids once each, trimmed, in order; blanks dropped.
fn unique(conv_ids: &[String]) -> Vec<String> {
    let mut ids: Vec<String> = conv_ids.iter().map(|id| id.trim().to_string()).filter(|id| !id.is_empty()).collect();
    ids.sort();
    ids.dedup();
    ids
}

async fn stop_now(api: &Api, ids: &[String]) {
    for id in ids {
        stop_agent(api, id, true).await;
    }
    MANAGER.close_chat_terminals(api, ids, now(), true).await;
}

/// `stop_archived(ids)`: off the caller's task; never fails the move.
pub(super) fn stop_archived(api: &Api, conv_ids: &[String]) {
    let ids = unique(conv_ids);
    let Some(api) = api.handle().filter(|_| !ids.is_empty()) else { return };
    tokio::spawn(async move { stop_now(&api, &ids).await });
}

/// `stop_archived(ids, wait=True, timeout=3)`: before a delete removes the files (a turn
/// reading its chat during the removal made Windows refuse it). At most 3 s; the rest of
/// the stop goes on by itself.
pub(super) async fn stop_before_delete(api: &Api, conv_ids: &[String]) {
    let ids = unique(conv_ids);
    let Some(api) = api.handle().filter(|_| !ids.is_empty()) else { return };
    let stopping = tokio::spawn(async move {
        stop_now(&api, &ids).await;
        for id in &ids {
            RUNS.wait_for_idle(id, STOP_BEFORE_DELETE).await;
        }
    });
    let _ = tokio::time::timeout(STOP_BEFORE_DELETE, stopping).await;
}

/// `sandbox.service.clear`: everything the chat's sandbox runs ends through teardown (its
/// programs, relay forwards, worktrees and VM box; its terminals already went in
/// `stop_before_delete`), then its folder goes. What teardown did (`Null`: no sandbox).
/// A teardown step that fails never keeps the folder.
async fn clear_sandbox(conv_id: &str) -> serde_json::Value {
    let id = conv_id.to_string();
    if !tokio::task::spawn_blocking(move || paths::exists(&id)).await.unwrap_or(false) {
        teardown::forget_choices(conv_id).await;
        return serde_json::Value::Null;
    }
    let ended = teardown::chat(None, conv_id, Why::Clear).await;
    if let Ok(dir) = paths::sandbox_dir(conv_id, false) {
        let _ = tokio::task::spawn_blocking(move || {
            // Something outside Ducky holds a file: the next clean-up finishes this delete.
            if !paths::remove_tree(&dir).is_empty() {
                paths::mark_gone(&dir);
            }
        })
        .await;
    }
    ended
}

/// The chats of `ids` that have a Linux machine of their own.
fn with_machines(ids: &[String], kept: &[Machine]) -> Vec<String> {
    ids.iter().filter(|id| kept.iter().any(|machine| machine.chat() == Some(id.as_str()))).cloned().collect()
}

/// The chats of `conv_ids` with a Linux machine of their own, and their titles: a machine that
/// stays is listed by its chat's title. Asked while the chats' rows are still there.
pub(super) async fn machine_titles(api: &Api, conv_ids: &[String]) -> HashMap<String, String> {
    let ids = conv_ids.to_vec();
    let own = tokio::task::spawn_blocking(move || with_machines(&ids, &kept_machines())).await.unwrap_or_default();
    if own.is_empty() {
        return HashMap::new();
    }
    let titles = crate::agent::plans::team::chat_titles(api).await;
    own.into_iter().map(|id| (id.clone(), titles.get(&id).cloned().unwrap_or_default())).collect()
}

/// What a deleted chat leaves outside its own rows: its remembered approvals (its "Allow
/// everything" must not outlive it), its mail, its sandbox and its own Linux machine (`machines`,
/// from [`machine_titles`]). A failure never fails the delete.
pub(super) async fn forget_deleted(api: &Api, conv_ids: &[String], machines: HashMap<String, String>) {
    if let Ok(mail) = crate::agent::teams::broker::shared(api).await {
        let _ = mail.forget(conv_ids).await;
    }
    crate::tools_web::seen::forget(conv_ids);
    let kv = Kv::open().await;
    let ids = conv_ids.to_vec();
    let _ = tokio::task::spawn_blocking(move || {
        for id in &ids {
            forget_chat(&kv, id);
        }
    })
    .await;
    for id in conv_ids {
        clear_sandbox(id).await;
        // After the sandbox ended in it. Not waited for: a machine takes minutes to go.
        if let Some(title) = machines.get(id) {
            let (id, title) = (id.clone(), title.clone());
            tokio::task::spawn_blocking(move || own_machine::chat_deleted(&id, &title));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_chat_is_stopped_once() {
        let ids = ["seat", "", " lead ", "seat"].map(String::from);
        assert_eq!(unique(&ids), vec!["lead".to_string(), "seat".to_string()]);
        assert!(unique(&[String::new()]).is_empty());
    }

    #[test]
    fn only_a_deleted_chat_s_own_machine_goes_with_it() {
        let ids = ["chat-a", "chat-b"].map(String::from);
        let kept = [Machine::Shared, Machine::Own("chat-b".into()), Machine::Own("chat-c".into())];
        assert_eq!(with_machines(&ids, &kept), ["chat-b"]);
        assert!(with_machines(&ids, &[Machine::Shared]).is_empty());
    }

    #[test]
    fn titles_are_read_before_the_rows_go() {
        for (source, rows) in [(include_str!("moves.rs"), "conv_delete("), (include_str!("local.rs"), "chats.remove(")] {
            let at = |what: &str| source.find(what).unwrap_or_else(|| panic!("no {what}"));
            assert!(at("machine_titles(&api") < at(rows) && at(rows) < at("forget_deleted(&api"), "{rows}");
        }
    }

    #[tokio::test]
    async fn a_deleted_chat_s_box_and_forwards_go_with_it() {
        let id = "stop-rs-deleted-chat";
        paths::sandbox_dir(id, true).unwrap();
        teardown::TEST_BOXES.lock().unwrap().insert(id.into());
        let ended = clear_sandbox(id).await;
        assert_eq!(ended["box_removed"], serde_json::json!(true));
        assert!(ended.get("relays_closed").is_some());
        assert!(ended.get("programs").is_some());
        assert!(!teardown::TEST_BOXES.lock().unwrap().contains(id));
        assert!(!paths::exists(id));
    }

    #[tokio::test]
    async fn a_chat_without_a_sandbox_tears_nothing_down() {
        let id = "stop-rs-no-sandbox";
        teardown::TEST_BOXES.lock().unwrap().insert(id.into());
        assert_eq!(clear_sandbox(id).await, serde_json::Value::Null);
        assert!(teardown::TEST_BOXES.lock().unwrap().remove(id));
    }
}
