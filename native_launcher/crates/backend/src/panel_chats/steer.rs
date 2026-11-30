//! A message the person sends into a running turn ("Send now"), as `steer.py`: it waits
//! here until the agent's next Ducky tool call takes it (`take`) and confirms it attached it
//! (`ack`); a lease nobody confirms within [`LEASE_S`] goes back in the queue.
//!
//! Rust turns run in this process, so `steer.py`'s agent-host forwarding (`_forwarded`,
//! `delivered`, `host_turn_ended`) has nothing to forward to here. `ack` answers the
//! `user_steered` events; the turn publishes them (Hand-off: the runner, with `bind_run`'s push).

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

use serde_json::{json, Value};

pub const LEASE_S: f64 = 12.0; // just above the 10 s steer_take timeout
pub const KEEP_DELIVERED: usize = 64; // ponytail: ids are unique per prompt; a bounded tail is plenty

struct Item {
    id: String,
    text: String,
    /// The lease id, '' while queued.
    lease: String,
    at: f64,
}

/// Every chat's held messages and the steer ids its turns took in.
#[derive(Default)]
pub struct Inbox {
    boxes: HashMap<String, Vec<Item>>,
    delivered: HashMap<String, Vec<String>>,
}

pub static STEER: LazyLock<Mutex<Inbox>> = LazyLock::new(Mutex::default);

/// Return unconfirmed leases to the queue.
fn expire(items: &mut [Item], now: f64) {
    for m in items.iter_mut().filter(|m| !m.lease.is_empty() && now - m.at >= LEASE_S) {
        m.lease.clear();
    }
}

impl Inbox {
    fn mark_delivered(&mut self, conv: &str, steer_id: &str) {
        if steer_id.is_empty() {
            return;
        }
        let ids = self.delivered.entry(conv.to_string()).or_default();
        if !ids.iter().any(|id| id == steer_id) {
            ids.push(steer_id.to_string());
            let extra = ids.len().saturating_sub(KEEP_DELIVERED);
            ids.drain(..extra);
        }
    }

    /// Whether a turn took this queued message in (it shows there; never send it again).
    pub fn was_delivered(&self, conv: &str, steer_id: &str) -> bool {
        self.delivered.get(conv.trim()).is_some_and(|ids| ids.iter().any(|id| id == steer_id.trim()))
    }

    /// Hold `text` for the chat's running turn. False when no turn runs (send it normally);
    /// an empty text takes it back out of the queue, leased copies too.
    pub fn post(&mut self, conv: &str, steer_id: &str, text: &str, running: bool, now: f64) -> bool {
        let (cid, sid, body) = (conv.trim(), steer_id.trim(), text.trim());
        if body.is_empty() {
            if let Some(items) = self.boxes.get_mut(cid) {
                items.retain(|m| m.id != sid);
            }
            return false;
        }
        if cid.is_empty() || sid.is_empty() || !running {
            return false;
        }
        self.hold(cid, sid, body, now);
        true
    }

    /// Queue the message in this process's inbox.
    pub fn hold(&mut self, conv: &str, steer_id: &str, text: &str, now: f64) {
        let items = self.boxes.entry(conv.to_string()).or_default();
        expire(items, now);
        if !items.iter().any(|m| m.id == steer_id) {
            items.push(Item { id: steer_id.into(), text: text.trim().into(), lease: String::new(), at: 0.0 });
        }
    }

    /// Whether the person wrote something no tool call holds yet.
    pub fn has_queued(&mut self, conv: &str, now: f64) -> bool {
        let Some(items) = self.boxes.get_mut(conv) else { return false };
        expire(items, now);
        items.iter().any(|m| m.lease.is_empty())
    }

    /// Lease the chat's held messages, oldest first: `{lease_id, texts, steer_ids}`. Nothing
    /// while an earlier lease is still open, so a message never rides on two tool results.
    pub fn take(&mut self, conv: &str, now: f64, lease_id: String) -> Value {
        let mut lease = json!({"lease_id": "", "texts": [], "steer_ids": []});
        let Some(items) = self.boxes.get_mut(conv.trim()) else { return lease };
        expire(items, now);
        if items.is_empty() || items.iter().any(|m| !m.lease.is_empty()) {
            return lease;
        }
        for m in items.iter_mut() {
            (m.lease, m.at) = (lease_id.clone(), now);
        }
        lease["texts"] = items.iter().map(|m| json!(m.text)).collect();
        lease["steer_ids"] = items.iter().map(|m| json!(m.id)).collect();
        lease["lease_id"] = json!(lease_id);
        lease
    }

    /// The tool call attached the leased messages: drop them. Answers one `user_steered`
    /// event per message, for the turn to publish.
    pub fn ack(&mut self, conv: &str, lease_id: &str) -> Vec<Value> {
        let (cid, lid) = (conv.trim(), lease_id.trim());
        if lid.is_empty() {
            return Vec::new();
        }
        let Some(items) = self.boxes.get_mut(cid) else { return Vec::new() };
        let (done, kept): (Vec<Item>, Vec<Item>) = std::mem::take(items).into_iter().partition(|m| m.lease == lid);
        *items = kept;
        for m in &done {
            self.mark_delivered(cid, &m.id);
        }
        done.into_iter().map(|m| json!({"type": "user_steered", "conv_id": cid, "steer_id": m.id, "text": m.text})).collect()
    }

    pub fn end_run(&mut self, conv: &str) {
        self.boxes.remove(conv);
    }
}

/// The parity probe: `steps` (`{op, conv, sid, text, running, at, lease_id}`) on a fresh
/// inbox, one answer each.
pub fn replay(steps: &Value) -> Vec<Value> {
    let mut inbox = Inbox::default();
    let s = |step: &Value, name: &str| step[name].as_str().unwrap_or_default().to_string();
    steps
        .as_array()
        .into_iter()
        .flatten()
        .map(|step| {
            let (conv, at) = (s(step, "conv"), step["at"].as_f64().unwrap_or(0.0));
            match step["op"].as_str().unwrap_or_default() {
                "post" => json!(inbox.post(&conv, &s(step, "sid"), &s(step, "text"), step["running"].as_bool().unwrap_or(false), at)),
                "has_queued" => json!(inbox.has_queued(&conv, at)),
                "take" => inbox.take(&conv, at, s(step, "lease_id")),
                "ack" => json!(inbox.ack(&conv, &s(step, "lease_id"))),
                "was_delivered" => json!(inbox.was_delivered(&conv, &s(step, "sid"))),
                "end_run" => {
                    inbox.end_run(&conv);
                    Value::Null
                }
                other => json!(format!("unknown op {other}")),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_lease_nobody_confirms_goes_back_in_the_queue() {
        let mut inbox = Inbox::default();
        assert!(!inbox.post("c", "s1", "hi", false, 0.0));
        assert!(inbox.post("c", "s1", " hi ", true, 0.0));
        assert_eq!(inbox.take("c", 1.0, "L1".into())["texts"], json!(["hi"]));
        assert!(!inbox.has_queued("c", 5.0));
        assert_eq!(inbox.take("c", 5.0, "L2".into())["lease_id"], "");
        assert!(inbox.has_queued("c", 13.0));
        assert_eq!(inbox.take("c", 13.0, "L3".into())["lease_id"], "L3");
        assert!(inbox.ack("c", "L1").is_empty());
        assert_eq!(inbox.ack("c", "L3")[0]["steer_id"], "s1");
        assert!(inbox.was_delivered(" c ", "s1"));
    }
}
