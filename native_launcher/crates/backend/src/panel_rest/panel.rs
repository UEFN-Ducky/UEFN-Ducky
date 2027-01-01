//! `PanelApi`'s own methods (`frontend/ui_web/panel_api.py`): the windows' side of the
//! UI request broker ([`super::ui_rpc`]) and the UI's perf samples.
//!
//! `notify_activity` is in [`crate::notify`] and the crash-reload tabs in [`super::os`].
//! The listener status (`get_listener_status`) is `bridge/status.rs`'s.

use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Map, Value};

use super::ui_rpc;
use crate::api::Api;
use crate::store::pyjson::{float, pystr, truthy};

type Fields = Map<String, Value>;

fn arg(args: &Fields, key: &str) -> String {
    args.get(key).filter(|v| truthy(v)).map(pystr).unwrap_or_default()
}

/// A window answers a `ui_rpc_request`; the other windows close it (`ui_rpc_settled`), so
/// an answer there can't land after this one.
pub async fn ui_rpc_respond(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let rid = arg(&args, "request_id");
    let payload = args.get("payload").filter(|p| truthy(p)).cloned().unwrap_or_else(|| json!({}));
    let answered = ui_rpc::respond(&api, &rid, &payload, "").await?;
    if answered {
        api.publish(vec![json!({"type": "ui_rpc_settled", "request_id": rid})]);
    }
    Ok(answered.into())
}

/// The questions still open, after a window reloads (never a made-up answer).
pub async fn ui_rpc_pending_questions(api: Arc<Api>, _args: Fields) -> Result<Value, String> {
    ui_rpc::pending_questions(&api).await
}

/// The window the request was for took it (Show me, a tour); it answers when done.
pub async fn ui_rpc_ack(_api: Arc<Api>, args: Fields) -> Result<Value, String> {
    Ok(ui_rpc::ack(&arg(&args, "request_id")).await.into())
}

/// A request sent to every window: true for the first window to claim it.
pub async fn ui_rpc_claim(_api: Arc<Api>, args: Fields) -> Result<Value, String> {
    Ok(ui_rpc::claim(&arg(&args, "request_id")).await.into())
}

/// The first look at a page that said nothing since `hello`: one that finished loading and
/// never started is loaded again this early (Jan 1 2027: 4 of 9 unclean exits never got past
/// `hello`, all ended by the person before the two minutes were over).
const PAGE_FIRST_LOOK: Duration = Duration::from_secs(30);
/// How long after `hello` a page that said nothing is written down as `page_missing`, and is
/// loaded again also while it still loads (Dec 16 2026: 95 s to the page on a slow PC).
const PAGE_LIMIT: Duration = Duration::from_secs(120);
/// How long a page that did start gets to answer a look.
const PAGE_ANSWER: Duration = Duration::from_secs(10);
/// What the page gets after it was loaded again, before the person is asked.
const PAGE_SECOND_CHANCE: Duration = Duration::from_secs(60);

/// What the window asks when its page never started.
const EMPTY_TEXT: &str = "Ducky's window did not load.\n\nRestart Ducky now? Running chats pause and go on after the restart.\n\nYes restarts Ducky, No keeps waiting.";

/// Run in the main window's page. One that started says so again: a backend that came back
/// after a crash never heard it. One that loaded without starting loads again, once per window;
/// with `LATE` also one that still loads. A window still on its blank first page is left alone.
const LOOK_JS: &str = r#"(function(){
if(location.protocol!=="http:")return;
var started=window.__duckyStarted,key="ducky-loaded-again";
if(!started&&((!LATE&&document.readyState!=="complete")||sessionStorage.getItem(key)))return;
var headers=window.__duckyLocalSecret?{"X-Ducky-Local-Secret":window.__duckyLocalSecret}:{};
fetch("/__panel_boot",{method:"POST",headers:headers,body:started?'{"started":true}':'{"error":"The page never started: loaded again"}'}).catch(function(){});
if(started)return;
sessionStorage.setItem(key,"1");
setTimeout(function(){location.reload()},300);
})()"#;

/// What the watch asks of the window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ask {
    /// Look at the page ([`LOOK_JS`]).
    Look { late: bool },
    /// Ask the person whether Ducky restarts.
    Restart,
}

fn ask_window(ask: Ask) {
    match ask {
        Ask::Look { late } => crate::launcher_event("window_js", json!({"wid": "main", "js": LOOK_JS.replace("LATE", if late { "true" } else { "false" })})),
        Ask::Restart => crate::launcher_event("page_empty", json!({"text": EMPTY_TEXT})),
    }
}

/// What the run's page has said about its start, so each boot stage is written once.
struct PageWatch {
    started: AtomicBool,
    failed: AtomicBool,
    missing: AtomicBool,
}

impl PageWatch {
    const fn new() -> Self {
        Self { started: AtomicBool::new(false), failed: AtomicBool::new(false), missing: AtomicBool::new(false) }
    }

    /// True the first time the page says it started.
    fn start(&self) -> bool {
        !self.started.swap(true, Ordering::SeqCst)
    }

    /// True for the page's first error, while it has not started (as `boot_report.page_error`:
    /// what a page hits after its start is no start-up error).
    fn fail(&self) -> bool {
        !self.started.load(Ordering::SeqCst) && !self.failed.swap(true, Ordering::SeqCst)
    }

    fn is_up(&self) -> bool {
        self.started.load(Ordering::SeqCst)
    }

    /// True once, when the page said nothing at all.
    fn silent(&self) -> bool {
        !self.is_up() && !self.failed.load(Ordering::SeqCst) && !self.missing.swap(true, Ordering::SeqCst)
    }

    /// One run's watch, over as soon as the page started: look early, look again at
    /// [`PAGE_LIMIT`], write `page_missing`, then ask the person, if the window is `shown`.
    async fn follow<F: Future<Output = ()>>(&self, wait: impl Fn(Duration) -> F, ask: impl Fn(Ask), note: impl Fn(&'static str), shown: impl Fn() -> bool) {
        wait(PAGE_FIRST_LOOK).await;
        if self.is_up() {
            return;
        }
        ask(Ask::Look { late: false });
        wait(PAGE_LIMIT - PAGE_FIRST_LOOK).await;
        if self.is_up() {
            return;
        }
        ask(Ask::Look { late: true });
        wait(PAGE_ANSWER).await;
        if self.silent() {
            note("page_missing");
        }
        if self.is_up() {
            return;
        }
        wait(PAGE_SECOND_CHANCE).await;
        if !self.is_up() && shown() {
            ask(Ask::Restart);
        }
    }
}

/// The launcher's [`autostart::START_HIDDEN_ENV`]: this run started in the tray, with no window.
fn started_in_tray(hidden: Option<&str>) -> bool {
    hidden.is_some_and(|value| value.trim() == "1")
}

static PAGE: PageWatch = PageWatch::new();

/// The window's page ran its main script (`boot_report.page_started`): the run's
/// `page_started` stage, once, and on Linux and macOS the mark that keeps a version an
/// update just swapped in. Said by the page itself, never read from a click or the focus:
/// an update that finishes behind other windows has neither.
pub async fn page_started(api: &Arc<Api>) {
    let first = PAGE.start();
    let versions = api.repos.data_dir().join("versions");
    let _ = tokio::task::spawn_blocking(move || {
        crate::api::update::unix::confirm_swap(&versions, crate::api::site::app_version());
        if first {
            crate::api::reports::boot::stage("page_started");
        }
    })
    .await;
}

/// The page's script failed before it started (`boot.js`): its first line goes into the
/// run's record as `page_error`, so a window that stayed blank says why in the crash
/// report. Never the update's mark: only a page that started keeps a swapped-in version.
pub async fn page_error(message: &str) {
    if !PAGE.fail() {
        return;
    }
    let note = crate::api::reports::boot::page_error_line(message);
    let _ = tokio::task::spawn_blocking(move || crate::api::reports::boot::stage_note("page_error", &note)).await;
}

fn write_stage(name: &'static str) {
    drop(tokio::task::spawn_blocking(move || crate::api::reports::boot::stage(name)));
}

/// Started with the run: [`PageWatch::follow`]. A start in the tray has no page until the
/// person opens the window: its record says `in_tray`, so a run that ends there does not read as
/// one that hung at `hello`, and its page still writes `page_started` later.
pub async fn watch_for_page() {
    if started_in_tray(std::env::var(autostart::START_HIDDEN_ENV).ok().as_deref()) {
        return write_stage("in_tray");
    }
    PAGE.follow(tokio::time::sleep, ask_window, write_stage, || !crate::api::update::switch::in_tray()).await;
}

/// How far the main window got without its page's help (`__window_stage`): its own record is
/// written only when it ends, so a run that is killed had none.
pub fn window_stage(name: &str) {
    if let Some(name) = crate::api::reports::boot::WINDOW_STAGES.into_iter().find(|known| *known == name) {
        write_stage(name);
    }
}

/// This window is the one the person is using, or it is closing.
pub async fn ui_rpc_active(_api: Arc<Api>, args: Fields) -> Result<Value, String> {
    ui_rpc::mark_active(&arg(&args, "client_id"), args.get("active").is_none_or(truthy)).await;
    Ok(true.into())
}

/// Long tasks and frame stalls from the page's perf monitor, kept when notable; a freeze with
/// how busy the PC was then ([`freeze_meta`](crate::app_services::busy_pc::freeze_meta)).
pub async fn report_ui_perf(_api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let entries = match args.get("entries") {
        Some(Value::Array(entries)) => entries,
        // `for entry in entries or []`: text and objects hold no entry; a number raises.
        Some(Value::Number(n)) if n.as_f64() != Some(0.0) => return Ok(false.into()),
        Some(Value::Bool(true)) => return Ok(false.into()),
        _ => return Ok(true.into()),
    };
    for entry in entries.iter().filter_map(Value::as_object) {
        let kind = entry.get("kind").filter(|v| truthy(v)).map(pystr).unwrap_or_else(|| "ui_stall".into());
        // The window's memory numbers, once a minute: for `ducky_memory_report`, never a stall.
        if kind == "ui_memory" {
            crate::api::reports::boot::note_window_memory(entry);
            continue;
        }
        let name = entry.get("name").filter(|v| truthy(v)).map(pystr).unwrap_or_else(|| kind.clone());
        let Some(duration_ms) = float(entry.get("duration_ms").unwrap_or(&Value::Null)) else { return Ok(false.into()) };
        let mut meta: Map<String, Value> =
            entry.iter().filter(|(k, v)| !["kind", "name", "duration_ms"].contains(&k.as_str()) && !v.is_null()).map(|(k, v)| (k.clone(), v.clone())).collect();
        meta.extend(crate::app_services::busy_pc::freeze_meta(&kind, duration_ms));
        crate::perf::trace(&kind, &name, duration_ms, meta.into());
    }
    Ok(true.into())
}

/// Parity probe (`POST /__rs/ui_rpc/{what}`): the tool side of the broker, which the
/// `/__panel_rpc` endpoint calls.
pub async fn probe(api: &Arc<Api>, what: &str, body: &Value) -> Value {
    let rid = body["request_id"].as_str().unwrap_or_default();
    let conv = body["conv_id"].as_str().unwrap_or_default();
    let timeout = Duration::from_secs_f64(body["timeout"].as_f64().unwrap_or(0.0));
    let out = match what {
        "submit" => {
            let params = body["params"].as_object().cloned().unwrap_or_default();
            ui_rpc::submit(api, body["method"].as_str().unwrap_or_default(), &params).await.map(|(rid, event)| json!({"request_id": rid, "event": event}))
        }
        "wait" => Ok(ui_rpc::wait(rid, timeout).await.unwrap_or(Value::Null)),
        "wait_ack" => Ok(ui_rpc::wait_ack(rid, timeout).await.into()),
        "window_for" => Ok(ui_rpc::window_for(body["method"].as_str().unwrap_or_default()).await.into()),
        "respond" => ui_rpc::respond(api, rid, &body["payload"], body["free_text"].as_str().unwrap_or_default()).await.map(Value::from),
        "cancel" => {
            ui_rpc::cancel(rid).await;
            Ok(Value::Null)
        }
        "drop_for_conv" => ui_rpc::drop_for_conv(api, conv).await.map(Value::from),
        "has_pending_for_conv" => ui_rpc::has_pending_for_conv(api, conv).await.map(Value::from),
        "pending_question" => ui_rpc::pending_question(api, conv).await.map(|q| q.unwrap_or(Value::Null)),
        "question_gate" => ui_rpc::question_gate(api, conv, timeout).await.map(Value::from),
        "reset" => {
            ui_rpc::reset().await;
            Ok(Value::Null)
        }
        _ => Err(format!("unknown probe {what}")),
    };
    match out {
        Ok(result) => json!({"ok": true, "result": result}),
        Err(error) => json!({"ok": false, "error": error}),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::reports::boot::window_memory;

    #[test]
    fn an_error_before_the_start_is_kept_once_and_a_good_start_is_no_error() {
        let page = PageWatch::new();
        assert!(page.fail(), "the first error is written");
        assert!(!page.fail(), "a second one is not");
        assert!(page.start(), "a later good report still writes page_started");
        assert!(!page.start());
        assert!(!page.silent(), "the page spoke: nothing is missing");
        let good = PageWatch::new();
        assert!(good.start());
        assert!(!good.fail(), "an error after the start is no start-up error");
    }

    /// A whole watch without waiting; the page starts (or fails) once `after` has passed. What
    /// was asked and written, each with the second it happened.
    async fn watched(after: Option<(u64, bool)>, shown: bool) -> Vec<(u64, String)> {
        let page = PageWatch::new();
        let (at, said) = (std::cell::Cell::new(0), std::cell::RefCell::new(Vec::new()));
        let wait = |time: Duration| {
            at.set(at.get() + time.as_secs());
            match after {
                Some((second, true)) if at.get() >= second => page.start(),
                Some((second, false)) if at.get() >= second => page.fail(),
                _ => false,
            };
            std::future::ready(())
        };
        let add = |what: String| said.borrow_mut().push((at.get(), what));
        page.follow(wait, |ask| add(format!("{ask:?}")), |stage| add(stage.into()), || shown).await;
        said.into_inner()
    }

    #[tokio::test]
    async fn a_page_that_never_starts_is_loaded_again_and_then_the_person_is_asked() {
        let all = [(30, "Look { late: false }"), (120, "Look { late: true }"), (130, "page_missing"), (190, "Restart")].map(|(at, what)| (at, what.to_string()));
        assert_eq!(watched(None, true).await, all);
        // In the tray nobody looks at it: no box.
        assert_eq!(watched(None, false).await, all[..3]);
        // One that said why it failed is no silent one, and the person still is asked.
        assert_eq!(watched(Some((30, false)), true).await, [all[0].clone(), all[1].clone(), all[3].clone()]);
    }

    #[tokio::test]
    async fn a_page_that_starts_ends_the_watch() {
        assert!(watched(Some((3, true)), true).await.is_empty());
        assert_eq!(watched(Some((95, true)), true).await.len(), 1, "a slow PC's page: one look, no box");
        // A backend that came back after a crash: the page is up and answers the look.
        assert_eq!(watched(Some((130, true)), true).await.len(), 2, "no page_missing, no box");
        assert_eq!(watched(Some((190, true)), true).await.len(), 3, "the second load worked: no box");
    }

    #[test]
    fn a_look_never_reloads_a_page_that_started_and_reloads_only_once() {
        let started = LOOK_JS.find("if(started)return;").expect("a started page is left alone");
        assert!(started < LOOK_JS.find("location.reload()").unwrap());
        assert!(LOOK_JS.find("sessionStorage.getItem(key)").unwrap() < LOOK_JS.find("sessionStorage.setItem(key").unwrap());
        assert_eq!(LOOK_JS.matches("LATE").count(), 1);
        // The page's own mark, set before it reports its start.
        let main = include_str!("../../../../../ducky_app/frontend/ui_web/web/src/main.tsx");
        assert!(main.contains(").__duckyStarted = true;"));
    }

    #[test]
    fn only_a_start_in_the_tray_counts_as_one() {
        assert!(started_in_tray(Some("1")));
        assert!(!started_in_tray(Some("0")) && !started_in_tray(Some("")) && !started_in_tray(None));
    }

    #[tokio::test]
    async fn the_windows_memory_entry_reaches_the_report_and_a_stall_does_not() {
        let api = Api::new(Arc::new(crate::store::http::Repos::new(std::env::temp_dir().join("ducky-ui-perf"))), std::collections::HashMap::new());
        let report = |entries: Value| report_ui_perf(Arc::clone(&api), json!({"entries": entries}).as_object().cloned().unwrap());
        let memory = json!({"kind": "ui_memory", "name": "ui_memory", "duration_ms": 0, "js_heap_mb": 212, "dom_nodes": 48210, "cached_chats": 3});
        assert_eq!(report(json!([memory])).await, Ok(json!(true)));
        let kept = window_memory().expect("the window's numbers");
        assert_eq!((kept["js_heap_mb"].clone(), kept["dom_nodes"].clone()), (json!(212), json!(48210)));
        assert!(kept.get("kind").is_none() && kept.get("duration_ms").is_none());
        assert_eq!(report(json!([{"kind": "ui_stall", "name": "long_task", "duration_ms": 900}])).await, Ok(json!(true)));
        assert_eq!(window_memory().unwrap()["js_heap_mb"], 212, "a stall leaves it as it was");
    }
}
