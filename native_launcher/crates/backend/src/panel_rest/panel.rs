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

/// How long after `hello` a page that said nothing is written down as `page_missing`.
pub const PAGE_LIMIT: Duration = Duration::from_secs(120);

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

    /// After `limit`: true once when the page said nothing at all by then.
    async fn silent_after(&self, limit: impl Future<Output = ()>) -> bool {
        limit.await;
        !self.started.load(Ordering::SeqCst) && !self.failed.load(Ordering::SeqCst) && !self.missing.swap(true, Ordering::SeqCst)
    }

    /// [`Self::silent_after`], but never for a start in the tray: it has no page until the
    /// person opens the window, so its silence is no blank window.
    async fn missing_after(&self, limit: impl Future<Output = ()>, in_tray: bool) -> bool {
        !in_tray && self.silent_after(limit).await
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

/// Started with the run: a page that said nothing within `limit` is written down as
/// `page_missing`, once. It only writes the record; the window is left as it is. A start in
/// the tray is not watched; its page still writes `page_started` when the window opens.
pub async fn watch_for_page(limit: impl Future<Output = ()>) {
    let in_tray = started_in_tray(std::env::var(autostart::START_HIDDEN_ENV).ok().as_deref());
    if PAGE.missing_after(limit, in_tray).await {
        let _ = tokio::task::spawn_blocking(|| crate::api::reports::boot::stage("page_missing")).await;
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

    #[tokio::test]
    async fn an_error_before_the_start_is_kept_once_and_a_good_start_is_no_error() {
        let page = PageWatch::new();
        assert!(page.fail(), "the first error is written");
        assert!(!page.fail(), "a second one is not");
        assert!(page.start(), "a later good report still writes page_started");
        assert!(!page.start());
        assert!(!page.silent_after(std::future::ready(())).await, "the page spoke: nothing is missing");
        let good = PageWatch::new();
        assert!(good.start());
        assert!(!good.fail(), "an error after the start is no start-up error");
    }

    #[tokio::test]
    async fn a_page_silent_past_the_limit_is_written_down_once() {
        // The limit is the future given: ready at once, no waiting.
        let page = PageWatch::new();
        assert!(page.silent_after(std::future::ready(())).await);
        assert!(!page.silent_after(std::future::ready(())).await, "once");
        // A limit that never ends never writes anything.
        let waiting = PageWatch::new();
        let never = tokio::time::timeout(Duration::from_millis(20), waiting.silent_after(std::future::pending())).await;
        assert!(never.is_err());
        assert_eq!(PAGE_LIMIT, Duration::from_secs(120));
    }

    #[tokio::test]
    async fn a_start_in_the_tray_writes_no_page_missing_and_its_page_still_starts() {
        let page = PageWatch::new();
        assert!(!page.missing_after(std::future::ready(()), true).await, "no window: no page_missing");
        assert!(page.start(), "a page opened later still writes page_started");
        let shown = PageWatch::new();
        assert!(shown.missing_after(std::future::ready(()), false).await, "a shown window still is watched");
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
