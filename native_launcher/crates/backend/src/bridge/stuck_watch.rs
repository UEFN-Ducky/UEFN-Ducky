//! Stuck-call watch (`backend/bridge/stuck_watch.py`): a call past its limit is stopped, and
//! a call past the first check is recorded (events kind `tool_stuck`) with where it waits; a
//! call that counts is sent as the anonymous `agent.stuck` when it ends, with how long it ran.
//!
//! ponytail: a Rust future has no stack to show, so `stack` is empty and `where` is only
//! "lease" for an Epic call; Python's await chain and pool-thread stacks are not here.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::api::Api;
use crate::mcp::limits::{self, WAITS_BY_DESIGN};
use crate::mcp::nested::epic_call_limit;

/// Any other call still running this long is recorded, and keeps running.
pub const STUCK_REPORT_S: f64 = 120.0;
/// Tools whose healthy run takes longer than [`STUCK_REPORT_S`]: they count as stuck only past
/// this. Only the count changes; each call keeps its own limit. Dec 22 2026: 9 Verse builds
/// (up to 165 s) and a UEFN restart (180 s) were counted as hangs.
/// ponytail: `ducky_publish_private_version` and `sandbox_clear` join once a normal run is timed.
pub const NORMAL_TIME_S: &[(&str, f64)] = &[
    ("workspace_compile_verse", 240.0),
    ("workspace_push_verse_changes", 240.0),
    ("ducky_restart_uefn", 300.0),
    ("ducky_launch_uefn", 300.0),
    // Makers: a sound, a picture, a video, a download. Dec 31 2026: 14 of 29 calls counted as
    // hangs were these.
    ("codex_sound", MAKER_TIME_S),
    ("codex_image", MAKER_TIME_S),
    ("ducky_generate_image", MAKER_TIME_S),
    ("imk_export_sequence", MAKER_TIME_S),
    ("sandbox_setup", MAKER_TIME_S),
    ("sandbox_clone", MAKER_TIME_S),
    ("sandbox_fetch", MAKER_TIME_S),
];
const MAKER_TIME_S: f64 = 600.0;
/// An Epic UEFN call answers at its own deadline: its first check waits that long plus this.
pub const EPIC_GRACE_S: f64 = 15.0;
const KEEP_DAYS_S: f64 = 30.0 * 86400.0;
const KEEP_ROWS: i64 = 200;

/// How long a healthy run of `inner` may take: [`NORMAL_TIME_S`], a Meshy model or a City
/// Builder street net, or a sandbox tool's own time. Never under [`STUCK_REPORT_S`].
fn normal_time(inner: &str) -> f64 {
    let listed = NORMAL_TIME_S.iter().find(|(tool, _)| *tool == inner).map(|(_, seconds)| *seconds);
    let model = || ["meshy_", "road_network_"].iter().any(|plugin| inner.starts_with(plugin)).then_some(MAKER_TIME_S);
    let sandbox = || crate::mcp::catalog::sandbox_tool(inner).map(|tool| tool.timeout_s as f64);
    listed.or_else(model).or_else(sandbox).unwrap_or_default().max(STUCK_REPORT_S)
}

/// `_first_check`: when a call still running is recorded.
pub fn first_check(inner: &str, limit: Option<f64>, arguments: &Value) -> f64 {
    if let Some(tool) = inner.strip_prefix("unreal__") {
        let args = match (&arguments["name"], &arguments["arguments"]) {
            (Value::String(_), Value::Object(_)) => &arguments["arguments"], // ducky_call_tool(name, arguments)
            _ => arguments,
        };
        let args = if args.is_object() { args.clone() } else { json!({}) };
        return epic_call_limit(crate::bridge::gateway::epic_tool_heavy(tool, &args)) + EPIC_GRACE_S;
    }
    // Asked to wait, up to its own time: not stuck before that.
    if limits::waits_for(inner, arguments) {
        return limits::WAIT_LIMIT_S;
    }
    let normal = normal_time(inner);
    limit.map_or(normal, |limit| limit.min(normal))
}

fn field(identity: &Value, key: &str) -> String {
    identity[key].as_str().unwrap_or_default().trim().to_string()
}

/// `_report_stuck`'s row: (message, payload), and whether it counts as `agent.stuck`.
pub fn stuck_row(inner: &str, seconds: f64, identity: &Value) -> (String, Value, bool) {
    let conv_id = field(identity, "conv_id");
    let mut payload = json!({"tool": inner, "seconds": seconds, "conv_id": conv_id, "coding_agent": field(identity, "coding_agent"), "stack": ""});
    // A run that waits on the person's approval card would say "approval card": that wait is
    // the question broker's, which a Rust tool call does not name.
    let what = if inner == "ducky_terminal_run" {
        payload["phase"] = json!("running command");
        "running command"
    } else {
        ""
    };
    let short: String = conv_id.chars().take(8).collect();
    let message = if what.is_empty() { format!("{inner} still running after {seconds:.0} s") } else { format!("{inner}: waiting_on {what} (conv {short}, {seconds:.0} s)") };
    (message, payload, !WAITS_BY_DESIGN.contains(&inner))
}

async fn report(api: &Api, inner: &str, seconds: f64, identity: &Value) -> bool {
    let (message, payload, counts) = stuck_row(inner, seconds, identity);
    let Ok(store) = api.repos.store().await else { return false };
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or_default();
    if crate::store::events::insert(store, "tool_stuck".into(), now, inner.into(), message, payload).await.is_err() {
        return false;
    }
    let _ = crate::store::events::trim(store, "tool_stuck".into(), now - KEEP_DAYS_S, KEEP_ROWS).await;
    counts
}

/// How long a call has waited on the person's answer to a card it put up itself.
#[derive(Default)]
struct Asked {
    /// The waits that ended, and when the one going on began.
    waits: Mutex<(Duration, Option<Instant>)>,
}

impl Asked {
    fn set(&self, change: impl FnOnce(&mut (Duration, Option<Instant>))) {
        change(&mut self.waits.lock().unwrap_or_else(|e| e.into_inner()));
    }

    fn waited(&self) -> Duration {
        let waits = self.waits.lock().unwrap_or_else(|e| e.into_inner());
        waits.0 + waits.1.map_or(Duration::ZERO, |since| since.elapsed())
    }
}

tokio::task_local! {
    static ASKED: Arc<Asked>;
}

/// Await the person's answer inside a watched call: this time is theirs, so it counts neither
/// toward the call's limit nor as a hang. Dec 31 2026: three file writes outside the projects
/// read as stuck for up to hours, and a read's 30 s limit ended it under its open card.
pub async fn while_the_person_decides<F: Future>(answer: F) -> F::Output {
    /// Ends the wait also when the call is dropped.
    struct Ends(Option<Arc<Asked>>);
    impl Drop for Ends {
        fn drop(&mut self) {
            if let Some(asked) = &self.0 {
                asked.set(|waits| waits.0 += waits.1.take().map_or(Duration::ZERO, |since| since.elapsed()));
            }
        }
    }
    let asked = ASKED.try_with(Arc::clone).ok();
    if let Some(asked) = &asked {
        asked.set(|waits| waits.1 = waits.1.or(Some(Instant::now())));
    }
    let _ends = Ends(asked);
    answer.await
}

/// `spawn_blocking` for the blocking half of a tool call: a card that half puts up stops the
/// call's clock too ([`while_the_person_decides`]), which a thread of its own would not know of.
pub async fn blocking<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> Result<T, tokio::task::JoinError> {
    let asked = ASKED.try_with(Arc::clone).ok();
    tokio::task::spawn_blocking(move || match asked {
        Some(asked) => ASKED.sync_scope(asked, work),
        None => work(),
    })
    .await
}

/// `work` as a task of its own: it goes on to its end also when the call that waits for it is
/// stopped at its limit, so nothing is left half done.
pub async fn to_its_end<T: Send + 'static>(work: impl Future<Output = T> + Send + 'static) -> Result<T, tokio::task::JoinError> {
    match ASKED.try_with(Arc::clone) {
        Ok(asked) => tokio::spawn(ASKED.scope(asked, work)),
        Err(_) => tokio::spawn(work),
    }
    .await
}

/// Await `work` until it has run `seconds` of its own time since `began`; None: not done yet.
async fn until<F: Future<Output = Value>>(mut work: Pin<&mut F>, asked: &Asked, began: Instant, seconds: f64) -> Option<Value> {
    let limit = Duration::from_secs_f64(seconds);
    loop {
        let left = limit.checked_sub(began.elapsed().saturating_sub(asked.waited())).filter(|left| !left.is_zero())?;
        // At least a beat: a wait on the person keeps `left` where it is.
        if let Ok(done) = tokio::time::timeout(left.max(Duration::from_millis(20)), work.as_mut()).await {
            return Some(done);
        }
    }
}

/// `_watched`: await one call. Past `limit` it is dropped and `None` comes back (the caller
/// says why); past the first check it is recorded; when it counts, `agent.stuck` is sent
/// as it ends, with the whole run's seconds.
pub async fn watched<F: Future<Output = Value>>(api: &Api, name: &str, arguments: &Value, identity: &Value, limit: Option<f64>, work: F) -> Option<Value> {
    let inner = limits::inner_name(name, arguments).to_string();
    let first = first_check(&inner, limit, arguments);
    let began = Instant::now();
    // `ducky_call_tool` is watched around the tool it runs: both read one clock.
    let asked = ASKED.try_with(Arc::clone).unwrap_or_default();
    let mut work = std::pin::pin!(ASKED.scope(Arc::clone(&asked), work));
    if let Some(done) = until(work.as_mut(), &asked, began, first).await {
        return Some(done);
    }
    let place = if inner.starts_with("unreal__") { "lease" } else { "" };
    let counted = report(api, &inner, first, identity).await;
    let out = match limit {
        Some(limit) if limit > first => until(work.as_mut(), &asked, began, limit).await,
        Some(_) => None,
        None => Some(work.await),
    };
    if counted {
        let ran = began.elapsed().saturating_sub(asked.waited()).as_secs_f64();
        crate::api::usage::app_events::stuck(api, &field(identity, "coding_agent"), ran, &inner, place).await;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_persons_time_to_answer_is_not_the_calls() {
        let slept = |ms| tokio::time::sleep(Duration::from_millis(ms));
        let run = |asked: Arc<Asked>, work: Pin<Box<dyn Future<Output = Value> + Send>>, seconds: f64| async move {
            let mut work = std::pin::pin!(ASKED.scope(Arc::clone(&asked), work));
            until(work.as_mut(), &asked, Instant::now(), seconds).await
        };
        // Longer than the limit, but the person was asked: it goes on and answers.
        let asks = Box::pin(async move {
            while_the_person_decides(slept(400)).await;
            json!("written")
        });
        assert_eq!(run(Arc::default(), asks, 0.15).await, Some(json!("written")));
        // The same time spent working is over its limit.
        let works = Box::pin(async move {
            slept(400).await;
            json!("late")
        });
        assert_eq!(run(Arc::default(), works, 0.15).await, None);
        // After the answer its own time runs again.
        let hangs = Box::pin(async move {
            while_the_person_decides(slept(200)).await;
            slept(5_000).await;
            json!("never")
        });
        assert_eq!(run(Arc::default(), hangs, 0.15).await, None);
        // Outside a watched call it is only the answer.
        assert_eq!(while_the_person_decides(async { 7 }).await, 7);
    }

    #[tokio::test]
    async fn a_card_shown_from_a_thread_stops_the_clock_and_work_of_its_own_goes_on() {
        let run = |work: Pin<Box<dyn Future<Output = Value> + Send>>| async move {
            let asked: Arc<Asked> = Arc::default();
            let mut work = std::pin::pin!(ASKED.scope(Arc::clone(&asked), work));
            until(work.as_mut(), &asked, Instant::now(), 0.5).await
        };
        // The card waits on a blocking thread, as a file write's does.
        let asks = Box::pin(async {
            let handle = tokio::runtime::Handle::current();
            let card = move || handle.block_on(while_the_person_decides(async { tokio::time::sleep(Duration::from_millis(900)).await }));
            blocking(card).await.unwrap();
            json!("written")
        });
        assert_eq!(run(asks).await, Some(json!("written")));
        // Stopped at its limit, the work is done all the same.
        let (tell, told) = tokio::sync::oneshot::channel();
        let starts = Box::pin(async move {
            let seats = async move {
                tokio::time::sleep(Duration::from_millis(900)).await;
                let _ = tell.send("started");
                json!("late")
            };
            to_its_end(seats).await.unwrap()
        });
        assert_eq!(run(starts).await, None);
        assert_eq!(told.await, Ok("started"));
        // Outside a watched call both only run.
        assert_eq!((blocking(|| 7).await.unwrap(), to_its_end(async { 8 }).await.unwrap()), (7, 8));
    }

    #[test]
    fn the_first_check_is_the_limit_or_two_minutes_and_epic_gets_its_deadline() {
        assert_eq!(first_check("workspace_read_file", Some(30.0), &json!({})), 30.0);
        assert_eq!(first_check("sandbox_output", Some(1860.0), &json!({"wait_for": "end"})), 1860.0, "a wait is not stuck");
        assert_eq!(first_check("run_workflow", None, &json!({})), STUCK_REPORT_S);
        assert_eq!(first_check("x", Some(900.0), &json!({})), STUCK_REPORT_S);
        let epic = first_check("unreal__call_tool", None, &json!({"name": "unreal__call_tool", "arguments": {}}));
        assert!(epic >= crate::mcp::nested::EPIC_CALL_LIMIT_S + EPIC_GRACE_S);
    }

    #[test]
    fn a_slow_tool_counts_as_stuck_only_after_its_normal_time() {
        for build in ["workspace_compile_verse", "workspace_push_verse_changes"] {
            assert_eq!(first_check(build, Some(240.0), &json!({})), 240.0);
            assert_eq!(first_check(build, None, &json!({})), 240.0);
        }
        for start in ["ducky_restart_uefn", "ducky_launch_uefn"] {
            assert_eq!(first_check(start, None, &json!({})), 300.0);
            assert_eq!(first_check(start, Some(900.0), &json!({})), 300.0);
        }
        for maker in ["codex_sound", "codex_image", "ducky_generate_image", "imk_export_sequence", "meshy_text_to_3d", "road_network_pcg_build", "sandbox_setup", "sandbox_fetch", "sandbox_volume_attach"] {
            assert_eq!(first_check(maker, Some(900.0), &json!({})), 600.0, "{maker}");
        }
        assert_eq!(first_check("sandbox_copy_in", Some(900.0), &json!({})), 300.0, "a sandbox tool's own time");
        assert_eq!(first_check("sandbox_stats", Some(900.0), &json!({})), STUCK_REPORT_S, "never sooner");
        // No call gets a new limit: a shorter one of its own still ends it there.
        assert_eq!(first_check("ducky_restart_uefn", Some(200.0), &json!({})), 200.0);
        // Every other tool keeps the two-minute check.
        for other in ["ducky_publish_private_version", "sandbox_clear", "run_workflow", "x"] {
            assert_eq!(first_check(other, None, &json!({})), STUCK_REPORT_S);
            assert_eq!(first_check(other, Some(900.0), &json!({})), STUCK_REPORT_S);
        }
    }

    #[test]
    fn a_stuck_row_names_the_tool_and_a_wait_by_design_never_counts() {
        let who = json!({"conv_id": "0123456789ab", "coding_agent": "codex"});
        let (message, payload, counts) = stuck_row("ducky_terminal_run", 120.4, &who);
        assert_eq!(message, "ducky_terminal_run: waiting_on running command (conv 01234567, 120 s)");
        assert_eq!((payload["phase"].clone(), payload["coding_agent"].clone()), (json!("running command"), json!("codex")));
        assert!(!counts, "a terminal run waits by design");
        let (message, _, counts) = stuck_row("ping", 5.0, &who);
        assert_eq!(message, "ping still running after 5 s");
        assert!(counts);
    }
}
