//! This PC's presence on the account's site, and its alerts there
//! (`frontend/duckyos_account.py`: `send_presence_heartbeat`, `publish_device_presence`,
//! `_presence_*`, `_note_live_seconds`, `start_presence_heartbeat`,
//! `stop_presence_heartbeat`, `send_account_alerts`; `remote_link/presence.py`; the
//! phone's link report from `remote_direct.note_report`).
//!
//! The site counts a PC online for `liveSeconds` after its last report; the beat runs at
//! under a third of that, so two beats can fail in a row and the PC still shows online. A
//! failed beat retries after a short pause. The beat is one task of its own: agent work,
//! UEFN calls and the mailbox never delay it.
//!
//! ponytail: Python's start also starts `ducky_sync` (chats from the account's other
//! PCs), and the link report also feeds `usage_stats.remote_link`; both come with those
//! modules in Rust.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};
use tokio::sync::Notify;
use tokio::task::JoinHandle;

use crate::api::settings;
use crate::api::site::{self, collect, Call, Collect};
use crate::api::Api;
use crate::store::account;
use crate::store::pyjson::{pystr, truthy};

pub const MISSED_BEATS_OFFLINE: f64 = 3.0;
/// A site that doesn't say how long it counts a PC online.
pub const DEFAULT_LIVE_S: f64 = 300.0;
pub const MIN_INTERVAL_S: f64 = 5.0;
pub const MAX_INTERVAL_S: f64 = 100.0;
pub const RETRY_S: [f64; 3] = [2.0, 5.0, 10.0];
const PRESENCE_PATH: &str = "/api/v1/plugins/uefn-ducky-store/collect/presence";
/// The parts of the phone's report the beat shows.
const LINK_KEYS: [&str; 5] = ["state", "reason", "connect_ms", "candidate", "attempt"];
const SITE_WAIT: Duration = Duration::from_secs(12);

/// Seconds between beats: under a third of the online window.
pub fn beat_interval(live_s: Option<f64>) -> f64 {
    let window = live_s.filter(|s| *s > 0.0).unwrap_or(DEFAULT_LIVE_S);
    (window / MISSED_BEATS_OFFLINE * 0.9).clamp(MIN_INTERVAL_S, MAX_INTERVAL_S)
}

/// A viewer says "not available" only after 3 missed beats.
pub fn is_online(last_seen: f64, now: f64, interval_s: f64) -> bool {
    last_seen > 0.0 && now - last_seen <= interval_s * MISSED_BEATS_OFFLINE
}

/// The pause after `failures` failed beats in a row: short, never past the interval.
pub fn retry_delay(failures: u32, interval_s: f64) -> f64 {
    if failures == 0 {
        return interval_s;
    }
    interval_s.min(RETRY_S[(failures as usize).min(RETRY_S.len()) - 1])
}

#[derive(Default)]
struct State {
    /// What each of the site's plugins said still counts as online ("store", "device").
    live_s: HashMap<&'static str, f64>,
    /// The last report the site took, and when.
    last: Option<(Value, Instant)>,
    /// The phone's last link report.
    report: Map<String, Value>,
    /// The newest listener status was online (the bridge's status fetch says so).
    listener_online: bool,
    beat: Option<JoinHandle<()>>,
}

static STATE: LazyLock<Mutex<State>> = LazyLock::new(Default::default);
/// Ends the wait for the next beat early (something the beat reports changed).
static WAKE: LazyLock<Notify> = LazyLock::new(Notify::new);

fn state() -> MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(PoisonError::into_inner)
}

fn now_s() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

/// `str(value or "")`.
fn text(value: &Value) -> String {
    if truthy(value) {
        pystr(value)
    } else {
        String::new()
    }
}

/// The login row, `{}` signed out.
pub(super) async fn login(api: &Api) -> Value {
    let Ok(store) = api.repos.store().await else { return json!({}) };
    account::login(store).await.ok().filter(Value::is_object).unwrap_or_else(|| json!({}))
}

pub(super) fn signed_in(login: &Value) -> bool {
    truthy(&login["device_key"]) || truthy(&login["session_value"])
}

pub(super) async fn remote_access(api: &Api) -> bool {
    settings::load(api).await.is_ok_and(|s| truthy(s.get("remote_access")))
}

/// The open island's folder name (at most 120 characters).
async fn project_label(api: &Api) -> String {
    let Ok(loaded) = settings::load(api).await else { return String::new() };
    let root = text(loaded.get("uefn_project_root")).trim().replace('\\', "/");
    root.trim_end_matches('/').rsplit('/').next().unwrap_or_default().chars().take(120).collect()
}

/// The bridge's listener status fetch tells the beat whether the listener answered.
pub fn note_listener_online(online: bool) {
    state().listener_online = online;
}

/// UEFN runs and the newest listener status is online. Never asks the listener: a
/// health request on every beat kept an idle UEFN busy.
async fn uefn_online() -> bool {
    crate::bridge::island_host::uefn_running().await && state().listener_online
}

/// `remote_direct.note_report`: the phone's last connect report, for the beat. Health
/// reports (quality, input lag) don't replace the link state it shows.
pub fn note_report(payload: &Value) {
    let Some(payload) = payload.as_object() else { return };
    let mut keep: Map<String, Value> = LINK_KEYS.iter().filter_map(|key| payload.get(*key).map(|v| (key.to_string(), v.clone()))).collect();
    if keep.is_empty() {
        return;
    }
    keep.insert("at".into(), json!(now_s()));
    state().report = keep;
}

/// `_note_live_seconds`: how long the site counts this PC online after a report; an
/// older plugin doesn't say.
fn note_live(which: &'static str, answer: Option<&Value>) {
    let source = answer.map(|a| match a.get("payload") {
        Some(payload @ Value::Object(_)) => payload,
        _ => a,
    });
    let live = source.and_then(|s| s.get("liveSeconds")).filter(|v| v.is_number()).and_then(Value::as_f64).filter(|v| *v > 0.0);
    let mut state = state();
    match live {
        Some(live) => state.live_s.insert(which, live),
        None => state.live_s.remove(which),
    };
}

/// The shorter window the site's two plugins gave, or none when one doesn't say.
fn live_s() -> Option<f64> {
    let state = state();
    Some(state.live_s.get("store")?.min(*state.live_s.get("device")?))
}

/// One report of this PC to the account's Store hub: whether the site took it (false
/// signed out). `only_if_changed` skips it while the report is the same as the last one
/// and that one is newer than half a beat (an early poke; every beat reports).
pub async fn send_heartbeat(api: &Api, only_if_changed: bool) -> bool {
    let login = login(api).await;
    if !signed_in(&login) {
        return false;
    }
    let remote = remote_access(api).await;
    // Read before the awaits below: the state's lock is never held across one.
    let report = state().report.clone();
    let label = if remote { project_label(api).await } else { String::new() };
    let online = uefn_online().await;
    // The island's name only while remote access is on; never the usage install id
    // (it would tie the usage stats to the account).
    let body = json!({
        "source": "desktop",
        "email": text(&login["email"]).trim(),
        "projectLabel": label,
        "uefnOnline": online,
        "appVersion": site::app_version(),
        "direct": true,
        "directProtocol": 1,
        "remoteDirect": report,
    });
    let mut print: Map<String, Value> = ["email", "projectLabel", "uefnOnline", "appVersion", "remoteDirect"].iter().map(|k| (k.to_string(), body[*k].clone())).collect();
    print.insert("remoteAccess".into(), remote.into());
    let print = Value::Object(print);
    let quiet = beat_interval(live_s()) / 2.0;
    if only_if_changed && state().last.as_ref().is_some_and(|(last, at)| *last == print && at.elapsed().as_secs_f64() < quiet) {
        return true;
    }
    let call = Call { method: "POST", path: PRESENCE_PATH, body: Some(&body), allow_anonymous: false, anonymous: false, timeout: SITE_WAIT };
    let Ok(answer) = site::request(api, call).await else { return false };
    let ok = (200..300).contains(&answer.status);
    let parsed = answer.parsed.map(Value::Object);
    note_live("store", parsed.as_ref().filter(|_| ok));
    publish_device_presence(api, None).await;
    if ok {
        state().last = Some((print, Instant::now()));
    }
    ok
}

/// The site's badge for this PC: Live only while remote access is on; `Some(false)`
/// clears its last seen.
pub async fn publish_device_presence(api: &Api, live: Option<bool>) {
    let login = login(api).await;
    let key_id = text(&login["device_key_id"]).trim().to_string();
    if key_id.is_empty() {
        return;
    }
    let live = match live {
        Some(live) => live,
        None => remote_access(api).await,
    };
    let mut body = json!({"keyId": key_id});
    if !live {
        body["live"] = false.into();
    }
    let call = Collect { plugin: "uefn-ducky", event: "desktop-device-heartbeat", unavailable_code: "auth_unavailable", error_code: "device_heartbeat_failed", allow_anonymous: false, timeout: SITE_WAIT, retries: 0 };
    let answer = collect(api, call, &body).await.ok().map(Value::Object);
    note_live("device", answer.as_ref());
}

/// Boxed with a named `Send`: the beat signs in again (`account::save_login`), which starts
/// the beat, and rustc can't prove `Send` through that cycle of opaque futures.
fn beat_loop(api: Arc<Api>) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
    Box::pin(beat_forever(api))
}

async fn beat_forever(api: Arc<Api>) {
    let mut failures = 0;
    loop {
        let ok = send_heartbeat(&api, true).await;
        let interval = beat_interval(live_s());
        let wait = if ok {
            failures = 0;
            interval
        } else {
            failures += 1;
            retry_delay(failures, interval)
        };
        let _ = tokio::time::timeout(Duration::from_secs_f64(wait), WAKE.notified()).await;
    }
}

/// While signed in: the beat and the mailbox ([`super::mailbox`]). Nothing when they run.
pub async fn start(api: &Arc<Api>) {
    if !signed_in(&login(api).await) {
        return;
    }
    {
        let mut state = state();
        if state.beat.as_ref().is_some_and(|beat| !beat.is_finished()) {
            return;
        }
        state.last = None;
        state.beat = Some(tokio::spawn(beat_loop(Arc::clone(api))));
    }
    super::mailbox::start(api);
}

/// Signed out or unpaired: the beat and the mailbox stop at once, a beat or a wait in
/// flight included.
pub fn stop() {
    if let Some(beat) = state().beat.take() {
        beat.abort();
    }
    super::mailbox::stop();
}

/// Beat now (what the beat reports changed).
pub fn poke() {
    WAKE.notify_one();
}

pub fn running() -> bool {
    state().beat.as_ref().is_some_and(|beat| !beat.is_finished())
}

/// One batch of alerts for the account: the profile's bell lists them and the site
/// pushes the phone for the ones marked `push`. False signed out, or when the site did
/// not take it. Each item: `title`, `body` (a status line, never reply text: pushes go
/// through Google's FCM), `level`, `kind` ("chat" | "workflow") and `id`, `push`, `at`.
pub async fn send_account_alerts(api: &Api, items: &[Value]) -> bool {
    let items: Vec<Value> = items.iter().filter(|item| item.is_object()).take(20).cloned().collect();
    if items.is_empty() {
        return true;
    }
    let login = login(api).await;
    if account::key_of(&login).is_empty() {
        return false;
    }
    let notify = |event: &'static str| Collect { plugin: "uefn-ducky", event, unavailable_code: "push_unavailable", error_code: "push_error", allow_anonymous: false, timeout: SITE_WAIT, retries: 0 };
    match collect(api, notify("desktop-notify"), &json!({"items": items, "keyId": text(&login["device_key_id"])})).await {
        Ok(_) => return true,
        Err(refused) if refused.code != "push_unavailable" => return false,
        Err(_) => {}
    }
    // A site from before desktop-notify keeps only its phone push: one, for the batch.
    let pushed: Vec<&Value> = items.iter().filter(|item| truthy(&item["push"])).collect();
    let Some(one) = pushed.last() else { return false };
    let cut = |value: &Value, or: &str, most: usize| -> String {
        let said = text(value);
        (if said.is_empty() { or.to_string() } else { said }).chars().take(most).collect()
    };
    let mut legacy = json!({"title": cut(&one["title"], "UEFN Ducky", 80), "body": cut(&one["body"], "", 160)});
    if pushed.len() > 1 {
        legacy = json!({"title": "UEFN Ducky", "body": format!("{} updates on your PC.", pushed.len())});
    } else if (one["kind"] == "chat" || one["kind"] == "workflow") && truthy(&one["id"]) {
        legacy["kind"] = one["kind"].clone();
        legacy["id"] = pystr(&one["id"]).chars().take(80).collect::<String>().into();
    }
    collect(api, notify("desktop-agent-done"), &legacy).await.is_ok()
}

/// Tests: forget what the site said and the phone reported, and stop.
pub fn reset() {
    stop();
    *state() = State::default();
}

/// Parity probe (`POST /__rs/presence/{what}`).
pub async fn probe(api: &Arc<Api>, what: &str, body: &Value) -> Value {
    match what {
        "beat" => json!(send_heartbeat(api, truthy(&body["only_if_changed"])).await),
        "device" => {
            publish_device_presence(api, body["live"].as_bool()).await;
            Value::Null
        }
        "alerts" => json!(send_account_alerts(api, body["items"].as_array().map(Vec::as_slice).unwrap_or_default()).await),
        "note_report" => {
            note_report(&body["report"]);
            Value::Null
        }
        "listener_online" => {
            note_listener_online(truthy(&body["online"]));
            Value::Null
        }
        "state" => {
            let state = state();
            json!({"live_s": live_s_of(&state), "report": state.report, "running": state.beat.as_ref().is_some_and(|b| !b.is_finished())})
        }
        "interval" => json!(beat_interval(live_s())),
        "start" => {
            start(api).await;
            json!(running())
        }
        "stop" => {
            stop();
            Value::Null
        }
        "reset" => {
            reset();
            Value::Null
        }
        _ => json!({"error": format!("unknown probe {what}")}),
    }
}

fn live_s_of(state: &State) -> Value {
    state.live_s.iter().map(|(k, v)| (k.to_string(), json!(v))).collect::<Map<_, _>>().into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_beat_runs_under_a_third_of_the_window() {
        assert_eq!(beat_interval(None), 90.0);
        assert_eq!(beat_interval(Some(0.0)), 90.0);
        assert!((beat_interval(Some(330.0)) - 99.0).abs() < 1e-9);
        assert_eq!(beat_interval(Some(3600.0)), MAX_INTERVAL_S);
        assert_eq!(beat_interval(Some(6.0)), MIN_INTERVAL_S);
        assert!(is_online(100.0, 100.0 + 270.0, 90.0) && !is_online(100.0, 371.0, 90.0) && !is_online(0.0, 1.0, 90.0));
    }

    #[test]
    fn a_failed_beat_retries_soon() {
        assert_eq!([0, 1, 2, 3, 9].map(|n| retry_delay(n, 90.0)), [90.0, 2.0, 5.0, 10.0, 10.0]);
        assert_eq!(retry_delay(3, 6.0), 6.0);
    }

    #[test]
    fn the_site_says_how_long_a_pc_stays_online() {
        reset();
        note_live("store", Some(&json!({"payload": {"liveSeconds": 330}})));
        assert_eq!(live_s(), None); // the device plugin has not said yet
        note_live("device", Some(&json!({"liveSeconds": 300.0})));
        assert_eq!(live_s(), Some(300.0));
        for not_said in [json!({"liveSeconds": true}), json!({"liveSeconds": -1}), json!({"payload": 5})] {
            note_live("device", Some(&not_said));
            assert_eq!(live_s(), None, "{not_said}");
        }
        note_report(&json!({"quality": 3}));
        assert!(state().report.is_empty());
        note_report(&json!({"state": "connected", "quality": 3}));
        assert_eq!(state().report["state"], "connected");
        assert!(state().report.get("quality").is_none());
    }
}
