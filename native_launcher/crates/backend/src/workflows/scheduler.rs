//! The cron / interval loop for workflows (`backend/automations/scheduler.py`): every 15 s
//! each enabled workflow that runs on this PC and has a due `start.cron` node starts once,
//! on its own thread, unless a run of it is still going.
//!
//! Due rules, as Python's: a cron fires in the minute it matches, once (a run already in
//! that minute holds it), and never catches up minutes missed while the PC slept or Ducky
//! was closed; an interval fires once as soon as its time has passed since the last run
//! (however long ago), and at once on a workflow that never ran.
//!
//! Every 15 minutes a space whose scheduled or triggered workflows run on this PC gets a
//! sync round ([`background_rounds`]), so an edit made on another PC arrives here.

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use serde_json::Value;
use tokio::runtime::Handle;
use tokio::task::JoinHandle;

use super::catalog::{plugins, trigger_types};
use super::graph::{text, trigger_of};
use super::runner::{self, live_runs, Start};
use super::store::{self, LOCAL};
use crate::api::Api;
use crate::store::pyjson::{float, truthy};

/// `_TICK_S`.
const TICK: Duration = Duration::from_secs(15);

/// A moment on this PC's clock face, as cron reads it (`dow` 0 = Sunday).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Clock {
    pub minute: i64,
    pub hour: i64,
    pub day: i64,
    pub month: i64,
    pub dow: i64,
}

/// `datetime.fromtimestamp(at)`, by SQLite's local time (it knows the PC's zone).
pub fn local_clock(at: f64) -> Option<Clock> {
    let conn = rusqlite::Connection::open_in_memory().ok()?;
    let face: String = conn.query_row("SELECT strftime('%M %H %d %m %w', ?1, 'unixepoch', 'localtime')", [at.floor() as i64], |r| r.get(0)).ok()?;
    let parts: Vec<i64> = face.split(' ').filter_map(|p| p.parse().ok()).collect();
    let [minute, hour, day, month, dow] = parts[..] else { return None };
    Some(Clock { minute, hour, day, month, dow })
}

/// `cron_due(expr, now, last_run)`: `expr` (5 fields) matches `clock`, the moment `at`
/// shows, and no run started in that minute yet.
pub fn cron_due(expr: &str, clock: &Clock, at: f64, last_run: f64) -> bool {
    let parts: Vec<&str> = expr.split_whitespace().collect();
    let [minute, hour, dom, month, dow] = parts[..] else { return false };
    if last_run != 0.0 && (at.trunc() as i64).div_euclid(60) == (last_run.trunc() as i64).div_euclid(60) {
        return false;
    }
    // Standard cron: with both day fields set, either day may match ("1 * 1" = the 1st and Mondays).
    let day = if dom.trim() != "*" && dow.trim() != "*" {
        field_match(dom, clock.day) || field_match(dow, clock.dow)
    } else {
        field_match(dom, clock.day) && field_match(dow, clock.dow)
    };
    field_match(minute, clock.minute) && field_match(hour, clock.hour) && day && field_match(month, clock.month)
}

/// `interval_due(seconds, last_run, now)`.
pub fn interval_due(seconds: f64, last_run: f64, now: f64) -> bool {
    if seconds <= 0.0 {
        return false;
    }
    last_run <= 0.0 || now - last_run >= seconds
}

/// `int(token)`: digits with an optional sign, spaces around allowed.
fn py_int(token: &str) -> Option<i64> {
    token.trim().parse().ok()
}

/// `_field_match`: `*`, `*/step`, `a,b`, `a-b` or a number.
fn field_match(pat: &str, value: i64) -> bool {
    let token = pat.trim();
    if token == "*" {
        return true;
    }
    if let Some(step) = token.strip_prefix("*/") {
        return py_int(step).is_some_and(|step| step > 0 && value % step == 0);
    }
    if token.contains(',') {
        return token.split(',').any(|part| field_match(part, value));
    }
    if let Some((a, b)) = token.split_once('-') {
        return matches!((py_int(a), py_int(b)), (Some(a), Some(b)) if a <= value && value <= b);
    }
    py_int(token) == Some(value)
}

/// `store.runs_here`: Local workflows run where they live, a shared one only where someone
/// switched on "Run on this PC".
pub(super) fn runs_here(wf: &Value) -> bool {
    wf["owner"].get("kind").is_none_or(|kind| *kind == LOCAL) || truthy(&wf["run_here"])
}

/// `float(x or 0)`. ponytail: text that is no number reads 0 (Python's tick failed on it).
fn number(value: &Value) -> f64 {
    float(value).unwrap_or(0.0)
}

/// The schedules of the workflows that may fire here: (workflow, its last run, its first
/// `start.cron` node).
fn schedules(workflows: &[Value]) -> impl Iterator<Item = (&Value, f64, Vec<&Value>)> {
    workflows.iter().filter(|wf| truthy(&wf["enabled"]) && runs_here(wf)).map(|wf| {
        let crons = wf["graph"]["nodes"].as_array().into_iter().flatten().filter(|n| n.is_object() && text(n.get("type")) == "start.cron").collect();
        (wf, number(&wf["last_run"]), crons)
    })
}

fn timing(node: &Value) -> (f64, String) {
    let cfg = if node["config"].is_object() { &node["config"] } else { &Value::Null };
    (number(&cfg["interval_seconds"]), text(cfg.get("cron")).trim().to_string())
}

/// `_tick`'s choice: (workflow id, starting node id) of each workflow due at `now`; the
/// first due `start.cron` node of a workflow starts it.
pub fn due_starts(workflows: &[Value], now: f64, clock: &dyn Fn(f64) -> Option<Clock>) -> Vec<(String, String)> {
    let face = clock(now);
    let mut out = Vec::new();
    for (wf, last, crons) in schedules(workflows) {
        for node in crons {
            let (interval, cron) = timing(node);
            let due = if interval > 0.0 {
                interval_due(interval, last, now)
            } else {
                !cron.is_empty() && face.is_some_and(|face| cron_due(&cron, &face, now, last))
            };
            if due {
                out.push((text(wf.get("id")), text(node.get("id"))));
                break;
            }
        }
    }
    out
}

/// `due_within(seconds, now)`: names of the workflows whose schedule starts them on this PC
/// within `seconds` (an update waits for them). Only a workflow's first `start.cron` counts.
pub fn names_due_within(workflows: &[Value], seconds: f64, now: f64, clock: &dyn Fn(f64) -> Option<Clock>) -> Vec<String> {
    let mut names = Vec::new();
    for (wf, last, crons) in schedules(workflows) {
        let Some(node) = crons.first() else { continue };
        let (interval, cron) = timing(node);
        let soon = if interval > 0.0 {
            (if last > 0.0 { last + interval } else { now }) - now <= seconds
        } else if !cron.is_empty() {
            (0..=(seconds / 60.0).floor().max(-1.0) as i64).any(|step| {
                let at = now + (step * 60) as f64;
                clock(at).is_some_and(|face| cron_due(&cron, &face, at, last))
            })
        } else {
            false
        };
        if soon {
            let name = [&wf["name"], &wf["id"]].into_iter().find(|v| truthy(v)).map(|v| text(Some(v))).unwrap_or_else(|| "a workflow".into());
            names.push(name);
        }
    }
    names
}

/// `due_within` on this account's workflows now. For the updater: it waits while one is due.
pub async fn due_within(api: &Api, seconds: f64) -> Result<Vec<String>, String> {
    let workflows = store::all_workflows(api).await?;
    let now = crate::store::now();
    tokio::task::spawn_blocking(move || names_due_within(&workflows, seconds, now, &local_clock)).await.map_err(|e| e.to_string())
}

/// `_RUNNING`: the scheduled run of each workflow started here.
fn running() -> &'static Mutex<HashMap<String, JoinHandle<Value>>> {
    static RUNNING: OnceLock<Mutex<HashMap<String, JoinHandle<Value>>>> = OnceLock::new();
    RUNNING.get_or_init(Default::default)
}

/// `_start`: a due workflow runs on its own thread, so a long one (an hour-long daily play
/// test) never holds up the others; one still running isn't started again.
fn start(api: &Arc<Api>, workflow_id: &str, starter_id: &str) -> bool {
    let mut held = running().lock().unwrap_or_else(|p| p.into_inner());
    if held.get(workflow_id).is_some_and(|run| !run.is_finished()) || live_runs::running(api.repos.data_dir(), workflow_id) {
        return false;
    }
    let (worker, wid, rt) = (api.clone(), workflow_id.to_string(), Handle::current());
    let begin = Start { starter_id: starter_id.to_string(), ..Start::default() };
    held.insert(workflow_id.to_string(), tokio::task::spawn_blocking(move || runner::run_workflow(worker, rt, &wid, begin)));
    true
}

/// `shared.BACKGROUND_EVERY_S`.
const BACKGROUND_EVERY: f64 = 15.0 * 60.0;
static LAST_BACKGROUND: Mutex<Option<HashMap<String, f64>>> = Mutex::new(None);

/// `shared.background`: the spaces due a round now (each every 15 minutes) among those
/// this PC runs an enabled scheduled or triggered shared workflow of.
fn background_due(workflows: &[Value], triggers: &std::collections::HashSet<String>, now: f64) -> Vec<String> {
    let spaces: BTreeSet<String> = workflows
        .iter()
        .filter(|wf| wf["owner"]["kind"] == "shared" && truthy(&wf["enabled"]) && truthy(&wf["run_here"]))
        .filter(|wf| matches!(trigger_of(wf["graph"]["nodes"].as_array().map_or(&[][..], Vec::as_slice), triggers)["kind"].as_str(), Some("schedule" | "event")))
        .map(|wf| text(wf["owner"].get("id")))
        .filter(|id| !id.is_empty())
        .collect();
    let mut last = LAST_BACKGROUND.lock().unwrap_or_else(|e| e.into_inner());
    let last = last.get_or_insert_with(HashMap::new);
    let due: Vec<String> = spaces.into_iter().filter(|s| now - last.get(s).copied().unwrap_or(0.0) >= BACKGROUND_EVERY).collect();
    for space in &due {
        last.insert(space.clone(), now);
    }
    due
}

/// [`background_due`]'s rounds, in the background; the editor hears when one changed something.
async fn background_rounds(api: &Arc<Api>, workflows: &[Value], now: f64) {
    if !workflows.iter().any(|wf| wf["owner"]["kind"] == "shared" && truthy(&wf["run_here"])) {
        return;
    }
    let due = background_due(workflows, &trigger_types(&plugins(api).await), now);
    if !due.is_empty() {
        let api = api.clone();
        tokio::spawn(async move {
            if store::sync_rounds(&due, false).await.0 {
                store::announce(&api);
            }
        });
    }
}

/// `_tick`: start every workflow whose schedule is due; gives the ids it started.
pub async fn tick(api: &Arc<Api>) -> Result<Vec<String>, String> {
    let workflows = store::all_workflows(api).await?;
    let now = crate::store::now();
    background_rounds(api, &workflows, now).await;
    super::tools::tell_orphans(api).await;
    let due = tokio::task::spawn_blocking(move || due_starts(&workflows, now, &local_clock)).await.map_err(|e| e.to_string())?;
    let api = api.clone();
    // The live-runs read is a file read: off the async threads.
    tokio::task::spawn_blocking(move || due.into_iter().filter(|(wid, node)| start(&api, wid, node)).map(|(wid, _)| wid).collect()).await.map_err(|e| e.to_string())
}

static LOOP: OnceLock<JoinHandle<()>> = OnceLock::new();

/// `start_scheduler`: the loop, once per process (a second call does nothing). The app's
/// startup calls it; a failed tick is logged and the next one comes 15 s later.
pub fn start_scheduler(api: Arc<Api>) {
    LOOP.get_or_init(|| {
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(TICK).await;
                if let Err(why) = tick(&api).await {
                    eprintln!("workflow scheduler tick failed: {why}");
                }
            }
        })
    });
}

/// `stop_scheduler`.
pub fn stop_scheduler() {
    if let Some(running) = LOOP.get() {
        running.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const MONDAY_0930: Clock = Clock { minute: 30, hour: 9, day: 3, month: 11, dow: 1 };

    #[test]
    fn a_space_this_pc_runs_schedules_of_syncs_every_15_minutes() {
        let cron = json!({"nodes": [{"id": "c", "type": "start.cron", "config": {"interval_seconds": 60}}]});
        let wf = |space: &str, run_here: bool| json!({"owner": {"id": space, "kind": "shared"}, "enabled": true, "run_here": run_here, "graph": cron});
        let manual = json!({"owner": {"id": "bg-manual", "kind": "shared"}, "enabled": true, "run_here": true, "graph": {"nodes": [{"id": "m", "type": "start.manual"}]}});
        let all = [wf("bg-a", true), wf("bg-b", false), manual];
        let none = std::collections::HashSet::new();
        assert_eq!(background_due(&all, &none, 10_000.0), ["bg-a"]);
        assert!(background_due(&all, &none, 10_000.0 + 60.0).is_empty());
        assert_eq!(background_due(&all, &none, 10_000.0 + BACKGROUND_EVERY), ["bg-a"]);
    }

    #[test]
    fn fields_read_as_crons_do() {
        assert!(field_match("*", 7) && field_match("*/15", 30) && !field_match("*/15", 31) && !field_match("*/0", 0) && !field_match("*/x", 0));
        assert!(field_match("1,5, 9", 9) && field_match("1-5", 3) && !field_match("1-5", 6) && !field_match("-5", 0) && field_match(" 07 ", 7));
        assert!(!field_match("x", 1) && field_match("+3", 3));
    }

    #[test]
    fn a_cron_fires_once_in_its_minute() {
        let at = 1_000_030.0; // 30 s into its minute: `at - 10` is the same minute
        assert!(cron_due("30 9 * * 1-5", &MONDAY_0930, at, 0.0));
        assert!(!cron_due("30 9 * * 1-5", &MONDAY_0930, at, at - 10.0), "a run already in this minute");
        assert!(cron_due("30 9 * * 1-5", &MONDAY_0930, at, at - 70.0));
        assert!(!cron_due("30 9 * * 0", &MONDAY_0930, at, 0.0) && !cron_due("30 9 * *", &MONDAY_0930, at, 0.0));
    }

    #[test]
    fn day_of_month_or_day_of_week_when_both_are_set() {
        let (other_day, at) = ((MONDAY_0930.day % 28) + 1, 1_000_030.0);
        assert!(cron_due(&format!("30 9 {other_day} * 1"), &MONDAY_0930, at, 0.0), "Mondays, whatever the date");
        assert!(!cron_due(&format!("30 9 {other_day} * 0"), &MONDAY_0930, at, 0.0));
        assert!(!cron_due(&format!("30 9 {other_day} * *"), &MONDAY_0930, at, 0.0));
    }

    #[test]
    fn an_interval_fires_once_its_time_has_passed() {
        assert!(interval_due(60.0, 0.0, 10.0) && interval_due(60.0, 10.0, 70.0) && !interval_due(60.0, 10.0, 69.0) && !interval_due(0.0, 0.0, 1.0));
    }

    #[test]
    fn a_tick_starts_each_due_workflow_at_its_first_due_node() {
        let cron = |id: &str, cfg: Value| json!({"id": id, "type": "start.cron", "config": cfg});
        let wf = |id: &str, nodes: Vec<Value>, more: Value| {
            let mut wf = json!({"id": id, "name": id.to_uppercase(), "enabled": true, "last_run": 0.0, "owner": {"kind": "local"}, "graph": {"nodes": nodes}});
            wf.as_object_mut().unwrap().extend(more.as_object().cloned().unwrap_or_default());
            wf
        };
        let workflows = vec![
            wf("a", vec![cron("never", json!({"cron": "0 0 1 1 *"})), cron("now", json!({"cron": "30 9 * * *"}))], json!({})),
            wf("b", vec![cron("i", json!({"interval_seconds": "60"}))], json!({"last_run": 1_000_000.0})),
            wf("off", vec![cron("x", json!({"interval_seconds": 1}))], json!({"enabled": false})),
            wf("shared", vec![cron("x", json!({"interval_seconds": 1}))], json!({"owner": {"kind": "shared"}})),
            wf("mine", vec![cron("x", json!({"interval_seconds": 1}))], json!({"owner": {"kind": "shared"}, "run_here": true})),
        ];
        let clock = |_: f64| Some(MONDAY_0930);
        assert_eq!(due_starts(&workflows, 1_000_070.0, &clock), vec![("a".into(), "now".into()), ("b".into(), "i".into()), ("mine".into(), "x".into())]);
        // Only a workflow's first schedule counts for "due soon": A's first never fires.
        assert_eq!(names_due_within(&workflows, 120.0, 1_000_000.0, &clock), vec!["B", "MINE"]);
    }

    #[test]
    fn the_local_clock_reads_a_whole_face() {
        let face = local_clock(1_700_000_000.0).unwrap();
        assert!((0..60).contains(&face.minute) && (0..7).contains(&face.dow) && (1..13).contains(&face.month));
    }
}
