//! What the app reports about itself, as agent tools (`ducky_panel.py`: `ducky_get_errors`,
//! `ducky_perf_report`, `ducky_memory_report`; `verse_stats.summarize`;
//! `perf_trace.per_process_report`; `busy_pc.freeze_cause`).
//!
//! Every line read back is already scrubbed where it is stored, and scrubbed again here; no
//! report carries the account.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};

use super::perf::{self, num, percentile};
use super::{events, now, scrub, settle_log, text as as_text, Api, ERRORS};
use crate::store::pyjson::{pystr, repr, truthy};
use crate::tools::core::{arg_bool, text, tool_json};
use crate::tools::Run;

/// The perf and error rows one report reads (`PER_PROCESS_ROW_CAP`).
const ROW_CAP: i64 = 20_000;
/// A window freeze longer than this was the page itself, not the screen (`busy_pc.BLOCKED_MS`).
const BLOCKED_MS: f64 = 50.0;
const MB: f64 = 1024.0 * 1024.0;

/// The agent tools here, in `tools::table()`'s shape.
pub fn tools() -> HashMap<&'static str, Run> {
    macro_rules! table {
        ($($name:ident,)*) => {
            HashMap::from([$((stringify!($name), (|args, who| Box::pin($name(args, who))) as Run),)*])
        };
    }
    table! {
        ducky_get_errors,
        ducky_perf_report,
        ducky_memory_report,
    }
}

fn answer(value: Value, args: &Value) -> Value {
    text(tool_json(&value, arg_bool(args, "pretty")))
}

fn app() -> Option<&'static Arc<Api>> {
    crate::bridge::island_host::app()
}

/// `round(value, places)`.
fn round(value: f64, places: i32) -> f64 {
    let scale = 10f64.powi(places);
    (value * scale).round() / scale
}

/// `collections.Counter`: counts in the order first seen; `most_common` by count, ties kept.
#[derive(Default)]
struct Counter(Vec<(String, f64)>);

impl Counter {
    fn add(&mut self, key: String, n: f64) {
        match self.0.iter_mut().find(|(seen, _)| *seen == key) {
            Some((_, count)) => *count += n,
            None => self.0.push((key, n)),
        }
    }

    fn most_common(&self) -> Vec<(String, f64)> {
        let mut out = self.0.clone();
        out.sort_by(|a, b| b.1.total_cmp(&a.1));
        out
    }

    fn total(&self) -> f64 {
        self.0.iter().map(|(_, n)| n).sum()
    }
}

fn counted(rows: &[(String, f64)]) -> Value {
    Value::Object(rows.iter().map(|(key, n)| (key.clone(), json!(*n as i64))).collect())
}

// --------------------------------------------------------------------------- errors

/// `int(n)` for a Verse error count: a whole number, or none.
fn whole(value: &Value) -> Option<f64> {
    match value {
        Value::Number(n) => n.as_i64().map(|n| n as f64).or_else(|| n.as_f64().map(f64::trunc)),
        Value::Bool(b) => Some(f64::from(u8::from(*b))),
        Value::String(raw) => raw.trim().parse::<i64>().ok().map(|n| n as f64),
        _ => None,
    }
}

/// `verse_stats.summarize`: the last 30 days of Verse builds with errors and failed Verse tools.
async fn verse_stats(store: &crate::store::Store) -> Value {
    let days = 30;
    let since = now() - f64::from(days) * 86400.0;
    let rows = events::newest(store, "verse_stat".into(), 100_000, Some(since)).await.unwrap_or_default();
    let (mut by_code, mut by_tool, mut by_file) = (Counter::default(), Counter::default(), Counter::default());
    let (mut compiles, mut tool_failures) = (0, 0);
    for entry in rows.iter().map(|row| &row["payload"]).filter(|payload| truthy(payload)) {
        match entry["kind"].as_str() {
            Some("compile") => {
                compiles += 1;
                for (code, n) in entry["codes"].as_object().into_iter().flatten() {
                    if let Some(n) = whole(n) {
                        by_code.add(code.clone(), n);
                    }
                }
                for file in entry["files"].as_array().into_iter().flatten() {
                    by_file.add(pystr(file), 1.0);
                }
            }
            Some("tool_failure") => {
                tool_failures += 1;
                let tool = if truthy(&entry["tool"]) { pystr(&entry["tool"]) } else { "?".into() };
                by_tool.add(tool, 1.0);
            }
            _ => {}
        }
    }
    let files: Vec<Value> = by_file.most_common().into_iter().take(10).map(|(file, n)| json!([file, n as i64])).collect();
    json!({
        "days": days,
        "path": crate::app_data_dir().join("verse_error_stats.jsonl").display().to_string(),
        "compiles_with_errors": compiles,
        "error_total": by_code.total() as i64,
        "tool_failures": tool_failures,
        "by_code": counted(&by_code.most_common()),
        "by_tool": counted(&by_tool.most_common()),
        "top_files": files,
    })
}

pub async fn ducky_get_errors(args: Value, _who: Value) -> Value {
    // ponytail: a limit that isn't a number reads the default (Python refuses the call).
    let limit = if args["limit"].is_null() { 50 } else { crate::tools::core::arg_int(&args, "limit").unwrap_or(50) }.clamp(1, 200);
    let Some(store) = (match app() {
        Some(api) => api.repos.store().await.ok(),
        None => None,
    }) else {
        return answer(json!({"errors": []}), &args);
    };
    settle_log(store, ERRORS).await;
    let rows = events::newest(store, ERRORS.1.to_string(), limit, None).await.unwrap_or_default();
    let errors: Vec<Value> = rows.iter().map(|row| json!({"ts": row["ts"], "source": row["source"], "message": scrub(&as_text(&row["message"]))})).collect();
    answer(json!({"errors": errors, "verse_stats": verse_stats(store).await}), &args)
}

// --------------------------------------------------------------------------- perf

/// `_p`: the percentile of unsorted values, to one place.
fn p(values: &[f64], at: f64) -> f64 {
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    round(percentile(&sorted, at), 1)
}

fn plain_number(value: &Value) -> Option<f64> {
    value.as_f64()
}

/// `busy_pc.freeze_cause`: what the PC and the window were doing during the freezes.
fn freeze_cause(rows: &[&Value]) -> String {
    let mid = |key: &str| {
        let mut values: Vec<f64> = rows.iter().filter_map(|row| plain_number(&row[key])).collect();
        values.sort_by(f64::total_cmp);
        values.get(values.len() / 2).copied()
    };
    let parts: Vec<String> = [
        mid("pc_gpu").map(|gpu| format!("the graphics card was {:.0}% full", gpu * 100.0)),
        mid("pc_cpu").map(|cpu| format!("the CPU {cpu:.0}% busy")),
        mid("pc_free_gb").map(|free| format!("{free:.1} GB of memory was free")),
    ]
    .into_iter()
    .flatten()
    .collect();
    let mut said = Vec::new();
    if let Some((last, first)) = parts.split_last() {
        let joint = if first.is_empty() { "" } else { " and " };
        said.push(format!("During them {}{joint}{last}.", first.join(", ")));
    }
    let timed: Vec<f64> = rows.iter().filter_map(|row| plain_number(&row["blocked_ms"])).collect();
    if !timed.is_empty() {
        let busy = timed.iter().filter(|ms| **ms >= BLOCKED_MS).count();
        said.push(format!("The page itself was busy in {busy} of {}; in the others it waited for the screen.", timed.len()));
    }
    let mut panels: Vec<(String, usize)> = Vec::new();
    for panel in rows.iter().map(|row| &row["panel"]).filter(|panel| truthy(panel)).map(pystr) {
        match panels.iter_mut().find(|(seen, _)| *seen == panel) {
            Some((_, n)) => *n += 1,
            None => panels.push((panel, 1)),
        }
    }
    // `max(..., key=)`: the first of the most.
    if let Some((name, n)) = panels.iter().fold(None::<&(String, usize)>, |best, row| if best.is_none_or(|best| row.1 > best.1) { Some(row) } else { best }) {
        said.push(format!("With the {name} panel on screen: {n}."));
    }
    let soft = rows.iter().filter(|row| truthy(&row["pc_soft"])).count();
    let lit = rows.iter().filter(|row| truthy(&row["light"])).count();
    if soft > 0 {
        said.push(format!("Drawn without the graphics card: {soft}."));
    }
    if lit > 0 {
        said.push(format!("In light drawing: {lit}."));
    }
    said.join(" ")
}

/// `str(e.get("source") or e.get("name") or "?")`.
fn source_of(entry: &Value) -> String {
    [&entry["source"], &entry["name"]].into_iter().find(|v| truthy(v)).map_or_else(|| "?".into(), pystr)
}

/// `per_process_block`: one process's chat loads, saves, window freezes and page traffic.
fn per_process_block(rows: &[&Value], minutes: f64) -> Map<String, Value> {
    let (mut loads, mut saves, mut stalls) = (Vec::new(), Vec::new(), Vec::new());
    let mut stall_rows = Vec::new();
    let (mut js_bytes, mut js_calls) = (Counter::default(), Counter::default());
    let empty = json!({});
    for row in rows {
        let entry = if truthy(&row["payload"]) { &row["payload"] } else { &empty };
        let ms = num(&entry["duration_ms"]);
        if entry["name"] == "load_messages" || entry["method"] == "load_messages" {
            loads.push(ms);
        }
        match entry["kind"].as_str() {
            Some("conv_save") => saves.push(ms),
            Some("ui_stall") => {
                stalls.push(ms);
                stall_rows.push(entry);
            }
            Some("ui_js") => {
                js_bytes.add(source_of(entry), num(&entry["js_bytes"]));
                js_calls.add(source_of(entry), 1.0);
            }
            _ => {}
        }
    }
    let top_js: Vec<Value> = js_bytes.most_common().into_iter().take(10).map(|(source, bytes)| json!([source, round(bytes / MB, 1)])).collect();
    let top_calls: Vec<Value> = js_calls.most_common().into_iter().take(5).map(|(source, n)| json!([source, n as i64])).collect();
    let block = json!({
        "chat_load_p50_s": round(p(&loads, 50.0) / 1000.0, 2),
        "chat_load_p95_s": round(p(&loads, 95.0) / 1000.0, 2),
        "chat_loads": loads.len(),
        "conv_save_p50_ms": p(&saves, 50.0),
        "conv_save_p95_ms": p(&saves, 95.0),
        "conv_save_max_ms": saves.iter().copied().reduce(f64::max).map_or(0.0, |max| round(max, 1)),
        "conv_saves": saves.len(),
        "ui_js_mb_per_min": round(js_bytes.total() / MB / minutes.max(1.0), 2),
        "top_ui_js": top_js,
        "ui_stalls": stalls.len(),
        "ui_stall_p95_ms": p(&stalls, 95.0),
        "ui_stall_pc": freeze_cause(&stall_rows),
        "top_ui_calls": top_calls,
    });
    block.as_object().cloned().unwrap_or_default()
}

/// `ui_js_big_top`: the page calls with the biggest replies, `[method, count, max_bytes]`.
fn ui_js_big_top(rows: &[Value]) -> Vec<Value> {
    let mut by_method: Vec<(String, Vec<i64>)> = Vec::new();
    for entry in rows.iter().map(|row| &row["payload"]).filter(|entry| entry["kind"] == "ui_js_big") {
        let (method, size) = (source_of(entry), num(&entry["js_bytes"]) as i64);
        match by_method.iter_mut().find(|(seen, _)| *seen == method) {
            Some((_, sizes)) => sizes.push(size),
            None => by_method.push((method, vec![size])),
        }
    }
    by_method.sort_by_key(|(_, sizes)| -sizes.iter().sum::<i64>());
    by_method.into_iter().take(10).map(|(method, sizes)| json!([method, sizes.len(), sizes.iter().max()])).collect()
}

/// `_pid_of`: a trace session id ends in its process's pid.
fn pid_of(source: &str) -> i64 {
    let tail = source.rsplit('-').next().unwrap_or("");
    if !tail.is_empty() && tail.chars().all(|ch| ch.is_ascii_digit()) {
        tail.parse().unwrap_or(0)
    } else {
        0
    }
}

/// `_process_role`: app window / tool server / other, or gone when the process ended.
fn process_role(pid: i64) -> &'static str {
    let (cmd, exe) = crate::proc::cmdline(pid);
    if cmd.is_empty() && exe.is_empty() {
        return "gone";
    }
    match super::super::health::role(&cmd) {
        "app" => "app window",
        role if role.contains("tool server") => "tool server",
        _ => "other",
    }
}

/// `per_process_report`: chat loads and saves and page traffic per Ducky process over the
/// last two hours.
async fn per_process(store: &crate::store::Store) -> Value {
    let hours = 2.0;
    let since = now() - hours * 3600.0;
    let read = async {
        let rows = events::newest(store, "perf".into(), ROW_CAP, Some(since)).await?;
        let errors = events::newest(store, "error".into(), ROW_CAP, Some(since)).await?;
        Ok::<_, crate::store::Error>((rows, errors))
    };
    let (rows, errors) = match read.await {
        Ok(read) => read,
        Err(failed) => return json!({"ok": false, "error": failed.0}),
    };
    let mut by_pid: Vec<(i64, Vec<&Value>)> = Vec::new();
    for row in &rows {
        let pid = pid_of(&pystr_or_empty(&row["source"]));
        match by_pid.iter_mut().find(|(seen, _)| *seen == pid) {
            Some((_, mine)) => mine.push(row),
            None => by_pid.push((pid, vec![row])),
        }
    }
    let count = |source: &str| errors.iter().filter(|row| row["source"] == source).count();
    let (slow, timeouts) = (count("chat_slow"), count("chat_timeout"));
    by_pid.sort_by_key(|(_, mine)| std::cmp::Reverse(mine.len()));
    let processes: Vec<Value> = by_pid
        .iter()
        .map(|(pid, mine)| {
            let role = process_role(*pid);
            let mut block = Map::new();
            block.insert("pid".into(), json!(pid));
            block.insert("role".into(), json!(role));
            block.insert("rows".into(), json!(mine.len()));
            block.extend(per_process_block(mine, hours * 60.0));
            if role == "app window" {
                // The window reports chats that load slowly or never.
                block.insert("chat_slow_2h".into(), json!(slow));
                block.insert("chat_timeouts_2h".into(), json!(timeouts));
            }
            Value::Object(block)
        })
        .collect();
    json!({
        "ok": true,
        "hours": hours,
        "rows": rows.len(),
        "capped": rows.len() as i64 >= ROW_CAP,
        "chat_errors": {"chat_slow": slow, "chat_timeout": timeouts},
        "ui_js_big_top": ui_js_big_top(&rows),
        "processes": processes,
    })
}

/// `row.get("source", "")` as text.
fn pystr_or_empty(value: &Value) -> String {
    if value.is_null() {
        String::new()
    } else {
        pystr(value)
    }
}

/// The editor's own command timings from the listener's health, slowest first.
fn editor_timings(report: &mut Map<String, Value>, health: &Value) {
    let timings = health["command_timings"].as_array().cloned().unwrap_or_default();
    if health["status"] != "ok" || timings.is_empty() {
        return;
    }
    let mut by_name: Vec<(String, Vec<f64>)> = Vec::new();
    for row in &timings {
        let name = if truthy(&row["name"]) { pystr(&row["name"]) } else { "?".into() };
        let ms = num(&row["ms"]);
        match by_name.iter_mut().find(|(seen, _)| *seen == name) {
            Some((_, all)) => all.push(ms),
            None => by_name.push((name, vec![ms])),
        }
    }
    let mut commands: Vec<(String, usize, f64, f64)> =
        by_name.into_iter().map(|(name, all)| (name, all.len(), round(all.iter().copied().fold(f64::MIN, f64::max), 2), round(all.iter().sum::<f64>() / all.len() as f64, 2))).collect();
    commands.sort_by(|a, b| b.2.total_cmp(&a.2));
    let rows: Vec<Value> = commands.iter().take(15).map(|(name, count, max, mean)| json!({"name": name, "count": count, "max_ms": max, "mean_ms": mean})).collect();
    report.insert("editor_command_timings".into(), json!(timings[timings.len().saturating_sub(20)..]));
    report.insert("editor_commands_by_name".into(), json!(rows));
    report.insert("tick_age_sec".into(), health["tick_age_sec"].clone());
    report.insert("current_command".into(), if truthy(&health["current_command"]) { health["current_command"].clone() } else { json!("") });
    if let Some((name, _, max, _)) = commands.first().filter(|top| top.2 >= 500.0) {
        let mut hints = report.get("hints").and_then(Value::as_array).cloned().unwrap_or_default();
        hints.insert(0, json!(format!("Editor command `{name}` max {}ms — main-thread freeze source.", repr(&json!(max)))));
        report.insert("hints".into(), json!(hints));
    }
}

/// A save that waited this long on another process's lock, and a lock held this long.
const LOCK_WAIT_MS: f64 = 1000.0;
const LOCK_HELD_MS: f64 = 500.0;

/// Saves that waited a second or more for another process's write lock, and who held it
/// longest in all. Null without such waits. The stored rows, not this process's own: the
/// holder is another process, which writes them too.
fn db_lock(rows: &[Value]) -> Value {
    let writes = || rows.iter().map(|row| &row["payload"]).filter(|entry| entry["kind"] == "db_write");
    let waits: Vec<(f64, f64)> =
        writes().map(|entry| (num(&entry["wait_sqlite_ms"]), num(&entry["jobs"]).max(1.0))).filter(|(ms, _)| *ms >= LOCK_WAIT_MS).collect();
    if waits.is_empty() {
        return Value::Null;
    }
    let mut holders: Vec<(String, Vec<f64>)> = Vec::new();
    for entry in writes().filter(|entry| entry["thread"] != "rs-writer" && num(&entry["held_ms"]) >= LOCK_HELD_MS) {
        let (name, ms) = (source_of(&json!({"name": entry["name"]})), num(&entry["held_ms"]));
        match holders.iter_mut().find(|(seen, _)| *seen == name) {
            Some((_, all)) => all.push(ms),
            None => holders.push((name, vec![ms])),
        }
    }
    let holder = holders.iter().max_by(|a, b| a.1.iter().sum::<f64>().total_cmp(&b.1.iter().sum())).map_or(Value::Null, |(name, held)| {
        json!({"name": name, "count": held.len(), "median_ms": p(held, 50.0), "max_ms": held.iter().copied().fold(0.0, f64::max)})
    });
    json!({
        "waits": waits.iter().map(|(_, jobs)| jobs).sum::<f64>() as i64,
        "longest_wait_ms": waits.iter().map(|(ms, _)| *ms).fold(0.0, f64::max),
        "holder": holder,
    })
}

/// [`db_lock`] of the last `hours`.
pub(crate) async fn db_lock_since(store: &crate::store::Store, hours: f64) -> Value {
    db_lock(&events::newest(store, "perf".into(), ROW_CAP, Some(now() - hours * 3600.0)).await.unwrap_or_default())
}

/// [`db_lock`] in one sentence.
pub(crate) fn db_lock_text(lock: &Value) -> String {
    let seconds = |value: &Value| format!("{:.1} s", num(value) / 1000.0);
    let waits = lock["waits"].as_i64().unwrap_or_default();
    let waited = format!("{waits} {} waited for the database, the longest {}", if waits == 1 { "save" } else { "saves" }, seconds(&lock["longest_wait_ms"]));
    let holder = &lock["holder"];
    if holder.is_null() {
        return format!("{waited}; no log row says who held it.");
    }
    format!("{waited}. {} held it over half a second {} times, up to {}.", pystr(&holder["name"]), holder["count"], seconds(&holder["max_ms"]))
}

pub async fn ducky_perf_report(args: Value, _who: Value) -> Value {
    let clear = arg_bool(&args, "clear");
    if clear {
        perf::clear();
    }
    let store = match app() {
        Some(api) => api.repos.store().await.ok(),
        None => None,
    };
    // ponytail: Python then reads the latest saved report back when the ring is empty, but
    // write_report has just saved this one as the latest, so that read is always this report.
    let report = match store {
        Some(store) => perf::write_report(store).await,
        None => perf::summary(),
    };
    let mut report = report.as_object().cloned().unwrap_or_default();
    if let Some(health) = crate::bridge::listener::listener().health(0.5).await {
        editor_timings(&mut report, &health);
    }
    let per_process = match store {
        Some(store) => per_process(store).await,
        None => json!({"ok": false, "error": "The app's database isn't open"}),
    };
    report.insert("per_process".into(), per_process);
    let lock = match store {
        Some(store) => db_lock_since(store, 2.0).await,
        None => Value::Null,
    };
    if !lock.is_null() {
        let mut hints = report.get("hints").and_then(Value::as_array).cloned().unwrap_or_default();
        hints.insert(0, json!(format!("Last 2 hours: {}", db_lock_text(&lock))));
        report.insert("hints".into(), json!(hints));
        report.insert("db_lock".into(), lock);
    }
    answer(Value::Object(report), &args)
}

// --------------------------------------------------------------------------- memory

/// `{backend: {process, heap, stores}, plugin_host: ...}` ([`super::heap`]): the plugin host answers its own Python report
/// (`process`, `gc`, `containers`, `tracemalloc`); a stopped one is `{running: false}`, never
/// started just to be measured.
pub async fn ducky_memory_report(args: Value, _who: Value) -> Value {
    let started = Instant::now();
    let host = crate::plugins::pool().map(|pool| &*pool.shared);
    let mut report = memory_report(host, &args).await;
    report["took_s"] = json!(round(started.elapsed().as_secs_f64(), 2));
    answer(report, &args)
}

async fn memory_report(host: Option<&crate::plugins::sidecar::Sidecar>, args: &Value) -> Value {
    let plugin_host = match host.filter(|host| host.running()) {
        None => json!({"running": false}),
        Some(host) => {
            let fields = json!({
                "collect": args.get("collect").and_then(Value::as_bool).unwrap_or(true),
                "start_trace": arg_bool(args, "start_trace"),
                "stop_trace": arg_bool(args, "stop_trace"),
                "top": args.get("top").and_then(Value::as_i64).unwrap_or(30),
            });
            // not a use: a report never keeps a fat host from being recycled
            match host.request("memory_report", fields, Duration::from_secs(120)).await {
                Ok(report) => report,
                Err(error) => json!({"running": true, "error": error}),
            }
        }
    };
    // the window's own numbers (JS heap, DOM nodes, cached chats), null until it sends them
    let window = super::boot::window_memory().unwrap_or(Value::Null);
    let mut backend = tokio::task::spawn_blocking(|| super::heap::read(app().map(|api| &**api))).await.unwrap_or_else(|_| json!({}));
    backend["process"] = backend_process();
    json!({"backend": backend, "plugin_host": plugin_host, "window": window})
}

fn backend_process() -> Value {
    let me = i64::from(std::process::id());
    // ponytail: the process section only; this process has no Python heap.
    match crate::proc::table().get(&me) {
        Some(row) => json!({
            "pid": me,
            "rss_mb": round(row.rss as f64 / MB, 1),
            "private_mb": round(row.private as f64 / MB, 1),
            "peak_wset_mb": Value::Null,
            "threads": row.threads,
        }),
        None => json!({"pid": me, "rss_mb": Value::Null, "private_mb": Value::Null, "peak_wset_mb": Value::Null, "threads": Value::Null}),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_freeze_is_explained_as_python_explains_it() {
        let rows = [json!({"pc_gpu": 0.96, "pc_cpu": 36, "pc_free_gb": 12.2, "blocked_ms": 80, "panel": "Map"}), json!({"pc_gpu": 0.5, "blocked_ms": 10, "pc_soft": 1})];
        let rows: Vec<&Value> = rows.iter().collect();
        assert_eq!(
            freeze_cause(&rows),
            "During them the graphics card was 96% full, the CPU 36% busy and 12.2 GB of memory was free. \
             The page itself was busy in 1 of 2; in the others it waited for the screen. \
             With the Map panel on screen: 1. Drawn without the graphics card: 1."
        );
        assert_eq!(freeze_cause(&[]), "");
    }

    #[test]
    fn the_lock_holder_is_named_from_another_processs_rows() {
        let row = |name: &str, thread: &str, wait: i64, held: i64, jobs: Option<i64>| {
            let mut payload = json!({"kind": "db_write", "name": name, "wait_sqlite_ms": wait, "held_ms": held, "thread": thread});
            if let Some(jobs) = jobs {
                payload["jobs"] = json!(jobs);
            }
            json!({"payload": payload})
        };
        let mut rows = vec![row("chats::save", "rs-writer", 6100, 900, Some(20)), row("events::insert", "rs-writer", 1500, 2, None), row("quick", "rs-writer", 400, 600, Some(3))];
        let nobody = db_lock(&rows);
        assert_eq!(nobody, json!({"waits": 21, "longest_wait_ms": 6100.0, "holder": null}));
        assert_eq!(db_lock_text(&nobody), "21 saves waited for the database, the longest 6.1 s; no log row says who held it.");
        rows.extend([row("space_vcs.py:1424 prune", "w", 0, 6500, None), row("space_vcs.py:1424 prune", "w", 0, 5500, None), row("other.py:1 f", "w", 0, 7000, None)]);
        let lock = db_lock(&rows);
        assert_eq!(lock["holder"], json!({"name": "space_vcs.py:1424 prune", "count": 2, "median_ms": 6000.0, "max_ms": 6500.0}));
        assert_eq!(db_lock_text(&lock), "21 saves waited for the database, the longest 6.1 s. space_vcs.py:1424 prune held it over half a second 2 times, up to 6.5 s.");
        assert_eq!(db_lock(&rows[2..]), Value::Null, "long holds nobody waited on are no lock trouble");
    }

    #[tokio::test]
    async fn the_memory_report_has_the_backend_and_the_plugin_hosts_heap() {
        use crate::plugins::sidecar::{tests::fake_host, Sidecar};
        let host = Sidecar::new(fake_host(Arc::default(), Arc::default(), Arc::default()), Arc::new(|_| {}));
        let stopped = memory_report(Some(&host), &json!({})).await;
        assert_eq!(stopped["plugin_host"], json!({"running": false}), "never started to be measured");
        assert!(stopped["backend"]["process"]["pid"].is_i64());
        assert_eq!(host.starts.load(std::sync::atomic::Ordering::SeqCst), 0);
        host.start().unwrap();
        let report = memory_report(Some(&host), &json!({"top": 5})).await;
        assert!(report["backend"]["process"].is_object() && report["backend"]["stores"].is_array());
        assert!(report["backend"]["heap"]["used_mb"].is_f64(), "{}", report["backend"]);
        assert_eq!(report["plugin_host"]["gc"]["top"][0][0], "dict");
        assert_eq!(report["plugin_host"]["asked"]["top"], 5);
        assert_eq!(memory_report(None, &json!({})).await["plugin_host"]["running"], false);
    }

    #[tokio::test]
    async fn the_memory_report_carries_the_windows_numbers_once_sent() {
        // ponytail: the kept stats are one global; another test may have sent some already
        if super::super::boot::window_memory().is_none() {
            assert_eq!(memory_report(None, &json!({})).await["window"], Value::Null);
        }
        let sent = json!({"kind": "ui_memory", "name": "window", "duration_ms": 0, "js_heap_mb": 310, "dom_nodes": 48210, "cached_chats": 9});
        super::super::boot::note_window_memory(sent.as_object().unwrap());
        let window = &memory_report(None, &json!({})).await["window"];
        assert!(window["js_heap_mb"].is_i64() && window["dom_nodes"].is_i64(), "{window}");
    }

    #[test]
    fn percentiles_and_pids_match_python() {
        assert_eq!(p(&[3.0, 1.0, 2.0, 4.0], 50.0), 2.5);
        assert_eq!(p(&[], 95.0), 0.0);
        assert_eq!(pid_of("perf-abc-1234"), 1234);
        assert_eq!(pid_of("perf-abc"), 0);
        let mut counts = Counter::default();
        for key in ["b", "a", "a", "c", "b"] {
            counts.add(key.into(), 1.0);
        }
        assert_eq!(counts.most_common().iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(), ["b", "a", "c"]);
    }
}
