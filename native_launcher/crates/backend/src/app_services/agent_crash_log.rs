//! Agent turns that crashed or stalled (`frontend/agent_crash_log.py`): the error, the timing
//! and how much had streamed, as `events` rows of kind `agent_crash`. The transcript is the
//! person's chat and never goes in a log, only its length.

use serde_json::{json, Value};

use crate::api::privacy::scrub;
use crate::api::reports::list_error;
use crate::api::usage::app_events::agent_crash;
use crate::api::usage_events::{turn_outcome, turn_reason};
use crate::api::Api;
use crate::store::{events, importers, now};

const KIND: &str = "agent_crash";
pub const MAX_ENTRIES: i64 = 500;
const MAX_AGE_S: f64 = 14.0 * 86400.0;

/// `round(x, 2)`. ponytail: decimal formatting, so a binary tie may round the other way
/// from Python's in the last place.
fn round2(x: f64) -> f64 {
    format!("{x:.2}").parse().unwrap_or(x)
}

pub struct Crash<'a> {
    pub conv_id: &'a str,
    pub provider: &'a str,
    pub model: &'a str,
    pub error: &'a str,
    pub thinking_chars: usize,
    pub answer_chars: usize,
    pub elapsed_s: f64,
    pub first_token_s: Option<f64>,
}

/// `errors._log_agent_crash`'s line under Settings → Errors (`ducky_get_errors` reads it too).
fn error_line(crash: &Crash<'_>) -> String {
    let first = crash.first_token_s.map_or_else(|| "n/a".to_string(), |s| format!("{s:.1}s"));
    format!("turn crashed after {:.1}s (first token {first}): {}", crash.elapsed_s, crash.error.trim())
}

/// A plan or rate limit is no error to count: its turn is `outcome: limit` already.
fn counts(error: &str) -> bool {
    turn_outcome("error", error) != "limit"
}

/// `record_crash`: one row, its usage count, its line under Settings → Errors, and the log
/// kept to 14 days and 500 rows.
pub async fn record_crash(api: &Api, crash: Crash<'_>) {
    let at = now();
    let error: String = scrub(crash.error.trim()).chars().take(2000).collect();
    let entry = json!({
        "ts": at, "conv_id": crash.conv_id, "provider": crash.provider, "model": crash.model, "error": error,
        "elapsed_s": round2(crash.elapsed_s), "first_token_s": crash.first_token_s.map(round2),
        "thinking_chars": crash.thinking_chars, "answer_chars": crash.answer_chars,
    });
    agent_crash(api, crash.provider, crash.error, Some(crash.first_token_s.is_some())).await;
    list_error(api, "agent", &error_line(&crash), counts(crash.error)).await;
    let Ok(store) = api.repos.store().await else { return };
    let _ = importers::ensure(store, &crate::app_data_dir(), "logs").await;
    if events::insert(store, KIND.into(), at, crash.provider.into(), error, entry).await.is_ok() {
        let _ = events::trim(store, KIND.into(), now() - MAX_AGE_S, MAX_ENTRIES).await;
    }
}

/// The line of a coding agent's turn that failed; None for an end that is no failure, a plan
/// limit and a sign-in among them.
fn failed_line(agent: &str, reason: &str, detail: &str) -> Option<String> {
    let agent = Some(agent.trim()).filter(|agent| !agent.is_empty()).unwrap_or("coding agent");
    ["error", "timeout"].contains(&turn_outcome(reason, detail)).then(|| format!("{agent} turn failed ({}): {}", turn_reason(detail), detail.trim()))
}

/// A coding agent's turn that failed, under Settings → Errors (`ducky_get_errors` reads it too):
/// it runs in the plugin host, and its `chat.turn` says only `cli_exit_1`. The line stays on this
/// PC; it is not counted a second time.
pub async fn coding_turn_failed(api: &Api, conv_id: &str, reason: &str, detail: &str) {
    if failed_line("", reason, detail).is_none() {
        return;
    }
    let chat = crate::agent::plans::team::chat(api, conv_id).await.unwrap_or_default();
    if let Some(line) = failed_line(chat["coding_agent"].as_str().unwrap_or_default(), reason, detail) {
        list_error(api, "agent", &line, false).await;
    }
}

/// `read_crashes`: the records, newest first.
pub async fn read_crashes(api: &Api, limit: i64) -> Vec<Value> {
    let Ok(store) = api.repos.store().await else { return Vec::new() };
    let _ = importers::ensure(store, &crate::app_data_dir(), "logs").await;
    let rows = events::newest(store, KIND.into(), limit, None).await.unwrap_or_default();
    rows.into_iter().map(|row| row["payload"].clone()).filter(crate::store::pyjson::truthy).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_turns_line_says_when_and_why_and_a_limit_is_not_counted() {
        let crash = |first_token_s| Crash { conv_id: "c", provider: "anthropic", model: "m", error: " Error code: 400 - bad request ", thinking_chars: 0, answer_chars: 0, elapsed_s: 12.34, first_token_s };
        assert_eq!(error_line(&crash(None)), "turn crashed after 12.3s (first token n/a): Error code: 400 - bad request");
        assert_eq!(error_line(&crash(Some(1.26))), "turn crashed after 12.3s (first token 1.3s): Error code: 400 - bad request");
        assert!(counts("Error code: 400 - bad request") && !counts("HTTP 429 Too Many Requests"));
    }

    #[test]
    fn a_coding_agents_failed_turn_keeps_its_last_words() {
        let said = "Codex exited with code 1: config.toml line 3 | unknown field";
        assert_eq!(failed_line("codex", "error", said).as_deref(), Some("codex turn failed (cli_exit_1): Codex exited with code 1: config.toml line 3 | unknown field"));
        assert_eq!(failed_line(" ", "error", "").as_deref(), Some("coding agent turn failed (no_text): "));
        for (reason, detail) in [("done", ""), ("cancelled", ""), ("needs_login", "Sign in to Codex"), ("error", "You've hit your usage limit")] {
            assert_eq!(failed_line("codex", reason, detail), None, "{reason}");
        }
    }
}
