//! Claude Pro's small 5-hour limit. Measured Dec 30 2026 on 308 chats: one agent's first ten
//! minutes cost $2 (one in ten: $5) of a window worth about $32, and a session left alone for
//! over an hour is paid for whole again (193K tokens, one in ten: 399K). Eight agents emptied
//! a window in ten minutes, and after its reset all of them reloaded at once.
//!
//! So a chat on a Claude Code login that is on Pro runs beside at most one other seat of that
//! login (`panel_chats/seat_queue.rs`), is asked to shrink earlier
//! (`panel_chats/context_checkpoint.rs`), starts fresh when its team left it cold
//! ([`cold_team_session`]) and is suggested a smaller team (`swarm_create.rs`).
//!
//! Every other plan, agent and key, and a plan that isn't known (yet), changes nothing.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::{seat_accounts, Fields};
use crate::agent::providers::accounts::Accounts;
use crate::api::Api;
use crate::plugins::panel_methods::{forward, Route};
use crate::store::pyjson::{int, pystr, truthy};

const AGENT: &str = "claude_code";
/// Seats of one small login that run together.
pub const AT_ONCE: usize = 2;
/// A new team's suggested size.
pub const TEAM_SIZE: i64 = 2;
/// Where a chat is asked to shrink, instead of 30, 50 and 70% of a 1M window.
pub const CHECKPOINTS: [i64; 3] = [120_000, 160_000, 250_000];
/// Under this a cold session is cheaper to keep: a fresh one starts at about 60K.
const COLD_TOKENS: i64 = 100_000;
/// How long Claude keeps a chat's prompt, when the chat doesn't say.
const CACHE_S: f64 = 3600.0;
/// What the agent and the person read before a team is built.
pub const TEAM_NOTE: &str = "This runs on a Claude Pro login, and its 5-hour limit is small: each agent can use 5 to 15% of it in its first ten minutes. Ducky runs two of its agents at a time; the others wait. One agent working alone lasts longest, and Sonnet uses about half as much as Opus.";
/// Added to a context checkpoint.
pub const CHECKPOINT_NOTE: &str = "This chat runs on a Claude Pro login with a small 5-hour limit, so Ducky asks early: a smaller session makes the limit last longer.";

/// The small logins, and until when that is remembered.
struct Known {
    until: Instant,
    ids: HashSet<String>,
}

static KNOWN: LazyLock<Mutex<Option<Known>>> = LazyLock::new(Mutex::default);
const REMEMBER: Duration = Duration::from_secs(600);
/// A login that didn't say its plan is asked again this soon.
const ASK_AGAIN: Duration = Duration::from_secs(60);
const ASK_WAIT: Duration = Duration::from_secs(10);

pub fn is_small(plan: &str) -> bool {
    matches!(plan.trim().to_lowercase().as_str(), "pro" | "claude_pro")
}

async fn plan_of(api: Arc<Api>, id: String) -> (String, Option<String>) {
    let ask = Fields::from_iter([("provider".to_string(), json!(AGENT)), ("account".into(), json!(id))]);
    let said = tokio::time::timeout(ASK_WAIT, forward(api, "gateway_account_status", Route::Shared, ask)).await;
    let plan = said.ok().and_then(Result::ok).map(|answer| answer["status"]["plan"].clone()).filter(truthy).map(|p| pystr(&p));
    (id, plan)
}

/// The Claude Code logins on a small plan.
async fn logins(api: &Api) -> HashSet<String> {
    if let Some(known) = &*KNOWN.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) {
        if Instant::now() < known.until {
            return known.ids.clone();
        }
    }
    let Some(app) = crate::bridge::island_host::app() else { return HashSet::new() };
    let rows = Accounts::new(api.repos.data_dir()).list(AGENT).await.unwrap_or_default();
    let mut asks = tokio::task::JoinSet::new();
    for row in rows {
        asks.spawn(plan_of(Arc::clone(app), row.id));
    }
    let (mut ids, mut all_said) = (HashSet::new(), true);
    while let Some(done) = asks.join_next().await {
        match done {
            Ok((id, Some(plan))) if is_small(&plan) => {
                ids.insert(id);
            }
            Ok((_, Some(_))) => {}
            _ => all_said = false,
        }
    }
    let until = Instant::now() + if all_said { REMEMBER } else { ASK_AGAIN };
    *KNOWN.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(Known { until, ids: ids.clone() });
    ids
}

fn on_claude(conv: &Value) -> bool {
    !truthy(&conv["is_group"]) && seat_accounts::provider(&pystr(&conv["coding_agent"]), "") == AGENT
}

/// Chat id → the small login it runs as, for the chats that run as one.
/// ponytail: the login a chat is on now; one it moves to when that is full counts from then.
pub async fn chats_on_one(api: &Api, chats: &[&Value]) -> HashMap<String, String> {
    let mine: Vec<String> = chats.iter().filter(|conv| on_claude(conv)).map(|conv| pystr(&conv["id"])).collect();
    if mine.is_empty() {
        return HashMap::new();
    }
    let small = logins(api).await;
    if small.is_empty() {
        return HashMap::new();
    }
    let Ok(mut accounts) = Accounts::new(api.repos.data_dir()).snapshot().await else { return HashMap::new() };
    let on = mine.into_iter().filter_map(|id| accounts.of_chat(AGENT, &id).map(|(account, _)| (id, account.id)));
    on.filter(|(_, account)| small.contains(account)).collect()
}

/// This chat runs on a small plan's login.
pub async fn is_on_one(api: &Api, conv: &Value) -> bool {
    !chats_on_one(api, &[conv]).await.is_empty()
}

/// The session's prompt is out of Claude's cache and big enough that starting fresh is cheaper.
fn is_cold(conv: &Value, now: f64) -> bool {
    let stats = &conv["coding_agent_stats"];
    if !truthy(&conv["upstream_session_id"]) || int(&stats["context_tokens"]) < COLD_TOKENS {
        return false;
    }
    let ends = stats["cache_expires_at"].as_f64().filter(|at| *at > 0.0);
    ends.or_else(|| stats["updated"].as_f64().filter(|at| *at > 0.0).map(|at| at + CACHE_S)).is_some_and(|at| now > at)
}

/// A team's chat on a small plan whose session went cold (its limit was reached, its team
/// was paused): its next turn starts fresh with Ducky's handoff and its plan. A chat of the
/// person's own keeps its session: what they told it matters more there.
pub async fn cold_team_session(api: &Api, conv: &Value) -> bool {
    is_cold(conv, crate::store::now()) && is_on_one(api, conv).await && crate::agent::cli::session_refresh::team_chat(api, &pystr(&conv["id"])).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_pro_is_small() {
        assert!(is_small("pro") && is_small(" Pro ") && is_small("claude_pro"));
        for plan in ["max", "ultra", "team", "enterprise", "free", "", "none"] {
            assert!(!is_small(plan), "{plan}");
        }
    }

    #[test]
    fn a_session_is_cold_when_its_cache_ended_and_it_is_big() {
        let conv = |tokens: i64, stats: Value| {
            let mut conv = json!({"upstream_session_id": "s", "coding_agent_stats": stats});
            conv["coding_agent_stats"]["context_tokens"] = json!(tokens);
            conv
        };
        assert!(is_cold(&conv(193_000, json!({"updated": 1000.0})), 4601.0));
        assert!(!is_cold(&conv(193_000, json!({"updated": 1000.0})), 4599.0), "still in the cache");
        assert!(is_cold(&conv(193_000, json!({"updated": 1000.0, "cache_expires_at": 1300.0})), 1301.0), "the chat says when its cache ends");
        assert!(!is_cold(&conv(193_000, json!({"updated": 1000.0, "cache_expires_at": 9000.0})), 4601.0));
        assert!(!is_cold(&conv(80_000, json!({"updated": 1000.0})), 9000.0), "a fresh one would cost as much");
        assert!(!is_cold(&conv(193_000, json!({})), 9000.0), "no time known: kept");
        let mut none = conv(193_000, json!({"updated": 1000.0}));
        none["upstream_session_id"] = json!("");
        assert!(!is_cold(&none, 9000.0), "no session to reload");
    }

    #[test]
    fn only_claude_codes_own_chats_can_be_on_one() {
        assert!(on_claude(&json!({"coding_agent": "claude_code"})) && on_claude(&json!({"coding_agent": "claude-code"})));
        for conv in [json!({"coding_agent": "codex"}), json!({"coding_agent": "ducky", "provider": "anthropic"}), json!({}), json!({"coding_agent": "claude_code", "is_group": true})] {
            assert!(!on_claude(&conv), "{conv}");
        }
    }
}
