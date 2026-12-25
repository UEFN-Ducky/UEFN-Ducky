//! Alerts (`frontend/notifications.py`, `PanelApi.notify_activity`): something that needs
//! you, something that failed, long work that finished.
//!
//! Each alert goes to Ducky's window as a `toast` event ([`crate::launcher_event`]), which
//! shows it as the system's own notification unless one of Ducky's windows is in front.
//! Alerts close together show as one ([`TOAST_GAP_S`]). A click brings the window up and
//! comes back to [`clicked`], which has the page open that chat, workflow or Settings tab.
//!
//! An alert also joins the next batch for the account ([`presence::send_account_alerts`]):
//! one row per chat or workflow, the newest wins. It pushes the phone only while the person
//! is away from this PC (no keyboard or mouse for `AWAY_S`, or no way to tell).
//! Only a name and a short status line leave the PC; `detail` stays in the notification.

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
/// After a notification, the ones that follow inside this gap wait and show as one.
pub const TOAST_GAP_S: f64 = 6.0;
const LEVELS: [&str; 4] = ["ok", "error", "ask", "info"];
/// `sandbox`: its id is `job:<id>` or `row:<chat>/<row>` (`sandbox::notices`).
const KINDS: [&str; 4] = ["chat", "workflow", "settings", "sandbox"];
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

/// The notifications of the last seconds (`_queue_toast`). Times are seconds on one clock.
#[derive(Default)]
struct Toasts {
    last: Option<f64>,
    waiting: Vec<Value>,
    /// A timer runs that ends in [`Toasts::due`].
    timed: bool,
}

/// What a new notification calls for.
#[derive(Debug, PartialEq)]
enum Toast {
    Show(Value),
    /// Kept: the waiting ones show together after this many seconds.
    After(f64),
    /// Kept: a timer already runs.
    Kept,
}

impl Toasts {
    fn add(&mut self, item: Value, now: f64) -> Toast {
        let gone = self.last.map_or(f64::INFINITY, |at| now - at);
        if !self.timed && gone >= TOAST_GAP_S {
            self.last = Some(now);
            return Toast::Show(item);
        }
        self.waiting.push(item);
        if std::mem::replace(&mut self.timed, true) {
            return Toast::Kept;
        }
        Toast::After((TOAST_GAP_S - gone).max(0.5))
    }

    /// The timer ended: what waited, as one.
    fn due(&mut self, now: f64) -> Option<Value> {
        (self.timed, self.last) = (false, Some(now));
        merged(std::mem::take(&mut self.waiting))
    }
}

/// Several notifications as one: "3 updates", the ones that need the person first. A click
/// opens that first one only when it is a question.
fn merged(mut items: Vec<Value>) -> Option<Value> {
    if items.len() < 2 {
        return items.pop();
    }
    items.sort_by_key(|item| match item["level"].as_str() {
        Some("ask") => 0,
        Some("error") => 1,
        _ => 2,
    });
    let lines: Vec<String> = items.iter().map(|item| format!("{}: {}", pystr(&item["title"]), pystr(&item["text"]))).collect();
    let first = &items[0];
    let (kind, id) = if first["level"] == "ask" { (first["kind"].clone(), first["id"].clone()) } else { (json!(""), json!("")) };
    let mut one = json!({"title": format!("{} updates", items.len()), "text": clip(&lines.join(" · "), 240), "kind": kind, "id": id, "level": first["level"]});
    if items.iter().any(|item| item["always"] == true) {
        one["always"] = true.into();
    }
    Some(one)
}

static TOASTS: LazyLock<Mutex<Toasts>> = LazyLock::new(Default::default);
static STARTED: LazyLock<Instant> = LazyLock::new(Instant::now);
/// What the window was sent, kept only for the parity tests ([`probe`]'s `shown`).
static SHOWN: Mutex<Vec<Value>> = Mutex::new(Vec::new());

fn toasts() -> MutexGuard<'static, Toasts> {
    TOASTS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// To the window, which shows it unless Ducky is in front (`always`: then too).
fn show(item: Value) {
    if tested() {
        SHOWN.lock().unwrap_or_else(PoisonError::into_inner).push(item.clone());
    }
    crate::launcher_event("toast", item);
}

fn flush_toasts() {
    let due = toasts().due(STARTED.elapsed().as_secs_f64());
    if let Some(one) = due {
        show(one);
    }
}

fn queue_toast(item: Value) {
    let next = toasts().add(item, STARTED.elapsed().as_secs_f64());
    match next {
        Toast::Show(item) => show(item),
        Toast::Kept => {}
        Toast::After(wait) => match tokio::runtime::Handle::try_current() {
            Ok(runtime) => drop(runtime.spawn(async move {
                tokio::time::sleep(Duration::from_secs_f64(wait)).await;
                flush_toasts();
            })),
            Err(_) => flush_toasts(), // nothing here can wait
        },
    }
}

/// Ducky's other processes (the plugin host, an agent's tool server) have no window: the
/// `os_notification` they send shows here (`show_forwarded`). True when `event` was one.
pub fn forwarded(event: &Value) -> bool {
    if event["type"] != "os_notification" {
        return false;
    }
    let field = |key: &str| if truthy(&event[key]) { pystr(&event[key]) } else { String::new() };
    let title = field("title");
    if !title.is_empty() {
        queue_toast(json!({"title": title, "text": field("text"), "kind": field("kind"), "id": field("id"), "level": field("level")}));
    }
    true
}

/// The window's word that the person clicked a notification; it is up by now. The page opens
/// what the notification named. `at`: a page that is still loading reads this among older
/// events, and must not open what was clicked long ago.
pub fn clicked(api: &Api, kind: &Value, id: &Value) {
    let (kind, id) = (kind.as_str().unwrap_or_default(), id.as_str().unwrap_or_default());
    if KINDS.contains(&kind) && !id.is_empty() {
        api.publish(vec![json!({"type": "open_target", "kind": kind, "id": id, "at": unix_now()})]);
    }
}

fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// Nobody used this PC's keyboard or mouse for a while, or there is no way to tell.
fn is_away(idle: Option<f64>) -> bool {
    idle.is_none_or(|idle| idle >= crate::bridge::island_host::AWAY_S)
}

/// [`is_away`] now. The tests can't tell: their answers would follow whoever uses this PC.
fn away() -> bool {
    is_away(if tested() { None } else { crate::bridge::island_host::idle_seconds() })
}

fn tested() -> bool {
    std::env::var_os("DUCKY_TESTS_ISOLATED_APPDATA").is_some()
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
    let text = Some(clip(&detail, 240)).filter(|t| !t.is_empty()).unwrap_or_else(|| status.clone());
    queue_toast(json!({"title": title, "text": text, "kind": kind, "id": target, "level": level}));
    let on_site = SITE_KINDS.contains(&kind.as_str());
    let item = json!({
        "title": title,
        "body": status,
        "level": level,
        "kind": if on_site { kind.as_str() } else { "" },
        "id": if on_site { target.as_str() } else { "" },
        "push": away(),
        "at": unix_now(),
    });
    queue_site(api, item);
    true
}

/// This PC only (`local_alert`): a notification here, never the account batch or a phone
/// push. For what must not travel through the site (a device asking to be approved).
pub fn local_alert(title: &str, said: &str) {
    let title = Some(clip(title, 80)).filter(|t| !t.is_empty()).unwrap_or_else(|| "UEFN Ducky".into());
    queue_toast(json!({"title": title, "text": clip(said, 240), "kind": "", "id": "", "level": "ask"}));
}

/// What a start has to say (the last run ended badly): this PC only, and shown although Ducky
/// is in front, where the person has just opened it.
pub fn start_alert(raw: Alert) {
    queue_toast(json!({"title": clip(&raw.status, 80), "text": clip(&raw.detail, 240), "kind": raw.kind, "id": raw.target_id, "level": raw.level, "always": true}));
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

/// Tests: forget the recent alerts and drop the batch and what waits to show.
pub fn reset() {
    *toasts() = Toasts::default();
    SHOWN.lock().unwrap_or_else(PoisonError::into_inner).clear();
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
            flush_toasts();
            send_site(api, true).await;
            Value::Null
        }
        // What the window was sent since the last ask, oldest first.
        "shown" => std::mem::take(&mut *SHOWN.lock().unwrap_or_else(PoisonError::into_inner)).into(),
        "clicked" => {
            clicked(api, &body["kind"], &body["id"]);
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

    fn toast(title: &str, text: &str, level: &str, kind: &str, id: &str) -> Value {
        json!({"title": title, "text": text, "kind": kind, "id": id, "level": level})
    }

    #[test]
    fn close_notifications_show_as_one_with_the_question_first() {
        let mut toasts = Toasts::default();
        let done = toast("Build island", "Finished.", "ok", "chat", "c1");
        assert_eq!(toasts.add(done.clone(), 100.0), Toast::Show(done), "the first shows at once");
        assert_eq!(toasts.add(toast("Daily check", "Workflow failed.", "error", "workflow", "w1"), 102.0), Toast::After(4.0));
        assert_eq!(toasts.add(toast("Artist", "Which map?", "ask", "chat", "c2"), 103.0), Toast::Kept, "one timer");
        let one = toasts.due(106.0).unwrap();
        assert_eq!((&one["title"], &one["text"]), (&json!("2 updates"), &json!("Artist: Which map? · Daily check: Workflow failed.")));
        assert_eq!((&one["kind"], &one["id"]), (&json!("chat"), &json!("c2")), "a click opens the question");
        assert_eq!(toasts.due(106.0), None, "shown once");
        // The gap starts again with the joined one.
        assert_eq!(toasts.add(toast("A", "b", "ok", "", ""), 107.0), Toast::After(5.0));
        assert_eq!(toasts.due(112.0).unwrap()["title"], "A", "a single one stays itself");
        let late = toast("B", "c", "ok", "", "");
        assert_eq!(toasts.add(late.clone(), 118.0), Toast::Show(late));
    }

    #[test]
    fn a_notification_of_another_process_is_taken_and_other_events_are_not() {
        assert!(forwarded(&json!({"type": "os_notification", "title": "Team copy", "text": "Ana asks you to release Rules.", "level": "ask"})));
        assert!(forwarded(&json!({"type": "os_notification"})), "one without a title shows nothing and goes no further");
        assert!(!forwarded(&json!({"type": "chats_changed", "title": "x"})));
    }

    #[test]
    fn the_phone_is_told_only_while_nobody_is_at_the_pc() {
        assert!(!is_away(Some(5.0)) && !is_away(Some(119.0)));
        assert!(is_away(Some(120.0)) && is_away(None), "no way to tell: the phone hears it");
    }

    #[test]
    fn a_joined_click_without_a_question_only_opens_ducky() {
        let one = merged(vec![toast("A", "Finished.", "ok", "chat", "c1"), toast("B", "Failed.", "error", "chat", "c2")]).unwrap();
        assert_eq!((&one["text"], &one["kind"], &one["id"]), (&json!("B: Failed. · A: Finished."), &json!(""), &json!("")));
        assert_eq!(one.get("always"), None);
        assert_eq!(merged(Vec::new()), None);
        // One that shows although Ducky is in front still does when it is joined with others.
        let mut start = toast("Ducky closed unexpectedly last time.", "A crash report was kept.", "info", "settings", "Support");
        start["always"] = true.into();
        assert_eq!(merged(vec![toast("A", "Finished.", "ok", "", ""), start]).unwrap()["always"], true);
    }

    #[test]
    fn a_sandbox_notice_opens_on_this_pc_and_is_never_sent_to_the_account() {
        assert!(KINDS.contains(&"sandbox") && !SITE_KINDS.contains(&"sandbox"));
        // The kind the notices send is the one a click may carry.
        assert!(include_str!("../sandbox/notices.rs").contains("kind: \"sandbox\".into()"));
    }

    #[tokio::test]
    async fn a_click_has_the_page_open_what_it_named() {
        let api = Api::new(Arc::new(crate::store::http::Repos::new(std::env::temp_dir().join("ducky-notify-click"))), HashMap::new());
        clicked(&api, &json!("chat"), &json!("c1"));
        clicked(&api, &json!("folder"), &json!("x"));
        clicked(&api, &json!("chat"), &json!(""));
        let page = api.push.poll(0, Duration::from_secs(5)).await;
        let opened: Vec<_> = page.events.iter().filter(|e| e["type"] == "open_target").collect();
        assert_eq!(opened.len(), 1, "{opened:?}");
        assert_eq!((&opened[0]["kind"], &opened[0]["id"]), (&json!("chat"), &json!("c1")));
        assert!(opened[0]["at"].as_u64().is_some_and(|at| at > 1_700_000_000), "{opened:?}");
    }

    #[test]
    fn clip_cuts_as_python_does() {
        assert_eq!(clip("  a \n b  ", 80), "a b");
        assert_eq!(clip("abcd efgh", 6), "abcd…");
        assert_eq!(clip("abcdef", 6), "abcdef");
    }
}
