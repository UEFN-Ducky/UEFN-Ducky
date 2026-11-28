//! Alerts (`frontend/notifications.py`, `PanelApi.notify_activity`): something that needs
//! you, something that failed, long work that finished.
//!
//! Each alert goes to the windows as an `os_notification` push (the window process owns
//! the tray and the merging of close toasts, and skips it while a Ducky window is in
//! front, as `show_forwarded` does), and joins the next batch for the account
//! ([`presence::send_account_alerts`]): one row per chat or workflow, the newest wins.
//! Only a name and a short status line leave the PC; `detail` stays in the toast.
//!
//! ponytail: this process can't read the keyboard and mouse idle time (it needs
//! windows-sys `Win32_UI_Input_KeyboardAndMouse`), so every alert counts as "away" and
//! may push the phone, as Python does where it can't tell.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::extract::{Path, State};
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{json, Map, Value};
use sha1::{Digest, Sha1};
use tokio::task::JoinHandle;

use crate::api::{Api, Method, Reach};
use crate::panel_rest::presence;
use crate::store::pyjson::{pystr, truthy};

type Fields = Map<String, Value>;

pub const LONG_WORK_S: f64 = 20.0;
/// The same alert inside this window is one alert.
pub const SAME_ALERT_S: f64 = 60.0;
/// The first alert of a batch waits this long for others before the batch goes out.
pub const SITE_BATCH_S: f64 = 8.0;
pub const SITE_BATCH_MAX: usize = 20;
const LEVELS: [&str; 4] = ["ok", "error", "ask", "info"];
const KINDS: [&str; 3] = ["chat", "workflow", "settings"];
const SITE_KINDS: [&str; 2] = ["chat", "workflow"];

#[derive(Default)]
struct Queue {
    recent: HashMap<String, Instant>,
    /// The batch, oldest key first.
    batch: Vec<(String, Value)>,
    timer: Option<JoinHandle<()>>,
}

static STATE: LazyLock<Mutex<Queue>> = LazyLock::new(Default::default);

fn state() -> MutexGuard<'static, Queue> {
    STATE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// `_clip`: whitespace collapsed, at most `most` characters ending in "…".
pub fn clip(raw: &str, most: usize) -> String {
    let said = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if said.chars().count() <= most {
        return said;
    }
    let cut: String = said.chars().take(most.saturating_sub(1)).collect();
    format!("{}…", cut.trim_end())
}

/// One alert, as `alert(title, status, level=, kind=, target_id=, detail=)` takes it.
#[derive(Default, Clone)]
pub struct Alert {
    pub title: String,
    pub status: String,
    pub level: String,
    pub kind: String,
    pub target_id: String,
    pub detail: String,
}

/// Announce one alert. False when it repeated one from the last [`SAME_ALERT_S`].
pub fn alert(api: &Api, raw: Alert) -> bool {
    let level = if LEVELS.contains(&raw.level.as_str()) { raw.level } else { "info".into() };
    let kind = if KINDS.contains(&raw.kind.as_str()) && !raw.target_id.is_empty() { raw.kind } else { String::new() };
    let target: String = if kind.is_empty() { String::new() } else { raw.target_id.trim().chars().take(80).collect() };
    let title = Some(clip(&raw.title, 80)).filter(|t| !t.is_empty()).unwrap_or_else(|| "UEFN Ducky".into());
    let status = clip(&raw.status, 160);
    let detail = raw.detail.trim().to_string();
    let digest = if detail.is_empty() { String::new() } else { Sha1::digest(detail.as_bytes()).iter().take(4).map(|b| format!("{b:02x}")).collect() };
    let key = format!("{kind}:{}:{level}:{status}:{digest}", if target.is_empty() { &title } else { &target });
    {
        let mut state = state();
        state.recent.retain(|_, at| at.elapsed().as_secs_f64() <= SAME_ALERT_S);
        if state.recent.contains_key(&key) {
            return false;
        }
        state.recent.insert(key, Instant::now());
    }
    let toast = Some(clip(&detail, 240)).filter(|t| !t.is_empty()).unwrap_or_else(|| status.clone());
    api.publish(vec![json!({"type": "os_notification", "title": title, "text": toast, "kind": kind, "id": target, "level": level})]);
    let on_site = SITE_KINDS.contains(&kind.as_str());
    let at = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let item = json!({
        "title": title,
        "body": status,
        "level": level,
        "kind": if on_site { kind.as_str() } else { "" },
        "id": if on_site { target.as_str() } else { "" },
        "push": true,
        "at": at,
    });
    queue_site(api, item);
    true
}

/// This PC only (`local_alert`): a tray notification, never the account batch or a phone
/// push. For what must not travel through the site (a device asking to be approved).
/// The window skips it while a Ducky window is in front.
pub fn local_alert(api: &Api, title: &str, said: &str) {
    let title = Some(clip(title, 80)).filter(|t| !t.is_empty()).unwrap_or_else(|| "UEFN Ducky".into());
    api.publish(vec![json!({"type": "os_notification", "title": title, "text": clip(said, 240), "kind": "", "id": "", "level": "ask"})]);
}

fn queue_site(api: &Api, mut item: Value) {
    let key = if truthy(&item["kind"]) { format!("{}:{}", pystr(&item["kind"]), pystr(&item["id"])) } else { format!("title:{}", pystr(&item["title"])) };
    let mut state = state();
    if let Some(at) = state.batch.iter().position(|(kept, _)| *kept == key) {
        let (_, prev) = state.batch.remove(at);
        if truthy(&prev["push"]) {
            item["push"] = true.into(); // a newer status still owes the phone the older push
        }
    }
    state.batch.push((key, item));
    if state.timer.is_none() {
        if let Some(api) = api.handle() {
            state.timer = Some(tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs_f64(SITE_BATCH_S)).await;
                send_site(&api, false).await;
            }));
        }
    }
}

/// Send the waiting batch (its last [`SITE_BATCH_MAX`] rows). `now`: tests, before the timer.
async fn send_site(api: &Api, now: bool) {
    let batch: Vec<Value> = {
        let mut state = state();
        if let Some(timer) = state.timer.take().filter(|_| now) {
            timer.abort();
        }
        let rows = std::mem::take(&mut state.batch);
        let skip = rows.len().saturating_sub(SITE_BATCH_MAX);
        rows.into_iter().skip(skip).map(|(_, item)| item).collect()
    };
    if !batch.is_empty() {
        presence::send_account_alerts(api, &batch).await;
    }
}

/// An activity-list job only the UI runs (an install, a plugin's job) ended: an alert
/// when it failed or took long work.
pub async fn notify_activity(api: Arc<Api>, args: Fields) -> Result<Value, String> {
    let job = args.get("job").filter(|j| j.is_object()).cloned().unwrap_or_else(|| json!({}));
    let failed = job["phase"] == "error";
    let seconds = match &job["seconds"] {
        Value::Number(n) => n.as_f64().unwrap_or(0.0),
        Value::String(s) => s.trim().parse().unwrap_or(0.0),
        Value::Bool(b) => f64::from(u8::from(*b)),
        _ => 0.0,
    };
    if !failed && (job["phase"] != "done" || seconds < LONG_WORK_S) {
        return Ok(false.into());
    }
    let said = |key: &str| if truthy(&job[key]) { pystr(&job[key]) } else { String::new() };
    let title = Some(said("title")).filter(|t| !t.is_empty()).unwrap_or_else(|| "UEFN Ducky".into());
    let raw = Alert {
        title,
        status: (if failed { "Failed." } else { "Finished." }).into(),
        level: (if failed { "error" } else { "ok" }).into(),
        detail: said("detail"),
        ..Alert::default()
    };
    Ok(alert(&api, raw).into())
}

pub fn methods() -> HashMap<&'static str, Method> {
    HashMap::from([("notify_activity", Method { run: |api, args| Box::pin(notify_activity(api, args)), reach: Reach::Anyone })])
}

/// Tests: forget the recent alerts and drop the batch.
pub fn reset() {
    let mut state = state();
    if let Some(timer) = state.timer.take() {
        timer.abort();
    }
    *state = Queue::default();
}

/// Parity probe (`POST /__rs/notify/{what}`).
pub async fn probe(api: &Arc<Api>, what: &str, body: &Value) -> Value {
    let field = |key: &str| if truthy(&body[key]) { pystr(&body[key]) } else { String::new() };
    match what {
        "alert" => {
            let level = Some(field("level")).filter(|l| !l.is_empty()).unwrap_or_else(|| "ok".into());
            json!(alert(api, Alert { title: field("title"), status: field("status"), level, kind: field("kind"), target_id: field("target_id"), detail: field("detail") }))
        }
        "notify_activity" => notify_activity(Arc::clone(api), body.as_object().cloned().unwrap_or_default()).await.unwrap_or(Value::Null),
        "flush" => {
            send_site(api, true).await;
            Value::Null
        }
        "reset" => {
            reset();
            Value::Null
        }
        _ => json!({"ok": false, "error": format!("unknown probe {what}")}),
    }
}

/// `POST /__rs/notify/{what}`.
pub fn routes(api: Arc<Api>) -> Router {
    let run = |State(api): State<Arc<Api>>, Path(what): Path<String>, Json(body): Json<Value>| async move { Json(probe(&api, &what, &body).await) };
    Router::new().route("/__rs/notify/{what}", post(run)).with_state(api)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clip_cuts_as_python_does() {
        assert_eq!(clip("  a \n b  ", 80), "a b");
        assert_eq!(clip("abcd efgh", 6), "abcd…");
        assert_eq!(clip("abcdef", 6), "abcdef");
    }
}
