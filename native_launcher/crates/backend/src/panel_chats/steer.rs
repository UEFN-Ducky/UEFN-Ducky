//! A message the person sends into a running turn ("Send now"), as `steer.py`: it waits
//! here until the agent's next Ducky tool call takes it (`take`) and confirms it attached it
//! (`ack`); a lease nobody confirms within [`LEASE_S`] goes back in the queue.
//!
//! An agent that can take a real user message mid-turn gets it that way ([`hand_over`]). Only
//! the others get it inside a tool result: Dec 22 2026, models took the words in a tool
//! result for a prompt injection and ignored the person.
//!
//! Rust turns run in this process, so `steer.py`'s agent-host forwarding (`_forwarded`,
//! `delivered`, `host_turn_ended`) has nothing to forward to here. `ack` answers the
//! `user_steered` events; the turn publishes them (Hand-off: the runner, with `bind_run`'s push).

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

use serde_json::{json, Value};

pub const LEASE_S: f64 = 12.0; // just above the 10 s steer_take timeout
/// The lease of a message the agent's own input took ([`hand_over`]): it never runs out, and
/// [`Inbox::arrived`] ends it.
const SENT: &str = "sent";
/// The plugin host answers a hand-over at once; past this the tool result carries it.
const HAND_OVER_LIMIT: std::time::Duration = std::time::Duration::from_secs(5);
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
    for m in items.iter_mut().filter(|m| !m.lease.is_empty() && m.lease != SENT && now - m.at >= LEASE_S) {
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
        let mut free: Vec<&mut Item> = items.iter_mut().filter(|m| m.lease != SENT).collect();
        if free.is_empty() || free.iter().any(|m| !m.lease.is_empty()) {
            return lease;
        }
        for m in free.iter_mut() {
            (m.lease, m.at) = (lease_id.clone(), now);
        }
        lease["texts"] = free.iter().map(|m| json!(m.text)).collect();
        lease["steer_ids"] = free.iter().map(|m| json!(m.id)).collect();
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

    /// The agent's own input took these messages: no tool result carries them any more.
    fn sent(&mut self, conv: &str, steer_ids: &[String]) {
        for m in self.boxes.get_mut(conv.trim()).into_iter().flatten().filter(|m| steer_ids.contains(&m.id)) {
            m.lease = SENT.into();
        }
    }

    /// Nothing carried this lease's messages: they wait for the next tool call again.
    fn give_back(&mut self, conv: &str, lease_id: &str) {
        for m in self.boxes.get_mut(conv.trim()).into_iter().flatten().filter(|m| m.lease == lease_id && !lease_id.is_empty()) {
            m.lease.clear();
        }
    }

    /// The agent read a message handed to its own input (its `user_steered` event).
    pub fn arrived(&mut self, conv: &str, steer_id: &str) {
        if let Some(items) = self.boxes.get_mut(conv) {
            items.retain(|m| m.id != steer_id);
        }
        self.mark_delivered(conv, steer_id);
    }

    pub fn end_run(&mut self, conv: &str) {
        self.boxes.remove(conv);
    }
}

fn inbox() -> std::sync::MutexGuard<'static, Inbox> {
    STEER.lock().unwrap_or_else(|e| e.into_inner())
}

/// The chat's held messages at a tool call's end. The agent running the turn is offered them
/// as real user messages first (the plugin host's `steer` op); the lease answered holds only
/// what it did not take, for the tool result.
pub async fn hand_over(conv: &str) -> Value {
    hand_over_on(crate::plugins::pool().map(|pool| &pool.shared), conv).await
}

/// [`hand_over`] with no tool result to carry what the agent did not take: that waits on. For
/// a chat whose agent waits for its quick helpers: no tool call of its own comes meanwhile,
/// and a helper's result is no place for the person's words.
pub async fn offer(conv: &str) {
    offer_on(crate::plugins::pool().map(|pool| &pool.shared), conv).await;
}

async fn offer_on(host: Option<&std::sync::Arc<crate::plugins::sidecar::Sidecar>>, conv: &str) {
    let lease = hand_over_on(host, conv).await;
    inbox().give_back(conv, lease["lease_id"].as_str().unwrap_or_default());
}

async fn hand_over_on(host: Option<&std::sync::Arc<crate::plugins::sidecar::Sidecar>>, conv: &str) -> Value {
    let mut lease = inbox().take(conv, crate::store::now(), crate::api::uuid4());
    let of = |lease: &Value, key: &str| lease[key].as_array().cloned().unwrap_or_default();
    let (ids, texts) = (of(&lease, "steer_ids"), of(&lease, "texts"));
    // A host that is not running runs no agent's turn: never start one to ask.
    let Some(host) = host.filter(|host| !texts.is_empty() && host.running()) else { return lease };
    let messages: Vec<Value> = ids.iter().zip(&texts).map(|(id, text)| json!({"steer_id": id, "text": text})).collect();
    let Ok(answer) = host.call("steer", json!({"conv_id": conv.trim(), "messages": messages}), HAND_OVER_LIMIT).await else { return lease };
    let sent: Vec<String> = of(&answer, "sent").iter().filter_map(Value::as_str).map(str::to_string).collect();
    if sent.is_empty() {
        return lease;
    }
    inbox().sent(conv, &sent);
    let left = |key: &str| -> Value { ids.iter().zip(of(&lease, key)).filter(|(id, _)| !sent.iter().any(|s| *id == s)).map(|(_, v)| v).collect() };
    let (texts, steer_ids) = (left("texts"), left("steer_ids"));
    if texts.as_array().is_some_and(Vec::is_empty) {
        lease["lease_id"] = json!("");
    }
    (lease["texts"], lease["steer_ids"]) = (texts, steer_ids);
    lease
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

    #[tokio::test]
    async fn an_agent_that_takes_user_messages_gets_them_and_no_tool_result_does() {
        use crate::plugins::sidecar::{tests::fake_host, Sidecar};
        use std::sync::Arc;
        let seen: Arc<Mutex<Vec<Value>>> = Arc::default();
        let host = Sidecar::new(fake_host(Arc::default(), Arc::default(), Arc::clone(&seen)), Arc::new(|_| {}));
        host.start().unwrap();
        let conv = format!("steer-host-{}", crate::api::uuid4());
        let post = |sid: &str, text: &str| assert!(inbox().post(&conv, sid, text, true, crate::store::now()));
        // The fake host's agent takes every message but one that says "refuse".
        post("s1", "how long until it is done?");
        post("s2", "refuse");
        let lease = hand_over_on(Some(&host), &conv).await;
        assert_eq!((&lease["texts"], &lease["steer_ids"]), (&json!(["refuse"]), &json!(["s2"])), "only what it did not take");
        assert_eq!(seen.lock().unwrap().last().unwrap()["messages"][0], json!({"steer_id": "s1", "text": "how long until it is done?"}));
        assert_eq!(inbox().ack(&conv, lease["lease_id"].as_str().unwrap()).len(), 1);
        // Sent, not read yet: never offered again, however long it takes, and not delivered.
        assert_eq!(inbox().take(&conv, crate::store::now() + 9e9, "L".into())["texts"], json!([]));
        assert!(!inbox().was_delivered(&conv, "s1"));
        // A later message is not held up by it.
        post("s3", "and this");
        let lease = hand_over_on(Some(&host), &conv).await;
        assert_eq!((&lease["texts"], &lease["lease_id"]), (&json!([]), &json!("")));
        inbox().arrived(&conv, "s1");
        assert!(inbox().was_delivered(&conv, "s1") && !inbox().was_delivered(&conv, "s3"));
        // With no host the tool result carries it, as before.
        post("s4", "last");
        assert_eq!(hand_over_on(None, &conv).await["texts"], json!(["last"]));
        inbox().end_run(&conv);
    }

    #[tokio::test]
    async fn a_message_offered_past_the_helpers_is_sent_or_waits_on_at_once() {
        use crate::plugins::sidecar::{tests::fake_host, Sidecar};
        use std::sync::Arc;
        let host = Sidecar::new(fake_host(Arc::default(), Arc::default(), Arc::default()), Arc::new(|_| {}));
        host.start().unwrap();
        let conv = format!("steer-offer-{}", crate::api::uuid4());
        let post = |sid: &str, text: &str| assert!(inbox().post(&conv, sid, text, true, crate::store::now()));
        post("s1", "stop that");
        offer_on(Some(&host), &conv).await;
        assert!(!inbox().has_queued(&conv, crate::store::now()), "the agent has it");
        post("s2", "refuse");
        offer_on(Some(&host), &conv).await;
        assert_eq!(inbox().take(&conv, crate::store::now(), "L".into())["texts"], json!(["refuse"]), "the agent's next tool call has it, not 12 s later");
        inbox().end_run(&conv);
    }
}
