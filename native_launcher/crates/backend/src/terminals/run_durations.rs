//! How long agent runs took, so a run whose agent named no length still gets a progress bar
//! (`frontend/ui_web/terminal/run_durations.py`).
//!
//! Keyed by (tool, first 80 characters of the command with numbers stripped): the last few
//! real durations each, in one small JSON next to Ducky's other per-user state.

use std::path::PathBuf;
use std::sync::{LazyLock, Mutex};

use regex::Regex;
use serde_json::{Map, Value};

const KEEP: usize = 5;
/// ponytail: oldest commands drop past this many; the file stays a few KB.
const MAX_KEYS: usize = 200;

static DIGITS: LazyLock<Regex> = LazyLock::new(|| Regex::new("[0-9]+").expect("digits"));
static LOCK: Mutex<()> = Mutex::new(());

/// A test run (a waited command records its length) keeps its own file, never the person's.
fn path() -> PathBuf {
    if cfg!(test) {
        return std::env::temp_dir().join(format!("ducky-run-durations-{}", std::process::id())).join("run_durations.json");
    }
    crate::app_data_dir().join("run_durations.json")
}

pub fn key(tool: &str, command: &str) -> String {
    let head: String = command.trim().chars().take(80).collect();
    format!("{tool}|{}", DIGITS.replace_all(&head, ""))
}

#[allow(clippy::disallowed_methods)] // called in spawn_blocking
fn load() -> Map<String, Value> {
    std::fs::read_to_string(path()).ok().and_then(|text| serde_json::from_str::<Value>(&text).ok()).and_then(|data| data.as_object().cloned()).unwrap_or_default()
}

/// Python's `round(x, 2)`.
fn round2(seconds: f64) -> f64 {
    format!("{seconds:.2}").parse().unwrap_or(seconds)
}

/// `data` with one more run of `key`: its last [`KEEP`], moved to the end (the newest), and
/// the oldest keys past [`MAX_KEYS`] dropped.
pub fn recorded(mut data: Map<String, Value>, key: &str, seconds: f64) -> Map<String, Value> {
    let mut runs = data.shift_remove(key).and_then(|runs| runs.as_array().cloned()).unwrap_or_default();
    runs.push(round2(seconds).into());
    let runs = runs.split_off(runs.len().saturating_sub(KEEP));
    data.insert(key.to_string(), Value::Array(runs));
    while data.len() > MAX_KEYS {
        let Some(oldest) = data.keys().next().cloned() else { break };
        data.shift_remove(&oldest);
    }
    data
}

/// (expected run length in ms, estimated) from `data`; (0, false) when nothing is known.
pub fn expected_in(data: &Map<String, Value>, key: &str, expect_minutes: f64) -> (i64, bool) {
    if expect_minutes > 0.0 {
        return ((expect_minutes * 60_000.0).round_ties_even() as i64, false);
    }
    let mut runs: Vec<f64> = data.get(key).and_then(Value::as_array).into_iter().flatten().filter(|run| run.is_number()).filter_map(Value::as_f64).collect();
    if runs.is_empty() {
        return (0, false);
    }
    runs.sort_by(f64::total_cmp);
    let mid = runs.len() / 2;
    let median = if runs.len() % 2 == 1 { runs[mid] } else { (runs[mid - 1] + runs[mid]) / 2.0 };
    ((median * 1000.0).round_ties_even() as i64, true)
}

/// Blocking (a small file): call from `spawn_blocking`. Written through a temp file beside
/// it; a progress estimate is never worth failing a run, so a failed write is let go.
#[allow(clippy::disallowed_methods)] // called in spawn_blocking
pub fn record(tool: &str, command: &str, seconds: f64) {
    let _held = LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let data = recorded(load(), &key(tool, command), seconds);
    let path = path();
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let tmp = path.with_file_name(format!("run_durations.{}.tmp", std::process::id()));
    if std::fs::write(&tmp, Value::Object(data).to_string()).is_ok() && std::fs::rename(&tmp, &path).is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
}

/// Blocking (a small file): call from `spawn_blocking`.
pub fn expected_ms(tool: &str, command: &str, expect_minutes: f64) -> (i64, bool) {
    if expect_minutes > 0.0 {
        return expected_in(&Map::new(), "", expect_minutes);
    }
    let _held = LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    expected_in(&load(), &key(tool, command), 0.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_last_five_runs_give_the_median_and_old_commands_drop() {
        assert_eq!(key("ducky_terminal_run", "  cargo test -p x 12 --jobs 4  "), "ducky_terminal_run|cargo test -p x  --jobs ");
        let mut data = Map::new();
        for seconds in [10.0, 20.0, 30.0, 40.0, 50.0, 60.004] {
            data = recorded(data, "t|a", seconds);
        }
        assert_eq!(data["t|a"], json!([20.0, 30.0, 40.0, 50.0, 60.0]));
        assert_eq!(expected_in(&data, "t|a", 0.0), (40_000, true));
        assert_eq!(expected_in(&recorded(Map::new(), "t|b", 1.0), "t|b", 0.0), (1000, true));
        assert_eq!(expected_in(&data, "t|a", 1.5), (90_000, false));
        assert_eq!(expected_in(&data, "t|none", 0.0), (0, false));
        let mut many = Map::new();
        for n in 0..=MAX_KEYS {
            many = recorded(many, &format!("t|{n}"), 1.0);
        }
        assert_eq!(many.len(), MAX_KEYS);
        assert!(!many.contains_key("t|0") && many.keys().next_back().map(String::as_str) == Some("t|200"));
        // A run recorded again moves to the end: it is the newest.
        let again = recorded(many, "t|1", 2.0);
        assert_eq!(again.keys().next_back().map(String::as_str), Some("t|1"));
    }
}
