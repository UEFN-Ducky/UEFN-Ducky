//! Automatic starts wait for a used-up login. A chat whose Codex or Claude login hit its plan
//! limit was started again at once by its plan, its mail or the team keeper, and each of those
//! turns died on the same limit (Jan 1 2027: 23 of 31 such Codex turns were over within 10 s).
//!
//! The adapters already keep when a login is free again (`Accounts::mark_exhausted`). Until then
//! the keeper counts such a chat as busy, its mail stays in the journal and its plan waits; a
//! message the person types always runs, and one that goes through ends the wait.
//! ponytail: in memory: after a restart of Ducky a solo chat's plan goes on at its next turn.

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use serde_json::Value;

use super::seat_accounts;
use crate::agent::plans::team::chat;
use crate::agent::plans::tree::s;
use crate::agent::providers::accounts::{Accounts, Snapshot, EXHAUSTED_S};
use crate::api::usage_events::turn_outcome;
use crate::api::Api;
use crate::store::now;
use crate::store::pyjson::truthy;

/// How often a waiting chat's login is looked at again: a limit can lift early, or later.
const LOOK_S: f64 = 60.0;

/// Chats whose last turn died on a limit → until when they wait when no adapter knows better.
static LIMITED: LazyLock<Mutex<HashMap<String, f64>>> = LazyLock::new(Default::default);
/// Chats that go on by themselves once their login is free.
static WAITING: LazyLock<Mutex<BTreeSet<String>>> = LazyLock::new(Default::default);
/// Leads of kept plans → when one of the plan's chats last waited for its login: that time is
/// no sign of a plan nobody works on any more.
static AWAKE: LazyLock<Mutex<HashMap<String, f64>>> = LazyLock::new(Default::default);

fn held_in<T>(map: &'static LazyLock<Mutex<T>>) -> MutexGuard<'static, T> {
    map.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The name this chat's logins are kept under; None for Ducky's own agent, whose gateways try
/// another key or model themselves.
fn logins_of(chat: &Value) -> Option<String> {
    let agent = s(&chat["coding_agent"]);
    let name = seat_accounts::provider(&agent, "");
    (!name.is_empty() && !truthy(&chat["is_group"])).then_some(name)
}

/// Until when `chat` waits for a login: None when one it may run as is free.
fn wait_of(chat: &Value, saved: &mut Snapshot) -> Option<f64> {
    let (name, id) = (logins_of(chat)?, s(&chat["id"]));
    saved.full_until(&name, &id).or_else(|| held_in(&LIMITED).get(&id).copied().filter(|until| *until > now()))
}

/// [`wait_of`] for one chat.
pub async fn full_until(api: &Api, conv_id: &str) -> Option<f64> {
    let chat = chat(api, conv_id).await?;
    let mut saved = Accounts::new(api.repos.data_dir()).snapshot().await.ok()?;
    wait_of(&chat, &mut saved)
}

/// The chats of `chats` that wait for their login.
pub async fn held(api: &Api, chats: &[Value]) -> BTreeSet<String> {
    let Ok(mut saved) = Accounts::new(api.repos.data_dir()).snapshot().await else { return BTreeSet::new() };
    chats.iter().filter(|chat| wait_of(chat, &mut saved).is_some()).map(|chat| s(&chat["id"])).collect()
}

/// A coding agent's turn ended. On a limit its chat waits from now on, also when the adapter kept
/// no reset time; one that went through says its login works, whatever was kept about it.
pub fn turn_ended(api: &Arc<Api>, conv_id: &str, reason: &str, detail: &str) {
    let outcome = turn_outcome(reason, detail);
    {
        let mut limited = held_in(&LIMITED);
        limited.retain(|id, until| id != conv_id && *until > now());
        if outcome == "limit" {
            limited.insert(conv_id.to_string(), now() + EXHAUSTED_S);
        }
    }
    if let ("ok", Ok(rt)) = (outcome, tokio::runtime::Handle::try_current()) {
        let (api, conv_id) = (Arc::clone(api), conv_id.to_string());
        rt.spawn(async move {
            if let Some(name) = chat(&api, &conv_id).await.as_ref().and_then(logins_of) {
                let _ = Accounts::new(api.repos.data_dir()).works_again(&name, &conv_id).await;
            }
        });
    }
}

/// Start what waits for `conv_id` once its login is free: one wait a chat.
pub fn later(api: &Arc<Api>, conv_id: &str) {
    if !held_in(&WAITING).insert(conv_id.to_string()) {
        return;
    }
    let (api, conv_id) = (Arc::downgrade(api), conv_id.to_string());
    tokio::spawn(async move {
        loop {
            let until = match api.upgrade() {
                Some(api) => full_until(&api, &conv_id).await,
                None => return,
            };
            let Some(until) = until else { break };
            tokio::time::sleep(Duration::from_secs_f64((until - now()).clamp(1.0, LOOK_S))).await;
        }
        held_in(&WAITING).remove(&conv_id);
        if let Some(api) = api.upgrade() {
            super::deliver::go_on(&api, &conv_id).await;
        }
    });
}

/// The kept plans (each lead with its plan's chats) that wait for a login now.
pub fn keep_awake<'a>(plans: impl Iterator<Item = (String, &'a BTreeSet<String>)>, held: &BTreeSet<String>, now: f64) {
    let waiting = plans.filter(|(_, chats)| !chats.is_disjoint(held)).map(|(lead, _)| (lead, now));
    held_in(&AWAKE).extend(waiting);
}

/// When the plan of `lead` last waited for a login (0: never).
pub fn awake_at(lead: &str) -> f64 {
    held_in(&AWAKE).get(lead).copied().unwrap_or(0.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    async fn saved(until: f64) -> (Snapshot, Accounts, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("ducky-login-hold-{}", crate::api::uuid4()));
        std::fs::create_dir_all(&dir).unwrap();
        let accounts = Accounts::new(&dir);
        accounts.mark_exhausted("codex", "default", Some(until)).await.unwrap();
        (accounts.snapshot().await.unwrap(), accounts, dir)
    }

    #[tokio::test]
    async fn a_chat_waits_while_its_login_is_used_up() {
        let until = now() + 3600.0;
        let (mut full, accounts, dir) = saved(until).await;
        let codex = json!({"id": "hold-codex", "coding_agent": "codex"});
        assert!(wait_of(&codex, &mut full).is_some_and(|at| (at - until).abs() < 0.01));
        // Another agent's login, Ducky's own agent and a group are not in it.
        for other in [json!({"id": "a", "coding_agent": "claude-code"}), json!({"id": "b", "coding_agent": "ducky", "provider": "codex"}), json!({"id": "c", "coding_agent": "codex", "is_group": true})] {
            assert_eq!(wait_of(&other, &mut full), None, "{other}");
        }
        // The person's own message went through: the login works, whatever was kept.
        assert!(accounts.works_again("codex", "hold-codex").await.unwrap());
        assert_eq!(wait_of(&codex, &mut accounts.snapshot().await.unwrap()), None);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_limit_nobody_knows_the_end_of_holds_its_chat_a_while() {
        let (mut free, _, dir) = saved(now() - 1.0).await;
        let api = Api::new(Arc::new(crate::store::http::Repos::new(dir.clone())), HashMap::new());
        let chat = json!({"id": "hold-limited", "coding_agent": "codex"});
        turn_ended(&api, "hold-limited", "error", "You've hit your usage limit. Try again at 3:45 PM.");
        let until = wait_of(&chat, &mut free).expect("it waits");
        assert!(until > now() + EXHAUSTED_S - 60.0, "{until}");
        // Any other end, a failure too, is no reason to wait.
        turn_ended(&api, "hold-limited", "error", "Codex exited with code 1: no such file");
        assert_eq!(wait_of(&chat, &mut free), None);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_plan_that_waited_for_a_login_is_not_dormant() {
        let (waits, other) = (BTreeSet::from(["m1".to_string()]), BTreeSet::from(["m2".to_string()]));
        keep_awake([("hold-lead".to_string(), &waits), ("hold-other".to_string(), &other)].into_iter(), &BTreeSet::from(["m1".to_string()]), 5000.0);
        assert_eq!((awake_at("hold-lead"), awake_at("hold-other")), (5000.0, 0.0));
    }
}
