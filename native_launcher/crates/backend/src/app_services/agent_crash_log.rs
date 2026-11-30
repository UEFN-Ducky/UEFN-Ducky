//! Agent turns that crashed or stalled (`frontend/agent_crash_log.py`): the error, the timing
//! and how much had streamed, as `events` rows of kind `agent_crash`. The transcript is the
//! person's chat and never goes in a log, only its length.

use serde_json::{json, Value};

use crate::api::privacy::scrub;
use crate::api::usage::app_events::agent_crash;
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

/// `record_crash`: one row, its usage count, and the log kept to 14 days and 500 rows.
pub async fn record_crash(api: &Api, crash: Crash<'_>) {
    let at = now();
    let error: String = scrub(crash.error.trim()).chars().take(2000).collect();
    let entry = json!({
        "ts": at, "conv_id": crash.conv_id, "provider": crash.provider, "model": crash.model, "error": error,
        "elapsed_s": round2(crash.elapsed_s), "first_token_s": crash.first_token_s.map(round2),
        "thinking_chars": crash.thinking_chars, "answer_chars": crash.answer_chars,
    });
    agent_crash(api, crash.provider, crash.error, Some(crash.first_token_s.is_some())).await;
    let Ok(store) = api.repos.store().await else { return };
    let _ = importers::ensure(store, &crate::app_data_dir(), "logs").await;
    if events::insert(store, KIND.into(), at, crash.provider.into(), error, entry).await.is_ok() {
        let _ = events::trim(store, KIND.into(), now() - MAX_AGE_S, MAX_ENTRIES).await;
    }
}

/// `read_crashes`: the records, newest first.
pub async fn read_crashes(api: &Api, limit: i64) -> Vec<Value> {
    let Ok(store) = api.repos.store().await else { return Vec::new() };
    let _ = importers::ensure(store, &crate::app_data_dir(), "logs").await;
    let rows = events::newest(store, KIND.into(), limit, None).await.unwrap_or_default();
    rows.into_iter().map(|row| row["payload"].clone()).filter(crate::store::pyjson::truthy).collect()
}
