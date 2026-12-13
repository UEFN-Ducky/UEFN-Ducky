//! What ends when a chat's turn is cancelled, its sandbox is cleared, or Ducky shuts down.
//!
//! Only the chat's own things go: its terminals (by their folder inside its sandbox), its
//! programs, its relay forwards, its worktrees and its VM box. Another chat's terminal or
//! program is never touched, nor any program Ducky didn't start. The sandbox folder itself
//! is the caller's to remove (after this, so nothing still holds it).

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};

use super::{gitops, paths, programs, relay};
use crate::api::Api;
use crate::terminals::manager::MANAGER;

/// Why things end.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Why {
    /// The turn was cancelled: its terminals close, launched apps keep running.
    Cancel,
    /// The chat's sandbox is cleared (or the chat deleted): everything of that chat.
    Clear,
    /// Ducky quits: every sandbox program and forward; worktrees and boxes stay for next time.
    Shutdown,
}

/// What a reason stops.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Steps {
    pub terminals: bool,
    pub programs: bool,
    pub relays: bool,
    pub worktrees: bool,
    pub vm_box: bool,
}

pub const fn steps(why: Why) -> Steps {
    match why {
        Why::Cancel => Steps { terminals: true, programs: false, relays: false, worktrees: false, vm_box: false },
        Why::Clear => Steps { terminals: true, programs: true, relays: true, worktrees: true, vm_box: true },
        Why::Shutdown => Steps { terminals: false, programs: true, relays: true, worktrees: false, vm_box: false },
    }
}

/// A terminal in `cwd` belongs to the chat whose sandbox is `sandbox`.
pub fn is_chats(cwd: &str, sandbox: &Path) -> bool {
    !cwd.is_empty() && paths::is_inside(Path::new(cwd), sandbox)
}

/// End `conv_id`'s things for `why` (never another chat's). The answer names what went:
/// `terminals_closed`, `programs` (programs::stop's answer), `relays_closed`,
/// `worktrees_removed` (paths only, never a remote URL) and `box_removed`.
/// `api` = `None` for a caller with no `Api` (a deleted chat, whose terminals
/// `stop_before_delete` already closed): the terminal step is skipped, the rest runs.
/// A step that fails never stops the next one.
pub async fn chat(api: Option<&Arc<Api>>, conv_id: &str, why: Why) -> Value {
    let todo = steps(why);
    let mut answer = json!({"ok": true, "why": format!("{why:?}").to_lowercase()});
    if let (true, Some(api)) = (todo.terminals, api) {
        let closed = match why {
            Why::Cancel => MANAGER.close_for_turn_end(api, conv_id).await,
            _ => close_terminals_in(api, conv_id).await,
        };
        answer["terminals_closed"] = json!(closed);
    }
    if todo.programs {
        answer["programs"] = programs::stop(conv_id, 0).await;
    }
    if todo.relays {
        answer["relays_closed"] = json!(relay::close_chat(conv_id));
    }
    if todo.worktrees {
        answer["worktrees_removed"] = json!(gitops::remove_worktrees(conv_id).await);
    }
    if todo.vm_box {
        match remove_box(conv_id).await {
            Ok(removed) => answer["box_removed"] = json!(removed),
            Err(error) => {
                answer["box_removed"] = json!(false);
                answer["box_error"] = json!(error);
            }
        }
    }
    answer
}

/// Ducky quitting: every chat's programs and forwards; how many programs there were.
pub async fn shutdown() -> usize {
    debug_assert!(!steps(Why::Shutdown).worktrees);
    relay::close_all();
    programs::stop_everything().await
}

/// Close every terminal whose folder is inside this chat's sandbox and wait (5 s at most) for
/// them to go: Windows keeps a folder that is a live shell's current folder.
async fn close_terminals_in(api: &Arc<Api>, conv_id: &str) -> Vec<String> {
    let Ok(sandbox) = paths::sandbox_dir(conv_id, false) else { return Vec::new() };
    let api = Arc::clone(api);
    let shells = tokio::task::spawn_blocking(move || MANAGER.close_where(&api, |cwd| is_chats(cwd, &sandbox))).await.unwrap_or_default();
    for _ in 0..50 {
        if shells.iter().all(|shell| !shell.is_alive()) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    shells.iter().map(|shell| shell.id.clone()).collect()
}

/// Test hook: chats that "have" a box in tests. `remove_box` removes theirs (`Ok(true)`)
/// without a VM engine. Each test uses its own chat id, so parallel tests never meet.
#[cfg(test)]
pub(crate) static TEST_BOXES: std::sync::Mutex<std::collections::BTreeSet<String>> = std::sync::Mutex::new(std::collections::BTreeSet::new());

/// The chat's box in Ducky's Linux VM; `Ok(false)` when there is no VM engine on this PC.
async fn remove_box(conv_id: &str) -> Result<bool, String> {
    #[cfg(test)]
    if TEST_BOXES.lock().unwrap_or_else(|p| p.into_inner()).remove(conv_id) {
        return Ok(true);
    }
    let cid = conv_id.to_string();
    tokio::task::spawn_blocking(move || match super::vm::production() {
        Some(engine) => super::vm::guest::remove_box(engine.as_ref(), &cid).map(|()| true),
        None => Ok(false),
    })
    .await
    .map_err(|error| error.to_string())?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cancel_keeps_launched_apps_and_their_forwards() {
        let cancel = steps(Why::Cancel);
        assert!(cancel.terminals);
        assert!(!cancel.programs && !cancel.relays && !cancel.worktrees && !cancel.vm_box);
    }

    #[test]
    fn a_clear_ends_everything_of_that_chat() {
        assert_eq!(steps(Why::Clear), Steps { terminals: true, programs: true, relays: true, worktrees: true, vm_box: true });
    }

    #[test]
    fn a_shutdown_stops_programs_and_keeps_worktrees_and_boxes() {
        let quit = steps(Why::Shutdown);
        assert!(quit.programs && quit.relays);
        assert!(!quit.worktrees && !quit.vm_box);
    }

    #[test]
    fn clearing_one_chat_leaves_a_second_chat_s_terminal() {
        let root = std::env::temp_dir().join("ducky-teardown-test");
        let (one, two) = (root.join("chat-1"), root.join("chat-12"));
        assert!(is_chats(&one.join("work").to_string_lossy(), &one));
        assert!(is_chats(&one.to_string_lossy(), &one));
        assert!(!is_chats(&two.join("work").to_string_lossy(), &one));
        assert!(!is_chats(&root.to_string_lossy(), &one));
        assert!(!is_chats("", &one));
    }

    #[tokio::test]
    async fn a_clear_without_an_api_still_ends_the_box_and_forwards() {
        TEST_BOXES.lock().unwrap().insert("teardown-no-api".into());
        let answer = chat(None, "teardown-no-api", Why::Clear).await;
        assert_eq!(answer["box_removed"], json!(true));
        assert_eq!(answer["relays_closed"], json!(0));
        assert!(answer.get("terminals_closed").is_none());
        assert!(!TEST_BOXES.lock().unwrap().contains("teardown-no-api"));
    }

    #[tokio::test]
    async fn no_vm_engine_means_no_box_to_remove_not_an_error() {
        if super::super::vm::production().is_none() {
            assert_eq!(remove_box("chat-1").await, Ok(false));
        }
    }
}
