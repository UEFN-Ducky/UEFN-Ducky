//! Ducky notices UEFN by itself (`frontend/ui_web/lag/uefn_watch.py`, with
//! `backend/bridge/revive.py`'s `AutoRevive`): it opened, it closed, its listener came up or
//! went away. The process list opens no connection; with UEFN open the listener status is
//! fetched every [`OFFLINE_EVERY_S`] until it answers and every [`ONLINE_EVERY_S`] after, and a
//! listener that stays offline beside a running UEFN MCP is restarted.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

use crate::api::Api;
use crate::bridge::{island_host, revive, status};
use crate::mcp::nested::EPIC_MCP_DEFAULT_URL;
use crate::store::pyjson::truthy;

fn online(status: &Value) -> bool {
    status.get("online").is_some_and(truthy)
}

pub const TICK_S: f64 = 5.0;
/// UEFN is open and not linked yet: the island is loading or Python is off.
pub const OFFLINE_EVERY_S: f64 = 10.0;
/// Linked: often enough to see an island switch take the listener away.
pub const ONLINE_EVERY_S: f64 = 30.0;
/// `AUTO_REVIVE_GRACE_SEC`: a normal start gets this long before the watch steps in.
pub const REVIVE_GRACE_S: f64 = 60.0;
/// `AUTO_REVIVE_RETRY_AFTER_SEC`: after a failed restart, the next tries come this long after.
pub const REVIVE_RETRY_AFTER_S: [f64; 2] = [120.0, 300.0];

/// `UefnWatch`: one round at a time.
#[derive(Default)]
pub struct Watch {
    /// None: no round yet.
    was_running: Option<bool>,
    next: f64,
}

impl Watch {
    /// One round: whether it asks for a fresh status, and the status the restart rule
    /// sees (None: it sees nothing this round). `status` is the last one fetched.
    pub fn tick(&mut self, running: bool, status: &Value, now: f64) -> (bool, Option<Value>) {
        if !running {
            // Once, so the header says Offline; UEFN gone: its next start gets new tries.
            let asked = self.was_running != Some(false);
            self.was_running = Some(false);
            return (asked, asked.then(|| json!({})));
        }
        if self.was_running != Some(true) {
            self.was_running = Some(true);
            self.next = now;
        }
        let status = if status.is_object() { status.clone() } else { json!({}) };
        let asked = now >= self.next;
        if asked {
            self.next = now + if online(&status) { ONLINE_EVERY_S } else { OFFLINE_EVERY_S };
        }
        (asked, Some(status))
    }
}

/// `AutoRevive`: at most `1 + REVIVE_RETRY_AFTER_S.len()` restarts per offline spell. A spell
/// ends when the listener answers or UEFN MCP goes away.
pub struct Revive {
    grace: f64,
    /// None: online (a spell may start at t = 0, so 0.0 can't mean that).
    offline_since: Option<f64>,
    tries: usize,
    next_try: f64,
    running: bool,
}

impl Revive {
    pub fn new(grace: f64) -> Revive {
        Revive { grace, offline_since: None, tries: 0, next_try: 0.0, running: false }
    }

    /// True when a restart is due now; the caller runs it, then calls [`Revive::done`].
    pub fn observe(&mut self, status: &Value, t: f64) -> bool {
        let down = !online(status) && status.get("epic_mcp_online").is_some_and(truthy);
        if !down {
            (self.offline_since, self.tries, self.next_try) = (None, 0, 0.0);
            return false;
        }
        if self.offline_since.is_none() {
            self.offline_since = Some(t);
            self.next_try = t + self.grace;
        }
        if self.running || self.tries > REVIVE_RETRY_AFTER_S.len() || t < self.next_try {
            return false;
        }
        self.next_try = REVIVE_RETRY_AFTER_S.get(self.tries).map_or(f64::INFINITY, |after| t + after);
        self.tries += 1;
        self.running = true;
        true
    }

    pub fn done(&mut self) {
        self.running = false;
    }
}

static STARTED: AtomicBool = AtomicBool::new(false);

/// Start the watch once per process. True when this call started it.
pub fn start(api: Arc<Api>) -> bool {
    if STARTED.swap(true, Ordering::SeqCst) {
        return false;
    }
    let born = Instant::now();
    tokio::spawn(async move {
        let mut watch = Watch::default();
        let auto = Arc::new(Mutex::new(Revive::new(REVIVE_GRACE_S)));
        loop {
            let running = island_host::uefn_running().await;
            let last = status::last_status().unwrap_or_else(|| json!({}));
            let (asked, seen) = watch.tick(running, &last, born.elapsed().as_secs_f64());
            if asked {
                status::refresh(Arc::clone(&api), EPIC_MCP_DEFAULT_URL);
            }
            let wall = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64());
            let due = seen.is_some_and(|seen| auto.lock().unwrap_or_else(PoisonError::into_inner).observe(&seen, wall));
            if due {
                let (api, auto) = (Arc::clone(&api), Arc::clone(&auto));
                tokio::spawn(async move {
                    let result = revive::revive(EPIC_MCP_DEFAULT_URL, false, revive::BOOT_WAIT).await;
                    // UEFN closed between the status and the try: status, not an error.
                    if result["ok"] != true && result["action"] != "uefn_offline" {
                        let message = format!("Auto restart: {}", result["message"].as_str().unwrap_or_default());
                        crate::api::reports::record_error(&api, &revive::error_source("listener_revive", &result), &message).await;
                    }
                    auto.lock().unwrap_or_else(PoisonError::into_inner).done();
                });
            }
            tokio::time::sleep(Duration::from_secs_f64(TICK_S)).await;
        }
    });
    true
}

/// Parity probe (`POST /__rs/uefn_watch/rounds`): `{rounds: [{running, status, now}]}`, each
/// round's `{asked, observed, revive}`; a due restart counts as done at once.
pub fn probe(what: &str, body: &Value) -> Value {
    if what != "rounds" {
        return json!({"error": format!("unknown probe {what}")});
    }
    let (mut watch, mut auto) = (Watch::default(), Revive::new(REVIVE_GRACE_S));
    let rounds = body["rounds"].as_array().cloned().unwrap_or_default();
    let out: Vec<Value> = rounds
        .iter()
        .map(|round| {
            let now = round["now"].as_f64().unwrap_or_default();
            let (asked, seen) = watch.tick(round["running"] == true, &round["status"], now);
            let revive = seen.as_ref().is_some_and(|seen| auto.observe(seen, now));
            if revive {
                auto.done();
            }
            json!({"asked": asked, "observed": seen, "revive": revive})
        })
        .collect();
    json!(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_closed_uefn_is_asked_about_once_and_an_open_one_on_its_clock() {
        let mut w = Watch::default();
        assert_eq!(w.tick(false, &json!({}), 0.0), (true, Some(json!({}))));
        assert_eq!(w.tick(false, &json!({}), 5.0), (false, None));
        assert!(w.tick(true, &json!({}), 10.0).0);
        assert!(!w.tick(true, &json!({}), 15.0).0);
        assert!(w.tick(true, &json!({"online": true}), 20.0).0);
        assert!(!w.tick(true, &json!({"online": true}), 45.0).0);
        assert!(w.tick(true, &json!({}), 50.0).0);
    }

    #[test]
    fn restarts_wait_the_grace_then_the_retry_gaps_then_stop() {
        let mut r = Revive::new(60.0);
        let down = json!({"online": false, "epic_mcp_online": true});
        assert!(!r.observe(&down, 0.0));
        assert!(r.observe(&down, 60.0));
        assert!(!r.observe(&down, 61.0)); // still running
        r.done();
        assert!(!r.observe(&down, 179.0));
        assert!(r.observe(&down, 180.0));
        r.done();
        assert!(r.observe(&down, 480.0));
        r.done();
        assert!(!r.observe(&down, 1e9));
        assert!(!r.observe(&json!({"online": true}), 1e9 + 1.0)); // the spell ends
        assert!(!r.observe(&down, 1e9 + 2.0));
        assert!(r.observe(&down, 1e9 + 62.0));
    }
}
