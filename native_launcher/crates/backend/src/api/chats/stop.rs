//! Archived and deleted chats stop working (`chats/archive_stop.py`): their turns are
//! stopped as a person's Stop (nothing automatic starts them again) and every terminal
//! they opened closes, running commands and all. A deleted chat's "Allow everything" and
//! its sandbox go too (`delete_conversation`, `delete_local_chats`).

use std::time::Duration;

use super::Api;
use crate::agent::turn::agents::stop_agent;
use crate::agent::turn::state::RUNS;
use crate::sandbox::{gitops, paths, programs};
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

/// `sandbox.service.clear`: the chat's programs, its worktrees and its sandbox folder.
async fn clear_sandbox(conv_id: &str) {
    let id = conv_id.to_string();
    if !tokio::task::spawn_blocking(move || paths::exists(&id)).await.unwrap_or(false) {
        return;
    }
    programs::stop(conv_id, 0).await;
    gitops::remove_worktrees(conv_id).await;
    let Ok(dir) = paths::sandbox_dir(conv_id, false) else { return };
    let _ = tokio::task::spawn_blocking(move || paths::remove_tree(&dir)).await;
}

/// What a deleted chat leaves outside its own rows: its remembered approvals (its "Allow
/// everything" must not outlive it) and its sandbox. A failure never fails the delete.
pub(super) async fn forget_deleted(conv_ids: &[String]) {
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
}
