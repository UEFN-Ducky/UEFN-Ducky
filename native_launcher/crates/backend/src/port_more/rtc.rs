//! Direct (tunnel-free) Remote View signaling (`frontend/remote_direct.py`): a viewer's
//! offer goes to the window's page as a `direct_rtc` event, the page answers through
//! `direct_rtc_answer`, and `direct_rtc_connect` waits for that answer. One round trip,
//! no trickle ICE.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};
use sha1::{Digest, Sha1};
use tokio::sync::watch;

use super::{text, Fields, Out};
use crate::api::site::app_version;
use crate::api::Api;
use crate::store::pyjson::{pystr, truthy};

const PROTOCOL_VERSION: i64 = 1;
const ANSWER_WAIT: Duration = Duration::from_secs(20);
const MAX_SDP_BYTES: usize = 64 * 1024;
/// A viewer whose mailbox reply got lost asks again with the same offer: it gets the
/// answer the page already made, for this long.
const RESUME_KEEP: Duration = Duration::from_secs(60);

/// Keyed `"<session>:<offer digest>"`; `current` maps a session to its newest offer.
#[derive(Default)]
struct Table {
    waiters: HashMap<String, watch::Sender<bool>>,
    answers: HashMap<String, Value>,
    done: HashMap<String, (Instant, Value)>,
    late: HashMap<String, Instant>,
    current: HashMap<String, String>,
}

static TABLE: LazyLock<Mutex<Table>> = LazyLock::new(Mutex::default);

fn table() -> MutexGuard<'static, Table> {
    TABLE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// `_clean_sdp`.
fn clean_sdp(desc: Option<&Value>) -> Option<Value> {
    let desc = desc?.as_object()?;
    let kind = desc.get("type").filter(|v| truthy(v)).map(pystr).unwrap_or_default().trim().to_lowercase();
    let sdp = desc.get("sdp")?.as_str()?;
    if !["offer", "answer"].contains(&kind.as_str()) || sdp.trim().is_empty() || sdp.len() > MAX_SDP_BYTES {
        return None;
    }
    Some(json!({"type": kind, "sdp": sdp}))
}

/// `_clean_ice`: at most 8 servers, each its urls and string credentials.
fn clean_ice(ice: Option<&Value>) -> Vec<Value> {
    let rows = ice.and_then(Value::as_array).map(|rows| &rows[..rows.len().min(8)]).unwrap_or_default();
    rows.iter()
        .filter_map(Value::as_object)
        .filter(|row| row.get("urls").is_some_and(truthy))
        .map(|row| {
            let mut item = Map::new();
            item.insert("urls".into(), row["urls"].clone());
            for key in ["username", "credential"] {
                if let Some(Value::String(value)) = row.get(key) {
                    item.insert(key.into(), json!(value));
                }
            }
            Value::Object(item)
        })
        .collect()
}

fn prune(table: &mut Table) {
    table.done.retain(|_, (at, _)| at.elapsed() <= RESUME_KEEP);
    table.late.retain(|_, at| at.elapsed() <= RESUME_KEEP);
    let Table { waiters, done, late, current, .. } = table;
    current.retain(|_, key| waiters.contains_key(key) || done.contains_key(key) || late.contains_key(key));
}

fn reply(answer: &Value) -> Value {
    if truthy(&answer["error"]) {
        return json!({"error": pystr(&answer["error"]), "version": app_version(), "protocol": PROTOCOL_VERSION});
    }
    let fingerprint = if truthy(&answer["fingerprint"]) { pystr(&answer["fingerprint"]) } else { String::new() };
    json!({"answer": answer["answer"], "fingerprint": fingerprint, "version": app_version(), "protocol": PROTOCOL_VERSION})
}

/// `int(raw.get("protocol") or 0)`; a value that is no number counts as none.
fn protocol(raw: &Fields) -> i64 {
    match raw.get("protocol") {
        Some(Value::Number(n)) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)).unwrap_or(0),
        Some(Value::String(s)) => s.trim().parse().unwrap_or(0),
        Some(Value::Bool(b)) => i64::from(*b),
        _ => 0,
    }
}

/// `rtc_connect`: [`dial`], counted by how it ended (`remote.connect`).
pub async fn connect(api: &Api, raw: &Fields) -> Value {
    let out = dial(api, raw).await;
    crate::api::usage_events::remote_connect(api, &out).await;
    out
}

/// Hand the offer to the page and wait for its answer. Never fails: the answer always
/// carries a reason the phone can show.
async fn dial(api: &Api, raw: &Fields) -> Value {
    let session = raw.get("session").filter(|v| truthy(v)).map(pystr).unwrap_or_default().trim().to_string();
    let offer = clean_sdp(raw.get("offer"));
    if session.is_empty() || session.chars().count() > 64 || !session.chars().all(char::is_alphanumeric) {
        return json!({"error": "invalid session"});
    }
    let Some(offer) = offer.filter(|o| o["type"] == "offer") else { return json!({"error": "invalid offer"}) };
    if protocol(raw) != PROTOCOL_VERSION {
        return json!({"error": "protocol mismatch", "protocol": PROTOCOL_VERSION, "version": app_version()});
    }
    // Only the very same offer resent is a retry; a new offer for that session is a new dial.
    let digest: String = Sha1::digest(pystr(&offer["sdp"]).as_bytes()).iter().map(|b| format!("{b:02x}")).collect();
    let key = format!("{session}:{}", &digest[..16]);
    let (mut ready, owner) = {
        let mut t = table();
        prune(&mut t);
        if let Some((_, kept)) = t.done.get(&key).filter(|(_, kept)| !truthy(&kept["error"])) {
            return reply(kept);
        }
        match t.waiters.get(&key) {
            Some(waiter) => (waiter.subscribe(), false),
            None => {
                let (tell, ready) = watch::channel(false);
                t.waiters.insert(key.clone(), tell);
                t.current.insert(session.clone(), key.clone());
                t.answers.remove(&key);
                t.done.remove(&key);
                t.late.remove(&key);
                (ready, true)
            }
        }
    };
    if owner {
        let ts = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or_default();
        api.publish(vec![json!({"type": "direct_rtc", "session": session, "offer": offer, "ice": clean_ice(raw.get("ice")), "ts": ts})]);
    }
    let ok = tokio::time::timeout(ANSWER_WAIT, ready.wait_for(|answered| *answered)).await.is_ok_and(|r| r.is_ok());
    let answer = {
        let mut t = table();
        if owner {
            t.waiters.remove(&key);
            let answer = t.answers.remove(&key);
            match &answer {
                Some(answer) => drop(t.done.insert(key.clone(), (Instant::now(), answer.clone()))),
                None => drop(t.late.insert(key.clone(), Instant::now())),
            }
            answer
        } else {
            t.done.get(&key).map(|(_, kept)| kept.clone()).or_else(|| t.answers.get(&key).cloned())
        }
    };
    match answer.filter(|_| ok) {
        Some(answer) => reply(&answer),
        None => json!({"error": "desktop did not answer in time", "version": app_version(), "protocol": PROTOCOL_VERSION}),
    }
}

/// `resolve_answer`: the page's answer for the session's newest offer.
pub fn resolve(session: &str, answer: Option<&Value>, error: &str, fingerprint: &str) -> bool {
    let sid = session.trim();
    if sid.is_empty() {
        return false;
    }
    let clean = clean_sdp(answer);
    let mut error = error.to_string();
    if error.is_empty() && clean.as_ref().is_none_or(|c| c["type"] != "answer") {
        error = "invalid answer".into();
    }
    let row = json!({"answer": clean, "error": error, "fingerprint": fingerprint});
    let mut t = table();
    let key = t.current.get(sid).cloned().unwrap_or_default();
    let Some(tell) = t.waiters.get(&key).cloned() else {
        if t.late.contains_key(&key) && error.is_empty() {
            // Too late for that mailbox reply, in time for the viewer's retry.
            t.late.remove(&key);
            t.done.insert(key, (Instant::now(), row));
            return true;
        }
        return false;
    };
    t.answers.insert(key, row);
    tell.send_replace(true);
    true
}

pub(super) async fn direct_rtc_answer(_api: Arc<Api>, args: Fields) -> Out {
    let answer = args.get("answer").filter(|v| !v.is_null());
    Ok(json!(resolve(&text(&args, "session"), answer, &text(&args, "error"), &text(&args, "fingerprint"))))
}

/// Loopback signaling for local end-to-end runs (the path the site mailbox uses).
pub(super) async fn direct_rtc_connect(api: Arc<Api>, args: Fields) -> Out {
    let raw = args.get("args").and_then(Value::as_object).cloned().unwrap_or_default();
    Ok(connect(&api, &raw).await)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sdp(kind: &str) -> Value {
        json!({"type": kind, "sdp": "v=0"})
    }

    #[test]
    fn bad_offers_and_answers_are_refused() {
        assert_eq!(clean_sdp(Some(&json!({"type": "OFFER ", "sdp": "x"}))), Some(json!({"type": "offer", "sdp": "x"})));
        assert_eq!(clean_sdp(Some(&json!({"type": "pranswer", "sdp": "x"}))), None);
        assert_eq!(clean_sdp(Some(&json!({"type": "offer", "sdp": "  "}))), None);
        assert_eq!(clean_ice(Some(&json!([{"urls": "stun:a", "username": 1}, {"urls": ""}, 3]))), vec![json!({"urls": "stun:a"})]);
        assert!(!resolve("", Some(&sdp("answer")), "", ""));
        assert!(!resolve("nobodywaits", Some(&sdp("answer")), "", ""));
    }

    #[tokio::test]
    async fn the_pages_answer_wakes_the_wait_and_a_resent_offer_gets_it_again() {
        let dir = std::env::temp_dir();
        let api = crate::api::Api::new(Arc::new(crate::store::http::Repos::new(dir)), HashMap::new());
        let raw = json!({"session": "abc1", "offer": sdp("offer"), "protocol": 1}).as_object().cloned().unwrap();
        let waiting = tokio::spawn({
            let (api, raw) = (Arc::clone(&api), raw.clone());
            async move { connect(&api, &raw).await }
        });
        while !table().current.contains_key("abc1") {
            tokio::task::yield_now().await;
        }
        assert!(resolve("abc1", Some(&sdp("answer")), "", "fp"));
        let got = waiting.await.unwrap();
        assert_eq!((got["answer"].clone(), got["fingerprint"].clone()), (sdp("answer"), json!("fp")));
        assert_eq!(connect(&api, &raw).await["answer"], sdp("answer"));
        let mut old = raw.clone();
        old.insert("protocol".into(), json!(0));
        assert_eq!(connect(&api, &old).await["error"], "protocol mismatch");
    }
}
