//! The always-on trace ring (`frontend/perf_trace.py`): every traced call goes in a ring of
//! the last [`RING_SIZE`]; the notable ones also become `perf` event rows, stored together
//! at the next [`tick`]. `ducky_perf_report` is built from the ring ([`write_report`]).
//! `crate::perf::trace` keeps its own rows and puts each call here with [`remember`].
//!
//! An entry is a kind, a name and timings (plus the sizes and counts its caller adds):
//! never message text or account data.

use std::collections::VecDeque;
use std::sync::{LazyLock, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};

use super::{boot, events, now};
use crate::store::pyjson::{pystr, truthy};
use crate::store::{kv, Store};

pub const RING_SIZE: usize = 2000;
const MAX_SESSIONS: i64 = 10;
/// How often the app should call [`tick`] (`REPORT_INTERVAL_SEC`).
pub const REPORT_INTERVAL: Duration = Duration::from_secs(15);
const QUEUE_DEPTH_NOTABLE: f64 = 8.0;
const PAYLOAD_BYTES_NOTABLE: f64 = 32_768.0;
const MAX_PENDING_ROWS: usize = 5000;
const TRIM_EVERY: Duration = Duration::from_secs(3600);
/// Rows a frozen app may never get to store: stored the moment they happen.
const WRITE_NOW_KINDS: [&str; 1] = ["ui_js_stall"];

/// A call at least this slow is stored as a row (`SLOW_MS`; 50 ms for any other kind).
fn slow_ms(kind: &str) -> f64 {
    match kind {
        "ui_js" => 16.0,
        "push_flush" => 25.0,
        "conv_save" => 50.0,
        "listener_cmd" => 100.0,
        "tool_push" | "ui_stall" | "ui_frame" | "ui_js_stall" | "boot" => 0.0,
        _ => 50.0,
    }
}

/// `float(value or 0)`.
pub(super) fn num(value: &Value) -> f64 {
    match value {
        Value::Number(n) => n.as_f64().unwrap_or(0.0),
        Value::Bool(b) => f64::from(u8::from(*b)),
        Value::String(raw) => raw.trim().parse().unwrap_or(0.0),
        _ => 0.0,
    }
}

fn round(value: f64, places: i32) -> f64 {
    let scale = 10f64.powi(places);
    (value * scale).round() / scale
}

/// `a or b or c ...` over fields.
fn first<'a>(entry: &'a Value, names: &[&str]) -> &'a Value {
    names.iter().map(|name| &entry[*name]).find(|value| truthy(value)).unwrap_or(&Value::Null)
}

/// `_should_persist`.
fn notable(kind: &str, ms: f64, meta: &Map<String, Value>) -> bool {
    let field = |name: &str| meta.get(name).map_or(0.0, num);
    let bytes = ["payload_bytes", "js_bytes", "result_bytes"].iter().map(|name| meta.get(*name).unwrap_or(&Value::Null)).find(|v| truthy(v)).map_or(0.0, num);
    let persist_at = if kind == "ui_js" { 512.0 * 1024.0 } else { PAYLOAD_BYTES_NOTABLE };
    ms >= slow_ms(kind) || field("queue_depth").trunc() >= QUEUE_DEPTH_NOTABLE || bytes.trunc() >= persist_at || field("event_count").trunc() >= 50.0 || field("oldest_event_age_ms") >= 100.0
}

/// `_percentile`: linear between the two nearest of the sorted values.
pub(super) fn percentile(sorted: &[f64], p: f64) -> f64 {
    match sorted {
        [] => 0.0,
        [one] => *one,
        _ => {
            let k = (sorted.len() - 1) as f64 * (p / 100.0);
            let f = k as usize;
            let c = (f + 1).min(sorted.len() - 1);
            if f == c {
                sorted[f]
            } else {
                sorted[f] + (sorted[c] - sorted[f]) * (k - f as f64)
            }
        }
    }
}

/// The ring and the rows waiting to be stored.
#[derive(Default)]
pub struct Ring {
    entries: VecDeque<Value>,
    pending: Vec<Value>,
    seq: u64,
    reported: u64,
    last_trim: Option<Instant>,
}

impl Ring {
    /// One entry in the ring; nothing is stored.
    fn remember(&mut self, at: f64, kind: &str, name: &str, ms: f64, meta: Map<String, Value>) {
        let mut entry = Map::new();
        entry.insert("ts".into(), json!(at));
        entry.insert("kind".into(), json!(kind));
        entry.insert("name".into(), json!(if name.is_empty() { kind } else { name }));
        entry.insert("duration_ms".into(), json!(round(ms, 3)));
        entry.extend(meta.into_iter().filter(|(_, value)| !value.is_null()));
        self.entries.push_back(Value::Object(entry));
        while self.entries.len() > RING_SIZE {
            self.entries.pop_front();
        }
        self.seq += 1;
    }

    /// `trace`: one entry; true when it should be stored at once.
    fn record(&mut self, session: &str, at: f64, kind: &str, name: &str, ms: f64, meta: Map<String, Value>) -> bool {
        let persist = notable(kind, ms, &meta);
        self.remember(at, kind, name, ms, meta);
        if persist {
            let entry = self.entries.back().cloned().unwrap_or_default();
            self.pending.push(json!({"ts": at, "source": session, "message": entry["name"], "payload": entry}));
            if self.pending.len() > MAX_PENDING_ROWS {
                self.pending.remove(0);
            }
        }
        persist && WRITE_NOW_KINDS.contains(&kind)
    }

    /// Calls came in since the last saved report, or rows wait to be stored.
    fn due(&self) -> bool {
        self.seq != self.reported || !self.pending.is_empty()
    }

    /// `summary`: the ring by kind, its slowest entries and what they point at.
    fn summary(&self, session: &str, top_n: usize, at: f64, iso: String) -> Value {
        let mut by_kind: Vec<(String, Vec<f64>)> = Vec::new();
        for entry in &self.entries {
            let kind = if truthy(&entry["kind"]) { pystr(&entry["kind"]) } else { "unknown".into() };
            let ms = num(&entry["duration_ms"]);
            match by_kind.iter_mut().find(|(seen, _)| *seen == kind) {
                Some((_, all)) => all.push(ms),
                None => by_kind.push((kind, vec![ms])),
            }
        }
        let mut kinds = Map::new();
        for (kind, mut all) in by_kind {
            all.sort_by(f64::total_cmp);
            kinds.insert(
                kind,
                json!({
                    "count": all.len(),
                    "p50_ms": round(percentile(&all, 50.0), 2),
                    "p95_ms": round(percentile(&all, 95.0), 2),
                    "max_ms": round(all.last().copied().unwrap_or(0.0), 2),
                    "mean_ms": round(all.iter().sum::<f64>() / all.len() as f64, 2),
                }),
            );
        }
        let score = |entry: &Value| {
            num(&entry["duration_ms"])
                + num(first(entry, &["js_bytes", "payload_bytes", "result_bytes", "bytes"])) / 10_000.0
                + num(&entry["oldest_event_age_ms"])
                + num(&entry["queue_depth"]) * 5.0
        };
        let mut slowest: Vec<&Value> = self.entries.iter().collect();
        // Stable: equal scores keep ring order, as Python's sorted(reverse=True) does.
        slowest.sort_by(|a, b| score(b).total_cmp(&score(a)));
        slowest.truncate(top_n);
        let stalls = self.entries.iter().filter(|entry| entry["kind"] == "ui_stall" || entry["kind"] == "ui_frame").count();
        let perf = crate::app_data_dir().join("perf");
        let file = |name: String| perf.join(name).display().to_string();
        let hints = hints(&kinds, &slowest);
        json!({
            "ok": true,
            "session_id": session,
            "generated_at": at,
            "generated_at_iso": iso,
            "ring_size": self.entries.len(),
            "paths": {
                "jsonl": file(format!("{session}.jsonl")),
                "session_report": file(format!("{session}-report.json")),
                "latest_report": file("latest-report.json".into()),
                "perf_dir": perf.display().to_string(),
            },
            "kinds": kinds,
            "ui_stall_count": stalls,
            "slowest": slowest,
            "hints": hints,
        })
    }
}

/// `_hints`: what the numbers point at.
fn hints(kinds: &Map<String, Value>, slowest: &[&Value]) -> Vec<String> {
    let stat = |kind: &str, field: &str| kinds.get(kind).map_or(0.0, |row| num(&row[field]));
    let mut out = Vec::new();
    if stat("ui_js", "p95_ms") >= 50.0 {
        out.push("ui_js p95 is high — WebView2 evaluate_js is stalling (UI thread busy or huge payloads).".to_string());
    }
    let sizes = ["js_bytes", "payload_bytes", "result_bytes"];
    if let Some(entry) = slowest.iter().take(5).find(|entry| num(first(entry, &sizes)).trunc() >= PAYLOAD_BYTES_NOTABLE) {
        let source = if truthy(&entry["source"]) { format!(" ({})", pystr(&entry["source"])) } else { String::new() };
        out.push(format!("Large payload on {}/{}{source}: {} bytes.", pystr(&entry["kind"]), pystr(&entry["name"]), pystr(first(entry, &sizes))));
    }
    if stat("push_flush", "max_ms") >= 100.0 {
        out.push("push_flush max is high — agent event batcher backlog.".into());
    }
    if stat("conv_save", "p95_ms") >= 100.0 {
        out.push("conv_save is slow — large chat JSON writes on disk.".into());
    }
    if stat("listener_cmd", "p95_ms") >= 500.0 {
        out.push("listener_cmd p95 is high — UEFN main-thread commands blocking the agent.".into());
    }
    if out.is_empty() && !kinds.is_empty() {
        out.push("No strong stall signal yet — reproduce lag and re-check latest-report.json.".into());
    }
    out
}

static RING: LazyLock<Mutex<Ring>> = LazyLock::new(Mutex::default);

/// `session-<local stamp>-<pid>`, the `source` of this process's rows.
static SESSION: LazyLock<String> = LazyLock::new(|| {
    let stamp = boot::local_all("%Y%m%d-%H%M%S", &[now()]).pop().unwrap_or_default();
    format!("session-{stamp}-{}", std::process::id())
});

/// What [`RING`] holds, for the memory report.
pub fn held() -> usize {
    let ring = ring();
    ring.entries.iter().chain(&ring.pending).map(super::heap::held).sum()
}

fn ring() -> MutexGuard<'static, Ring> {
    RING.lock().unwrap_or_else(|e| e.into_inner())
}

/// Trace one call. Never fails or blocks its caller beyond the ring's lock.
pub fn record(kind: &str, name: &str, ms: f64, meta: Map<String, Value>) {
    let now_due = ring().record(&SESSION, now(), kind, name, ms, meta);
    if now_due {
        if let (Ok(runtime), Some(api)) = (tokio::runtime::Handle::try_current(), crate::bridge::island_host::app()) {
            let api = std::sync::Arc::clone(api);
            runtime.spawn(async move {
                if let Ok(store) = api.repos.store().await {
                    flush(store).await;
                }
            });
        }
    }
}
/// `crate::perf::trace`'s half: the call goes in the ring only, its row (when it is worth
/// one) is stored there. A lock and a push: cheap enough for every call.
pub fn remember(kind: &str, name: &str, ms: f64, meta: Map<String, Value>) {
    ring().remember(now(), kind, name, ms, meta);
}

/// [`tick`] has something to save; a quiet app reads false and writes nothing.
pub fn changed() -> bool {
    ring().due()
}

/// The longest `duration_ms` the ring holds for `kind`/`name`, for tests that drive a caller.
#[cfg(test)]
pub fn longest(kind: &str, name: &str) -> Option<f64> {
    ring().entries.iter().filter(|entry| entry["kind"] == kind && entry["name"] == name).map(|entry| num(&entry["duration_ms"])).reduce(f64::max)
}

/// A plugin reply this big is worth a trace line: the window parses all of it at once.
pub const PLUGIN_REPLY_BIG_BYTES: usize = 64 * 1024;

/// Where a plugin call's reply came from, as its trace line names it.
pub fn plugin_rpc_source(plugin: &str, method: &str) -> String {
    let or_unknown = |part: &str| if part.is_empty() { "?".to_string() } else { part.to_string() };
    format!("plugin_call:{}.{}", or_unknown(plugin), or_unknown(method))
}

/// `trace_big_plugin_reply`: a `ui_js_big` line for a plugin reply over 64 KB. Returns its size.
pub fn trace_big_plugin_reply(plugin: &str, method: &str, js_bytes: usize) -> usize {
    if js_bytes > PLUGIN_REPLY_BIG_BYTES {
        let source = plugin_rpc_source(plugin, method);
        let mut meta = Map::new();
        meta.insert("source".into(), json!(source));
        meta.insert("js_bytes".into(), json!(js_bytes));
        record("ui_js_big", &source, 0.0, meta);
    }
    js_bytes
}


/// Empty the ring (stored rows stay).
pub fn clear() {
    ring().entries.clear();
}

/// `summary(top_n=25)` of the ring as it is now.
pub fn summary() -> Value {
    let at = now();
    let iso = boot::local_all("%Y-%m-%dT%H:%M:%S", &[at]).pop().unwrap_or_default();
    ring().summary(&SESSION, 25, at, iso)
}

/// `_flush_rows`: store the waiting rows in one write; trim at most hourly.
pub async fn flush(store: &Store) {
    let rows = std::mem::take(&mut ring().pending);
    if rows.is_empty() || events::insert_many(store, "perf".into(), rows).await.is_err() {
        return;
    }
    let due = {
        let mut ring = ring();
        let due = ring.last_trim.is_none_or(|at| at.elapsed() >= TRIM_EVERY);
        if due {
            ring.last_trim = Some(Instant::now());
        }
        due
    };
    if due {
        let _ = events::trim(store, "perf".into(), now() - 7.0 * 86400.0, 50_000).await;
    }
}

/// `write_report`: store the waiting rows, then save the summary as the latest report and
/// this session's.
pub async fn write_report(store: &Store) -> Value {
    flush(store).await;
    let seq = ring().seq;
    let report = summary();
    ring().reported = seq;
    let _ = kv::set_doc(store, "cache_docs", "perf_report_latest".into(), report.clone()).await;
    let _ = kv::set_doc(store, "cache_docs", format!("perf_report:{}", *SESSION), report.clone()).await;
    report
}

/// `_report_if_changed`: the report tick, every [`REPORT_INTERVAL`] and at exit.
pub async fn tick(store: &Store) {
    flush(store).await;
    let changed = {
        let ring = ring();
        ring.seq != ring.reported
    };
    if changed {
        write_report(store).await;
    }
}

/// `_prune_old_session_docs`: keep the newest sessions' report docs; once at start. How many went.
pub async fn prune_sessions(store: &Store) -> usize {
    kv::prune_docs(store, "cache_docs", "perf_report:session-".into(), MAX_SESSIONS).await.unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta(value: Value) -> Map<String, Value> {
        value.as_object().cloned().unwrap_or_default()
    }

    #[test]
    fn the_ring_wraps_at_its_size_and_clear_empties_it() {
        let mut ring = Ring::default();
        for n in 0..RING_SIZE + 5 {
            ring.record("s", 1.0, "ui_js", &format!("call{n}"), 1.0, Map::new());
        }
        assert_eq!(ring.entries.len(), RING_SIZE);
        assert_eq!(ring.entries[0]["name"], "call5");
        assert!(ring.pending.is_empty(), "fast small calls are not stored");
        ring.entries.clear();
        assert_eq!(ring.summary("s", 25, 1.0, String::new())["ring_size"], 0);
    }

    #[test]
    fn notable_calls_wait_to_be_stored_and_a_stall_dump_goes_at_once() {
        let mut ring = Ring::default();
        assert!(!ring.record("s", 1.0, "conv_save", "c", 80.0, meta(json!({"note": null}))));
        assert!(ring.record("s", 1.0, "ui_js_stall", "", 0.0, Map::new()));
        assert_eq!(ring.pending.len(), 2);
        assert_eq!(ring.pending[0]["payload"], json!({"ts": 1.0, "kind": "conv_save", "name": "c", "duration_ms": 80.0}));
        assert_eq!(ring.entries[1]["name"], "ui_js_stall");
    }

    #[test]
    fn ten_calls_with_one_slow_give_a_report_that_names_the_slow_one() {
        let mut ring = Ring::default();
        for n in 0..10 {
            ring.remember(1.0, "panel_call", &format!("method{n}"), if n == 6 { 900.0 } else { 2.0 }, Map::new());
        }
        let out = ring.summary("s", 25, 1.0, String::new());
        assert_eq!((out["ring_size"].clone(), out["kinds"]["panel_call"]["count"].clone()), (json!(10), json!(10)));
        assert_eq!(out["slowest"][0]["name"], "method6");
        assert!(ring.pending.is_empty(), "remember stores no rows: crate::perf::trace does");
    }

    #[test]
    fn a_quiet_ring_has_nothing_to_save() {
        let mut ring = Ring::default();
        assert!(!ring.due());
        ring.remember(1.0, "panel_call", "get_chats", 3.0, Map::new());
        assert!(ring.due());
        ring.reported = ring.seq;
        assert!(!ring.due(), "saved once, then quiet again");
        ring.record("s", 1.0, "conv_save", "c", 80.0, Map::new());
        ring.reported = ring.seq;
        assert!(ring.due(), "a row still waits to be stored");
    }

    #[test]
    fn a_plugin_reply_over_64_kb_is_traced_and_a_small_one_is_not() {
        assert_eq!(trace_big_plugin_reply("perf-test-plugin", "big", PLUGIN_REPLY_BIG_BYTES + 1), PLUGIN_REPLY_BIG_BYTES + 1);
        trace_big_plugin_reply("perf-test-plugin", "small", 1_000);
        assert!(longest("ui_js_big", "plugin_call:perf-test-plugin.big").is_some());
        assert!(longest("ui_js_big", "plugin_call:perf-test-plugin.small").is_none());
    }

    #[test]
    fn the_summary_has_pythons_shape_and_numbers() {
        let mut ring = Ring::default();
        ring.record("s", 1.0, "ui_js", "a", 10.0, meta(json!({"js_bytes": 40_000, "source": "get_chats"})));
        ring.record("s", 1.0, "ui_js", "b", 90.0, Map::new());
        ring.record("s", 1.0, "conv_save", "c", 120.0, Map::new());
        let out = ring.summary("s", 25, 1.0, "iso".into());
        let keys: Vec<&str> = out.as_object().unwrap().keys().map(String::as_str).collect();
        assert_eq!(keys, ["ok", "session_id", "generated_at", "generated_at_iso", "ring_size", "paths", "kinds", "ui_stall_count", "slowest", "hints"]);
        assert_eq!(out["kinds"]["ui_js"], json!({"count": 2, "p50_ms": 50.0, "p95_ms": 86.0, "max_ms": 90.0, "mean_ms": 50.0}));
        assert_eq!(out["slowest"][0]["name"], "c");
        assert_eq!(
            out["hints"],
            json!([
                "ui_js p95 is high — WebView2 evaluate_js is stalling (UI thread busy or huge payloads).",
                "Large payload on ui_js/a (get_chats): 40000 bytes.",
                "conv_save is slow — large chat JSON writes on disk."
            ])
        );
    }
}
