//! How a tool call runs: the hammer guard that stops a call failing the same way again
//! (`hammer_guard.py`), a Stop- and time-limited wait (`tool_writes.await_cancellable`) and
//! one lane per plugin so its calls run in turn (`tool_lanes.call_registered_tool`).
//!
//! `tool_writes.off_loop` is `tokio::task::spawn_blocking`; its spill-and-journal is
//! `tools::core::spill` plus the tool record (see the hand-off in the plan notes).

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use regex::Regex;
use serde_json::{json, Value};

use super::run::Cancel;
use crate::store::pyjson::{dumps, float_repr};

// ---- the hammer guard ----------------------------------------------------------------

pub const STOP_THRESHOLD: u32 = 3;
pub const STOP_TEXT: &str = "STOP: this exact call has failed 3 times with the same error. Do not retry it. \
Read the schema above, change the arguments or the approach, or ask the user.";

static DIGITS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\d+").unwrap());
static QUOTED: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#""[^"]*"|'[^']*'"#).unwrap());
static WS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s+").unwrap());

/// conv_id → tool → (streak key, count).
static STREAKS: LazyLock<Mutex<HashMap<String, HashMap<String, (String, u32)>>>> = LazyLock::new(Mutex::default);

fn streaks() -> std::sync::MutexGuard<'static, HashMap<String, HashMap<String, (String, u32)>>> {
    STREAKS.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Quoted strings and digits stripped, spaces collapsed, lowercased, the first 200 chars.
pub fn normalize_error(text: &str) -> String {
    let s = QUOTED.replace_all(text, "");
    let s = DIGITS.replace_all(&s, "");
    WS.replace_all(&s, " ").trim().to_lowercase().chars().take(200).collect()
}

pub fn streak_key(tool: &str, error: &str) -> String {
    format!("{tool}\0{}", normalize_error(error))
}

/// A success of this tool ends its own streak in `conv_id`; other tools keep theirs.
pub fn note_success(conv_id: &str, tool: &str) {
    let mut all = streaks();
    if let Some(per_tool) = all.get_mut(conv_id) {
        per_tool.remove(tool);
        if per_tool.is_empty() {
            all.remove(conv_id);
        }
    }
}

/// A failure; the count (1-based) of the same error in a row from this tool.
pub fn note_failure(conv_id: &str, tool: &str, error: &str) -> u32 {
    let key = streak_key(tool, error);
    let mut all = streaks();
    let slot = all.entry(conv_id.to_string()).or_default().entry(tool.to_string()).or_insert((String::new(), 0));
    slot.1 = if slot.0 == key { slot.1 + 1 } else { 1 };
    slot.0 = key;
    slot.1
}

pub fn should_stop(count: u32) -> bool {
    count >= STOP_THRESHOLD
}

/// What the model gets instead of the raw error once the streak hits the threshold.
pub fn stop_payload(error: &str, schema: &Value) -> String {
    dumps(&json!({"error": error, "input_schema": schema, "STOP": STOP_TEXT}))
}

/// The words added below a failing answer once [`should_stop`]: the call already ran, so the
/// answer keeps its own error and these follow it. With other arguments each time the call
/// is not "exact", so these name the tool and how often it failed instead of [`STOP_TEXT`].
pub fn stop_words(tool: &str, times: u32, schema: Option<&Value>) -> String {
    let args = schema.map(|s| format!(" Its arguments: {}.", dumps(s))).unwrap_or_default();
    format!("STOP: {tool} has failed {times} times in a row with the same error. Do not call it again the same way.{args} Change the arguments or the approach, or ask the user.")
}

pub fn reset_all() {
    streaks().clear();
}

/// The chat's run ended: its streaks go with it (one entry per chat ever run, otherwise).
pub fn forget(conv_id: &str) {
    streaks().remove(conv_id);
}

// ---- a Stop- and time-limited wait ---------------------------------------------------

#[derive(Debug, PartialEq)]
pub enum Ended {
    Cancelled,
    /// "Tool timed out after {timeout}s".
    TimedOut(String),
}

/// `await_cancellable`: `call`'s output; a Stop ends it (dropping the call) as `Cancelled`,
/// the time limit (at least 1 s) as `TimedOut`. A Stop already pressed never starts it.
pub async fn await_cancellable<T>(call: impl Future<Output = T>, cancel: Option<&Cancel>, timeout_s: f64) -> Result<T, Ended> {
    if cancel.is_some_and(Cancel::is_set) {
        return Err(Ended::Cancelled);
    }
    let stop = async {
        match cancel {
            Some(c) => c.wait().await,
            None => std::future::pending().await,
        }
    };
    let limit = Duration::from_secs_f64(timeout_s.max(1.0));
    tokio::select! {
        out = tokio::time::timeout(limit, call) => out.map_err(|_| Ended::TimedOut(format!("Tool timed out after {}s", float_repr(timeout_s)))),
        _ = stop => Err(Ended::Cancelled),
    }
}

// ---- one lane per plugin -------------------------------------------------------------

static LANES: LazyLock<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>> = LazyLock::new(Mutex::default);

/// `call_registered_tool`'s lanes: a plugin's calls run one after another, a core tool's
/// (owner "ducky") each on its own.
pub async fn in_lane<T>(owner: &str, call: impl Future<Output = T>) -> T {
    if owner == "ducky" {
        return call.await;
    }
    let lane = Arc::clone(LANES.lock().unwrap_or_else(std::sync::PoisonError::into_inner).entry(owner.to_string()).or_default());
    let _turn = lane.lock().await;
    call.await
}

/// The parity probe: `calls` = [conv, tool, error, ok] in order → each call's count (0
/// for a success) and whether it stops; `normalize`; `payloads` = [error, schema].
pub fn probe(body: &Value) -> Value {
    reset_all();
    let list = |k: &str| body[k].as_array().cloned().unwrap_or_default();
    let s = |v: &Value| v.as_str().unwrap_or("").to_string();
    let counts: Vec<Value> = list("calls")
        .iter()
        .map(|c| {
            if c[3] == true {
                note_success(&s(&c[0]), &s(&c[1]));
                json!([0, false])
            } else {
                let n = note_failure(&s(&c[0]), &s(&c[1]), &s(&c[2]));
                json!([n, should_stop(n)])
            }
        })
        .collect();
    reset_all();
    json!({
        "counts": counts,
        "normalize": list("normalize").iter().map(|t| normalize_error(&s(t))).collect::<Vec<_>>(),
        "payloads": list("payloads").iter().map(|p| stop_payload(&s(&p[0]), &p[1])).collect::<Vec<_>>(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn third_identical_failure_stops_and_other_tools_do_not_reset() {
        let conv = "hammer-test";
        assert_eq!(note_failure(conv, "sync", "Error 12: 'x' missing"), 1);
        note_success(conv, "status");
        assert_eq!(note_failure(conv, "sync", "error 99: \"y\" missing"), 2);
        let n = note_failure(conv, "sync", "Error 7:   'z'  missing");
        assert!(should_stop(n));
        note_success(conv, "sync");
        assert_eq!(note_failure(conv, "sync", "other"), 1);
        assert_eq!(normalize_error("  Foo 12 'bar'  BAZ "), "foo baz");
        assert!(stop_payload("e", &json!({"type": "object"})).starts_with("{\"error\": \"e\", \"input_schema\": {\"type\": \"object\"}, \"STOP\""));
    }

    #[test]
    fn the_stop_words_name_the_tool_how_often_it_failed_and_its_arguments() {
        let words = stop_words("sync", 4, Some(&json!({"type": "object"})));
        assert!(words.starts_with("STOP: sync has failed 4 times in a row with the same error."), "{words}");
        assert!(words.contains(" Its arguments: {\"type\": \"object\"}. "), "{words}");
        assert!(!stop_words("sync", 3, None).contains("Its arguments"));
    }

    #[tokio::test]
    async fn waits_end_on_stop_or_time_and_lanes_take_turns() {
        assert_eq!(await_cancellable(async { 5 }, None, 1.0).await, Ok(5));
        let late = await_cancellable(tokio::time::sleep(Duration::from_secs(5)), None, 0.0).await;
        assert_eq!(late, Err(Ended::TimedOut("Tool timed out after 0.0s".into())), "the limit is at least 1 s");
        let (stop, cancel) = Cancel::new();
        stop.send(true).unwrap();
        assert_eq!(await_cancellable(async { 1 }, Some(&cancel), 60.0).await, Err(Ended::Cancelled));
        let (stop, cancel) = Cancel::new();
        let waiting = await_cancellable(std::future::pending::<()>(), Some(&cancel), 60.0);
        let pressed = async {
            tokio::time::sleep(Duration::from_millis(20)).await;
            stop.send(true).unwrap();
        };
        assert_eq!(tokio::join!(waiting, pressed).0, Err(Ended::Cancelled));

        let order = Arc::new(Mutex::new(Vec::new()));
        let job = |tag: &'static str, ms: u64| {
            let order = Arc::clone(&order);
            in_lane("plugin-x", async move {
                order.lock().unwrap().push(format!("{tag}+"));
                tokio::time::sleep(Duration::from_millis(ms)).await;
                order.lock().unwrap().push(format!("{tag}-"));
            })
        };
        tokio::join!(job("a", 30), job("b", 1));
        assert_eq!(*order.lock().unwrap(), ["a+", "a-", "b+", "b-"]);
    }
}
