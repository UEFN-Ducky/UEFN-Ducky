//! The site mailbox: commands a phone or the website sends this PC
//! (`frontend/duckyos_account.py`: `wait_desktop_rpc`, `_poll_desktop_rpc_once`,
//! `_answer_desktop_rpc`, the website part of `dispatch_desktop_rpc`, `start_rpc_waiter`,
//! `stop_rpc_waiter`; `remote_link/mailbox.py`).
//!
//! The waiter holds one wait on the account's desktop-rpc channel: the site answers it the
//! moment a command is sent, so the mailbox is read only when told (and once at start,
//! for a command sent before the wait began). Each command is answered on its own task,
//! so a slow one (`rtc_connect` waits for the page) never holds the next; an id the site
//! delivers again while it still runs is skipped. A failed wait backs off 2 to 10 s.
//!
//! The website may send only [`WEBSITE_RPC`]; chats and commands ride the verified peer
//! link. Two backends must never both read this mailbox: a command answered by the one
//! that cannot run it is lost, so this starts only where the Python waiter does not.
//!
//! `rtc_connect` (`remote_trust.serve`): an approved device's offer goes to the window's
//! page ([`crate::api::port_more::rtc::connect`]), and the page's answer comes back signed by
//! this PC, so the site relaying both can't sit in the middle. A command from another UEFN
//! Ducky of the account (`from`) is sealed both ways by [`crate::ducky_link::answer`].

use std::collections::HashSet;
use std::future::Future;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::sync::Notify;
use tokio::task::JoinHandle;

use super::{presence, remote_trust};
use crate::api::site::{self, collect, Call, Collect};
use crate::api::Api;
use crate::store::pyjson::{pystr, truthy};

pub const BACKOFF_MIN_S: f64 = 2.0;
pub const BACKOFF_MAX_S: f64 = 10.0;
/// The website's whole mailbox surface.
pub const WEBSITE_RPC: [&str; 4] = ["rtc_connect", "rtc_report", "pair_request", "pair_status"];
const CHANNEL: &str = "/api/v1/plugins/uefn-ducky/channels/desktop-rpc";
const NOT_ALLOWED: &str = "method not allowed";

/// The pause after another failed wait: doubles, never past 10 s (a phone's command waits).
pub fn next_backoff(current: f64) -> f64 {
    (current * 2.0).clamp(BACKOFF_MIN_S, BACKOFF_MAX_S)
}

static RUNNING: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Default::default);
static WAITER: LazyLock<Mutex<Option<JoinHandle<()>>>> = LazyLock::new(Default::default);
static WAKE: LazyLock<Notify> = LazyLock::new(Notify::new);

fn running() -> MutexGuard<'static, HashSet<String>> {
    RUNNING.lock().unwrap_or_else(PoisonError::into_inner)
}

fn waiter() -> MutexGuard<'static, Option<JoinHandle<()>>> {
    WAITER.lock().unwrap_or_else(PoisonError::into_inner)
}

/// `str(value or "")`.
fn text(value: &Value) -> String {
    if truthy(value) {
        pystr(value)
    } else {
        String::new()
    }
}

/// Its id leaves the running set when the job ends, a panicking one included.
struct Done(String);

impl Drop for Done {
    fn drop(&mut self) {
        running().remove(&self.0);
    }
}

/// Run `job` on its own task; false when that id runs already (a redelivered copy).
pub fn submit(job_id: String, job: impl Future<Output = ()> + Send + 'static) -> bool {
    if !job_id.is_empty() && !running().insert(job_id.clone()) {
        return false;
    }
    tokio::spawn(async move {
        let _done = (!job_id.is_empty()).then(|| Done(job_id));
        job.await;
    });
    true
}

/// One wait on the channel: `(told, cursor)`, told when a command was sent to this account
/// since `cursor`; the cursor goes back in next time.
pub async fn wait_channel(api: &Api, cursor: Option<i64>) -> Result<(bool, Option<i64>), String> {
    let path = match cursor {
        None => CHANNEL.to_string(),
        Some(cursor) => format!("{CHANNEL}?after={cursor}"),
    };
    let call = Call { method: "GET", path: &path, body: None, allow_anonymous: false, anonymous: false, timeout: Duration::from_secs(40) };
    let answer = site::request(api, call).await.map_err(|refused| refused.message)?;
    let Some(parsed) = answer.parsed.filter(|_| (200..300).contains(&answer.status)) else {
        return Err("Can't connect right now. Try again.".into());
    };
    let next = parsed.get("cursor").and_then(Value::as_i64);
    Ok((parsed.get("messages").is_some_and(truthy), next.or(cursor)))
}

fn mailbox_call<'a>(event: &'a str, error_code: &'static str, timeout: u64) -> Collect<'a> {
    Collect { plugin: "uefn-ducky", event, unavailable_code: "rpc_unavailable", error_code, allow_anonymous: false, timeout: Duration::from_secs(timeout), retries: 0 }
}

/// Read one command and start answering it: whether there was one.
pub async fn poll_once(api: &Arc<Api>) -> Result<bool, String> {
    let ask = json!({"version": site::app_version(), "direct": true, "protocol": 1});
    let pending = collect(api, mailbox_call("desktop-rpc-wait", "rpc_wait_failed", 25), &ask).await.map_err(|refused| refused.message)?;
    if !pending.get("pending").is_some_and(truthy) {
        return Ok(false);
    }
    let pending = Value::Object(pending);
    let api = Arc::clone(api);
    submit(text(&pending["id"]), async move { answer(&api, &pending).await });
    Ok(true)
}

/// Run one command and post its result to the site.
pub async fn answer(api: &Arc<Api>, pending: &Value) {
    let method = text(&pending["method"]);
    let sender = text(&pending["from"]);
    let out = if !sender.is_empty() {
        crate::ducky_link::answer(api, &text(&pending["id"]), &sender, &method, &pending["args"]).await
    } else if !WEBSITE_RPC.contains(&method.as_str()) {
        json!({"ok": false, "error": NOT_ALLOWED})
    } else {
        let args = if pending["args"].is_object() { pending["args"].clone() } else { json!({}) };
        dispatch(api, &method, &args).await
    };
    let mut body = json!({"id": text(&pending["id"]), "ok": truthy(&out["ok"])});
    if let Some(result) = out.get("result") {
        body["result"] = result.clone();
    }
    if truthy(&out["error"]) {
        body["error"] = out["error"].clone();
    }
    let _ = collect(api, mailbox_call("desktop-rpc-result", "rpc_result_failed", 15), &body).await;
}

/// A website command (one of [`WEBSITE_RPC`]): `{ok, result | error}`.
pub async fn dispatch(api: &Arc<Api>, method: &str, args: &Value) -> Value {
    let Ok(store) = api.repos.store().await else { return json!({"ok": false, "error": "the store did not open"}) };
    match method {
        "pair_request" => {
            let (answer, news) = remote_trust::pair_request(store, args).await;
            if let Some((id, row)) = news {
                remote_trust::announce(api, &id, &row);
            }
            answer
        }
        "pair_status" => remote_trust::pair_status(store, args).await,
        "rtc_report" => {
            presence::note_report(args);
            crate::api::usage_events::remote_link(api, args).await;
            json!({"ok": true, "result": true})
        }
        _ => {
            // Only a device approved in this PC's window may open it.
            let why = remote_trust::check_offer(store, args).await;
            if !why.is_empty() {
                return json!({"ok": false, "error": why, "result": {"error": why, "pair": true}});
            }
            let raw = args.as_object().cloned().unwrap_or_default();
            let out = crate::api::port_more::rtc::connect(api, &raw).await;
            signed_answer(store, args, out).await
        }
    }
}

/// The page's answer to an approved offer, signed by this PC (`remote_trust.serve`).
async fn signed_answer(store: &crate::store::Store, args: &Value, mut out: Value) -> Value {
    if truthy(&out["error"]) && !truthy(&out["answer"]) {
        return json!({"ok": false, "error": pystr(&out["error"]), "result": out});
    }
    let sdp = |v: &Value| v.get("sdp").and_then(Value::as_str).unwrap_or_default().to_string();
    let msg = remote_trust::answer_message(&text(&args["session"]), &sdp(&args["offer"]), &sdp(&out["answer"]));
    match (remote_trust::sign(store, &msg).await, remote_trust::pc_pub_b64(store).await) {
        (Ok(sig), Ok(public)) => {
            out["pcSig"] = sig.into();
            out["pcPub"] = public.into();
            json!({"ok": true, "result": out})
        }
        (Err(why), _) | (_, Err(why)) => json!({"ok": false, "error": why}),
    }
}

async fn pause(seconds: f64) {
    let _ = tokio::time::timeout(Duration::from_secs_f64(seconds), WAKE.notified()).await;
}

async fn wait_loop(api: Arc<Api>) {
    let mut cursor = None;
    // A command sent before this wait began (start, remote access just turned on, after
    // an error): read the mailbox once without being told.
    let mut told = true;
    let mut backoff = BACKOFF_MIN_S;
    loop {
        // The site offers Open only for a Live PC, and a PC is Live only with remote access on.
        if !presence::remote_access(&api).await {
            told = true;
            pause(5.0).await;
            continue;
        }
        let round = async {
            if !told {
                (told, cursor) = wait_channel(&api, cursor).await?;
            }
            if told {
                while poll_once(&api).await? {}
                told = false;
            }
            Ok::<(), String>(())
        }
        .await;
        match round {
            Ok(()) => backoff = BACKOFF_MIN_S,
            Err(_) => {
                told = true;
                pause(backoff).await;
                backoff = next_backoff(backoff);
            }
        }
    }
}

/// Start the waiter ([`presence::start`] does, signed in). Nothing when it runs.
pub fn start(api: &Arc<Api>) {
    let mut waiter = waiter();
    if waiter.as_ref().is_some_and(|task| !task.is_finished()) {
        return;
    }
    *waiter = Some(tokio::spawn(wait_loop(Arc::clone(api))));
}

/// Stop the waiter at once, a wait in flight included. Commands already taken finish.
pub fn stop() {
    if let Some(task) = waiter().take() {
        task.abort();
    }
}

pub fn waiting() -> bool {
    waiter().as_ref().is_some_and(|task| !task.is_finished())
}

/// Parity probe (`POST /__rs/mailbox/{what}`).
pub async fn probe(api: &Arc<Api>, what: &str, body: &Value) -> Value {
    let done = |out: Result<Value, String>| match out {
        Ok(result) => json!({"ok": true, "result": result}),
        Err(error) => json!({"ok": false, "error": error}),
    };
    match what {
        "wait" => done(wait_channel(api, body["cursor"].as_i64()).await.map(|(told, cursor)| json!([told, cursor]))),
        "poll_once" => done(poll_once(api).await.map(Value::from)),
        "answer" => {
            answer(api, &body["pending"]).await;
            done(Ok(Value::Null))
        }
        "jobs" => done(Ok(json!(running().len()))),
        "waiting" => done(Ok(json!(waiting()))),
        _ => done(Err(format!("unknown probe {what}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_wait_backs_off_to_ten_seconds() {
        let mut pause = BACKOFF_MIN_S;
        let seen: Vec<f64> = (0..5).map(|_| {
            let next = next_backoff(pause);
            std::mem::replace(&mut pause, next)
        }).collect();
        assert_eq!(seen, [2.0, 4.0, 8.0, 10.0, 10.0]);
        assert_eq!(next_backoff(0.0), BACKOFF_MIN_S);
    }

    #[tokio::test]
    async fn an_approved_offer_reaches_the_page_and_comes_back_signed() {
        let dir = std::env::temp_dir().join(format!("ducky-mailbox-rtc-{}", std::process::id()));
        let api = Api::new(Arc::new(crate::store::http::Repos::new(dir.clone())), std::collections::HashMap::new());
        let store = api.repos.store().await.unwrap();
        // The same key plays both ends here: this PC approves itself and signs its own offer.
        let public = remote_trust::pc_pub_b64(store).await.unwrap();
        remote_trust::approve(store, &public, "test PC").await.unwrap();
        let offer = json!({"session": "mbx1", "offer": {"type": "offer", "sdp": "v=0\r\n"}, "protocol": 1});
        let args = Value::Object(remote_trust::sign_offer(store, offer.as_object().unwrap()).await.unwrap());
        let waiting = tokio::spawn({
            let (api, args) = (Arc::clone(&api), args.clone());
            async move { dispatch(&api, "rtc_connect", &args).await }
        });
        let answer = json!({"type": "answer", "sdp": "v=0\r\na=answer\r\n"});
        while !crate::api::port_more::rtc::resolve("mbx1", Some(&answer), "", "fp") {
            tokio::task::yield_now().await;
        }
        let out = waiting.await.unwrap();
        assert_eq!(out["ok"], true, "{out}");
        assert!(remote_trust::check_answer(&public, &args, &out["result"]), "{out}");
        let unsigned = dispatch(&api, "rtc_connect", &offer).await;
        assert_eq!((unsigned["ok"].clone(), unsigned["result"]["pair"].clone()), (json!(false), json!(true)));
        drop(std::fs::remove_dir_all(dir));
    }

    #[tokio::test]
    async fn a_slow_command_holds_neither_the_next_nor_its_copy() {
        let slow = Arc::new(Notify::new());
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let (wait, said) = (Arc::clone(&slow), tx.clone());
        assert!(submit("job-slow".into(), async move {
            wait.notified().await;
            let _ = said.send("slow");
        }));
        assert!(!submit("job-slow".into(), async {}), "a redelivered id that still runs is skipped");
        assert!(submit("job-quick".into(), async move {
            let _ = tx.send("quick");
        }));
        assert_eq!(rx.recv().await, Some("quick"));
        slow.notify_one();
        assert_eq!(rx.recv().await, Some("slow"));
        for _ in 0..100 {
            if !running().contains("job-slow") {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(!running().contains("job-slow") && !running().contains("job-quick"));
        assert!(submit("job-slow".into(), async {}), "a finished id runs again");
    }
}
