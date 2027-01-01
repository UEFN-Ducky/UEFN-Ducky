//! The agents' terminals across a restart of Ducky.
//!
//! A restart ends every terminal, but a chat goes on with the id it holds and its next command
//! ended in "session not found". Each terminal an agent opens is kept here with its chat, shell
//! and folder until someone closes it. One left from an earlier run ended with that run, so its
//! chat's command runs in a new one, as for a terminal Ducky closed by itself
//! (`manager::closed_by_ducky`).

use std::sync::LazyLock;

use serde_json::{json, Value};

use crate::api::Api;
use crate::store::{kv, Store};

const KEY: &str = "terminals.agents";
/// So many are kept, the newest.
const KEPT: usize = 200;

/// This run of Ducky.
static RUN: LazyLock<String> = LazyLock::new(crate::api::uuid4);
/// One change of the list at a time.
static CHANGE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn read(store: &Store) -> Vec<Value> {
    let saved = kv::meta_get(store, KEY.into()).await.ok().flatten().unwrap_or_default();
    serde_json::from_str(&saved).unwrap_or_default()
}

async fn change(api: &Api, edit: impl FnOnce(&mut Vec<Value>)) {
    let Ok(store) = api.repos.store().await else { return };
    let _one = CHANGE.lock().await;
    let mut rows = read(store).await;
    edit(&mut rows);
    let _ = kv::meta_set(store, KEY.into(), Value::Array(rows).to_string()).await;
}

fn add(rows: &mut Vec<Value>, id: &str, chat: &str, shell: &str, folder: &str, run: &str) {
    rows.retain(|row| row["id"] != id);
    rows.push(json!({"id": id, "chat": chat, "shell": shell, "folder": folder, "run": run}));
    let extra = rows.len().saturating_sub(KEPT);
    rows.drain(..extra);
}

/// The (shell, folder) of `chat`'s terminal `id` from a run before `run`.
fn from_before(rows: &[Value], id: &str, chat: &str, run: &str) -> Option<(String, String)> {
    let row = rows.iter().find(|row| row["id"] == id && row["chat"] == chat && row["run"] != run)?;
    let text = |key: &str| row[key].as_str().unwrap_or_default().to_string();
    Some((text("shell"), text("folder")))
}

/// An agent opened a terminal for its chat.
pub async fn opened(api: &Api, id: &str, chat: &str, shell: &str, folder: &str) {
    if !id.is_empty() && !chat.is_empty() {
        change(api, |rows| add(rows, id, chat, shell, folder, &RUN)).await;
    }
}

/// The agent or the person closed it: it stays closed.
pub async fn closed(api: &Api, id: &str) {
    change(api, |rows| rows.retain(|row| row["id"] != id)).await;
}

/// The (shell, folder) of a terminal of `chat` that ended with an earlier run of Ducky. None for
/// one of this run, one that was closed, and another chat's.
pub async fn ended_with_ducky(api: &Api, id: &str, chat: &str) -> Option<(String, String)> {
    if chat.is_empty() {
        return None;
    }
    from_before(&read(api.repos.store().await.ok()?).await, id, chat, &RUN)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_terminal_of_an_earlier_run_is_opened_again_and_only_for_its_own_chat() {
        let mut rows = Vec::new();
        add(&mut rows, "t1", "chat-a", "bash", "C:/work", "run-1");
        let was = Some(("bash".to_string(), "C:/work".to_string()));
        assert_eq!(from_before(&rows, "t1", "chat-a", "run-2"), was);
        assert_eq!(from_before(&rows, "t1", "chat-a", "run-1"), None, "this run: the manager knows it, or someone closed it");
        assert_eq!(from_before(&rows, "t1", "chat-b", "run-2"), None);
        assert_eq!(from_before(&rows, "t2", "chat-a", "run-2"), None);
    }

    #[test]
    fn the_newest_are_kept_and_each_once() {
        let mut rows = Vec::new();
        for n in 0..KEPT + 5 {
            add(&mut rows, &format!("t{n}"), "chat-a", "bash", "C:/work", "run-1");
        }
        add(&mut rows, "t100", "chat-a", "powershell", "D:/", "run-1");
        assert_eq!(rows.len(), KEPT);
        assert_eq!(from_before(&rows, "t0", "chat-a", "run-2"), None);
        assert_eq!(from_before(&rows, "t100", "chat-a", "run-2"), Some(("powershell".into(), "D:/".into())));
    }

    #[tokio::test]
    async fn a_closed_terminal_is_forgotten_and_one_of_this_run_is_never_its_own_past() {
        let dir = std::env::temp_dir().join(format!("ducky-known-terminals-{}", crate::api::uuid4()));
        let api = Api::new(std::sync::Arc::new(crate::store::http::Repos::new(dir.clone())), std::collections::HashMap::new());
        opened(&api, "now", "chat-a", "bash", "C:/work").await;
        assert_eq!(ended_with_ducky(&api, "now", "chat-a").await, None);
        for id in ["left", "shut"] {
            change(&api, |rows| add(rows, id, "chat-a", "bash", "C:/work", "an earlier run")).await;
        }
        closed(&api, "shut").await;
        assert!(ended_with_ducky(&api, "left", "chat-a").await.is_some());
        assert_eq!(ended_with_ducky(&api, "shut", "chat-a").await, None, "closed by someone");
        assert_eq!(ended_with_ducky(&api, "left", "").await, None);
        let _ = tokio::fs::remove_dir_all(dir).await;
    }
}
