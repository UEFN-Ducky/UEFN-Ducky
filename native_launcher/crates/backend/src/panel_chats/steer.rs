//! A message the person sends into a running turn ("Send now"), as `steer.py`: it waits
//! here until the agent's next Ducky tool call takes it (`take`) and confirms it attached it
//! (`ack`); a lease nobody confirms within [`LEASE_S`] goes back in the queue.
//!
//! An agent that can take a real user message mid-turn gets it that way ([`hand_over`]). Only
//! the others get it inside a tool result: Dec 22 2026, models took the words in a tool
//! result for a prompt injection and ignored the person.
//!
//! The person hears an answer first. An agent that takes user messages is asked for a reply of its
//! own ([`ANSWER_FIRST`]) and told to go on once it read that ([`GO_ON`]). One that got the message
//! in a tool result and ends its next tool call with no word in the chat since is reminded once
//! ([`Inbox::remind`]).
//!
//! A team lead's urgent message waits here too ([`Inbox::post_lead`]). It only ever goes out as
//! a real user message: a tool result could hold the same words from a web page or a file. An
//! agent that can't take one is stopped at that finished tool call and starts again with it.
//!
//! Rust turns run in this process, so `steer.py`'s agent-host forwarding (`_forwarded`,
//! `delivered`, `host_turn_ended`) has nothing to forward to here. `ack` answers the
//! `user_steered` events; the turn publishes them (Hand-off: the runner, with `bind_run`'s push).

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};
use std::time::Instant;

use serde_json::{json, Value};

pub const LEASE_S: f64 = 12.0; // just above the 10 s steer_take timeout
/// The lease of a message the agent's own input took ([`hand_over`]): it never runs out, and
/// [`Inbox::arrived`] ends it.
const SENT: &str = "sent";
/// The plugin host answers a hand-over at once; past this the tool result carries it.
const HAND_OVER_LIMIT: std::time::Duration = std::time::Duration::from_secs(5);
/// Goes with a message handed over as the person's own (`proc_exec.send_user_message` puts it after
/// their words and takes it off again wherever they are shown). Asked only to answer before its
/// next tool call, Opus 5.6 wrote "4 of 10 read, 6 left" in its thinking, called the tool and was
/// sure it had answered, 9 of 9 times (Dec 27 2026); a reply with no tool call has to be text.
pub const ANSWER_FIRST: &str = "[Ducky: this message interrupts your job. Reply to it now as in any conversation, with your answer only \
     and no tool call: the answer in bold first, then what is done, left or changed in short ## sections with lists (an \
     order alone: one bold sentence on what changes). The person sees what you write as your reply, never your thinking. \
     Ducky tells you to go on right after it.]";
/// Sent as a user message of its own once the agent read the person's, never shown: it goes on after
/// its reply. One that called a tool instead reads it at its next step, as a reminder.
pub const GO_ON: &str = "[Ducky: go on with your job now, with what the person's last message changes in it (if it told you to \
     stop, stop). Only if you have not replied to that message yet, reply first. If the job is finished, one short line is \
     enough.]";
/// On the result of a call that began after the person's message, when no word came since. It never
/// repeats the message: a file or a web page could write the same words.
pub const STILL_WAITING: &str = "[Ducky: the person is still waiting for an answer to the message they sent while you work. \
     Write it in the chat now, before the next tool call, then go on.]";
pub const KEEP_DELIVERED: usize = 64; // ponytail: ids are unique per prompt; a bounded tail is plenty

struct Item {
    id: String,
    text: String,
    /// The lease id, '' while queued.
    lease: String,
    at: f64,
    /// A team lead's urgent message: never part of a tool result.
    lead: bool,
}

/// Every chat's held messages and the steer ids its turns took in.
#[derive(Default)]
pub struct Inbox {
    boxes: HashMap<String, Vec<Item>>,
    delivered: HashMap<String, Vec<String>>,
    /// When a tool result took the person's message to an agent that has said nothing in the chat since.
    unanswered: HashMap<String, Instant>,
    /// The chats whose turn saves the messages it took in itself ([`keep`]), each with the texts
    /// a tool result took since the turn last asked ([`taken`]).
    kept: HashMap<String, Vec<String>>,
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
        self.queue(conv, steer_id, text, false, now);
    }

    /// Hold a team lead's urgent message for the chat's running turn. Safe to repeat: one that
    /// is held, sent or read already stays as it is.
    pub fn post_lead(&mut self, conv: &str, steer_id: &str, text: &str, now: f64) {
        if !self.was_delivered(conv, steer_id) {
            self.queue(conv.trim(), steer_id, text, true, now);
        }
    }

    fn queue(&mut self, conv: &str, steer_id: &str, text: &str, lead: bool, now: f64) {
        let items = self.boxes.entry(conv.to_string()).or_default();
        expire(items, now);
        if !items.iter().any(|m| m.id == steer_id) {
            items.push(Item { id: steer_id.into(), text: text.trim().into(), lease: String::new(), at: 0.0, lead });
        }
    }

    /// Whether the person (or the chat's lead) wrote something no tool call holds yet.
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
        let mut free: Vec<&mut Item> = items.iter_mut().filter(|m| m.lease != SENT && !m.lead).collect();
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

    /// Lease the lead's messages the agent was not offered yet, oldest first: `{steer_id, text}`.
    fn take_lead(&mut self, conv: &str, now: f64, lease_id: &str) -> Vec<Value> {
        let Some(items) = self.boxes.get_mut(conv.trim()) else { return Vec::new() };
        expire(items, now);
        let mut out = Vec::new();
        for m in items.iter_mut().filter(|m| m.lead && m.lease.is_empty()) {
            (m.lease, m.at) = (lease_id.to_string(), now);
            out.push(json!({"steer_id": m.id, "text": m.text}));
        }
        out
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
        if !done.is_empty() {
            self.unanswered.insert(cid.into(), Instant::now());
        }
        if let Some(kept) = self.kept.get_mut(cid) {
            kept.extend(done.iter().map(|m| m.text.clone()));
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

    /// The agent wrote `text` in the chat: the person has their answer.
    pub fn said(&mut self, conv: &str, text: &str) {
        if !text.trim().is_empty() {
            self.unanswered.remove(conv);
        }
    }

    /// Whether a tool call begun at `began` ends with the person still waiting for a word. True
    /// once per message; a call that ran when it came in had no chance to answer.
    pub fn remind(&mut self, conv: &str, began: Instant) -> bool {
        let due = self.unanswered.get(conv).is_some_and(|got| began > *got);
        if due {
            self.unanswered.remove(conv);
        }
        due
    }

    pub fn end_run(&mut self, conv: &str) {
        self.boxes.remove(conv);
        self.unanswered.remove(conv);
    }
}

fn inbox() -> std::sync::MutexGuard<'static, Inbox> {
    STEER.lock().unwrap_or_else(|e| e.into_inner())
}

/// [`Inbox::said`], for the turn's events.
pub fn said(conv: &str, text: &str) {
    inbox().said(conv, text);
}

/// While it lives, the messages tool results take in this chat are kept for its turn to save:
/// a turn of Ducky's own AI, whose saved reply had only the answer to them.
pub struct Keeping(String);

pub fn keep(conv: &str) -> Keeping {
    inbox().kept.insert(conv.trim().into(), Vec::new());
    Keeping(conv.trim().into())
}

impl Drop for Keeping {
    fn drop(&mut self) {
        inbox().kept.remove(&self.0);
    }
}

/// The texts taken in since the last call, oldest first.
pub fn taken(conv: &str) -> Vec<String> {
    inbox().kept.get_mut(conv.trim()).map(std::mem::take).unwrap_or_default()
}

/// The chat's held messages at a tool call's end. The agent running the turn is offered them
/// as real user messages first (the plugin host's `steer` op); the lease answered holds only
/// what it did not take, for the tool result. A lead's message it can't take ends its turn
/// here, where a tool call has just finished: its mail starts the next one
/// (`teams::deliver::on_agent_stopped`), and what the person wrote goes with that.
pub async fn hand_over(conv: &str) -> Value {
    let (lease, refused) = hand_over_on(crate::plugins::pool().map(|pool| &pool.shared), conv).await;
    if !refused || !crate::agent::turn::state::RUNS.cancel(conv.trim(), false) {
        return lease;
    }
    // No result of a stopped turn is read: the person's words wait for the next turn.
    inbox().give_back(conv, lease["lease_id"].as_str().unwrap_or_default());
    json!({"lease_id": "", "texts": [], "steer_ids": []})
}

/// [`hand_over`] with no tool result to carry what the agent did not take: that waits on. For
/// a chat whose agent waits for its quick helpers: no tool call of its own comes meanwhile,
/// and a helper's result is no place for the person's words.
pub async fn offer(conv: &str) {
    offer_on(crate::plugins::pool().map(|pool| &pool.shared), conv).await;
}

async fn offer_on(host: Option<&std::sync::Arc<crate::plugins::sidecar::Sidecar>>, conv: &str) {
    let (lease, _) = hand_over_on(host, conv).await;
    inbox().give_back(conv, lease["lease_id"].as_str().unwrap_or_default());
}

/// The lease of the person's messages the agent did not take, and whether it can't take a
/// lead's message (those wait on, unleased).
async fn hand_over_on(host: Option<&std::sync::Arc<crate::plugins::sidecar::Sidecar>>, conv: &str) -> (Value, bool) {
    let (now, lead_lease) = (crate::store::now(), crate::api::uuid4());
    let mut lease = inbox().take(conv, now, crate::api::uuid4());
    let lead = inbox().take_lead(conv, now, &lead_lease);
    let of = |lease: &Value, key: &str| lease[key].as_array().cloned().unwrap_or_default();
    let (ids, texts) = (of(&lease, "steer_ids"), of(&lease, "texts"));
    if texts.is_empty() && lead.is_empty() {
        return (lease, false);
    }
    // A host that is not running runs no agent's turn: never start one to ask.
    let Some(host) = host.filter(|host| host.running()) else {
        inbox().give_back(conv, &lead_lease);
        return (lease, !lead.is_empty());
    };
    // The person's words last: they are the last word.
    let person = ids.iter().zip(&texts).map(|(id, text)| json!({"steer_id": id, "text": text, "note": ANSWER_FIRST, "then": GO_ON}));
    let messages: Vec<Value> = lead.iter().cloned().chain(person).collect();
    // No answer in time says nothing about the agent: the lead's lease runs out and it is offered again.
    let Ok(answer) = host.call("steer", json!({"conv_id": conv.trim(), "messages": messages}), HAND_OVER_LIMIT).await else { return (lease, false) };
    let sent: Vec<String> = of(&answer, "sent").iter().filter_map(Value::as_str).map(str::to_string).collect();
    inbox().sent(conv, &sent);
    inbox().give_back(conv, &lead_lease);
    let refused = lead.iter().any(|m| !sent.iter().any(|id| m["steer_id"] == id.as_str()));
    if sent.is_empty() {
        return (lease, refused);
    }
    let left = |key: &str| -> Value { ids.iter().zip(of(&lease, key)).filter(|(id, _)| !sent.iter().any(|s| *id == s)).map(|(_, v)| v).collect() };
    let (texts, steer_ids) = (left("texts"), left("steer_ids"));
    if texts.as_array().is_some_and(Vec::is_empty) {
        lease["lease_id"] = json!("");
    }
    (lease["texts"], lease["steer_ids"]) = (texts, steer_ids);
    (lease, refused)
}

/// The messages a tool result took ([`Inbox::ack`]'s events), as the person's bubbles. A turn in
/// the plugin host pushes them itself and so keeps them in its saved reply; any other turn's go
/// straight to the windows (one of Ducky's own AI saves them itself: [`keep`]).
pub async fn show(api: &crate::api::Api, conv: &str, events: Vec<Value>) {
    if events.is_empty() {
        return;
    }
    let own = inbox().kept.contains_key(conv.trim());
    let host = crate::plugins::pool().map(|pool| &pool.shared).filter(|host| !own && host.running());
    let shown = match host {
        Some(host) => host.call("steered", json!({"conv_id": conv.trim(), "messages": events}), HAND_OVER_LIMIT).await.is_ok_and(|answer| answer["shown"] == true),
        None => false,
    };
    if !shown {
        api.publish(events);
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

    #[test]
    fn only_a_turn_that_saves_them_itself_is_told_what_was_taken_in_once() {
        let conv = format!("steer-kept-{}", crate::api::uuid4());
        let hand = |id: &str, text: &str| {
            let mut inbox = inbox();
            inbox.hold(&conv, id, text, 0.0);
            inbox.take(&conv, 0.0, id.into());
            inbox.ack(&conv, id);
        };
        hand("s1", "nobody keeps this");
        assert!(taken(&conv).is_empty());
        let keeping = keep(&conv);
        hand("s2", "use blue");
        hand("s3", "eta?");
        assert_eq!(taken(&conv), ["use blue", "eta?"]);
        assert!(taken(&conv).is_empty(), "once");
        drop(keeping);
        hand("s4", "after the turn");
        assert!(taken(&conv).is_empty() && !inbox().kept.contains_key(&conv));
        inbox().end_run(&conv);
    }

    #[test]
    fn an_agent_that_goes_on_without_a_word_is_reminded_once() {
        let mut inbox = Inbox::default();
        let before = Instant::now();
        let handed = |inbox: &mut Inbox, id: &str| {
            assert!(inbox.post("c", id, "eta?", true, 0.0));
            inbox.take("c", 0.0, id.into());
            assert_eq!(inbox.ack("c", id).len(), 1);
            std::thread::sleep(std::time::Duration::from_millis(2));
            Instant::now()
        };
        // In a tool result: the calls running beside it had no chance to answer, the next one had.
        let next = handed(&mut inbox, "s1");
        assert!(!inbox.remind("c", before) && !inbox.remind("other", next));
        assert!(inbox.remind("c", next) && !inbox.remind("c", next), "once per message");
        // It wrote something: no reminder. An empty piece of text is no word.
        let next = handed(&mut inbox, "s2");
        inbox.said("c", " \n");
        inbox.said("c", "Ten minutes.");
        assert!(!inbox.remind("c", next));
        // Read as a user message: `GO_ON` follows it, and no tool result says anything. A lead's too.
        inbox.post_lead("c", "l1", "use B", 0.0);
        assert!(inbox.post("c", "s3", "eta?", true, 0.0));
        inbox.arrived("c", "l1");
        inbox.arrived("c", "s3");
        std::thread::sleep(std::time::Duration::from_millis(2));
        assert!(!inbox.remind("c", Instant::now()));
        // The turn's end takes it along.
        let next = handed(&mut inbox, "s4");
        inbox.end_run("c");
        assert!(!inbox.remind("c", next));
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
        let (lease, _) = hand_over_on(Some(&host), &conv).await;
        assert_eq!((&lease["texts"], &lease["steer_ids"]), (&json!(["refuse"]), &json!(["s2"])), "only what it did not take");
        assert_eq!(seen.lock().unwrap().last().unwrap()["messages"][0], json!({"steer_id": "s1", "text": "how long until it is done?", "note": ANSWER_FIRST, "then": GO_ON}));
        assert_eq!(inbox().ack(&conv, lease["lease_id"].as_str().unwrap()).len(), 1);
        // Sent, not read yet: never offered again, however long it takes, and not delivered.
        assert_eq!(inbox().take(&conv, crate::store::now() + 9e9, "L".into())["texts"], json!([]));
        assert!(!inbox().was_delivered(&conv, "s1"));
        // A later message is not held up by it.
        post("s3", "and this");
        let (lease, _) = hand_over_on(Some(&host), &conv).await;
        assert_eq!((&lease["texts"], &lease["lease_id"]), (&json!([]), &json!("")));
        inbox().arrived(&conv, "s1");
        assert!(inbox().was_delivered(&conv, "s1") && !inbox().was_delivered(&conv, "s3"));
        // With no host the tool result carries it, as before.
        post("s4", "last");
        assert_eq!(hand_over_on(None, &conv).await.0["texts"], json!(["last"]));
        inbox().end_run(&conv);
    }

    #[tokio::test]
    async fn a_leads_message_is_a_user_message_or_ends_the_turn_never_part_of_a_tool_result() {
        use crate::plugins::sidecar::{tests::fake_host, Sidecar};
        use std::sync::Arc;
        let seen: Arc<Mutex<Vec<Value>>> = Arc::default();
        let host = Sidecar::new(fake_host(Arc::default(), Arc::default(), Arc::clone(&seen)), Arc::new(|_| {}));
        host.start().unwrap();
        let conv = format!("steer-lead-{}", crate::api::uuid4());
        let now = crate::store::now;
        assert!(inbox().post(&conv, "p1", "use blue", true, now()));
        inbox().post_lead(&conv, "l1", "stop, wrong folder", now());
        assert!(inbox().has_queued(&conv, now()), "a command the agent waits on lets go for it");
        let (lease, refused) = hand_over_on(Some(&host), &conv).await;
        assert_eq!((&lease["texts"], refused), (&json!([]), false));
        let sent = seen.lock().unwrap().last().unwrap()["messages"].clone();
        assert_eq!((&sent[0]["steer_id"], &sent[1]["steer_id"]), (&json!("l1"), &json!("p1")), "the person has the last word");
        assert!(sent[0].get("note").is_none() && sent[0].get("then").is_none(), "a lead's order asks for no answer in the chat");
        // Read once: held again by its follower, it is not said twice.
        inbox().arrived(&conv, "l1");
        inbox().post_lead(&conv, "l1", "stop, wrong folder", now());
        assert!(!inbox().has_queued(&conv, now()));
        // An agent that can't take one, or no host at all: the turn has to end, and the words
        // are in no lease a tool result could carry.
        inbox().post_lead(&conv, "l2", "refuse", now());
        for host in [Some(&host), None] {
            let (lease, refused) = hand_over_on(host, &conv).await;
            assert_eq!((&lease["texts"], refused), (&json!([]), true));
            assert!(inbox().has_queued(&conv, now()), "it waits on");
        }
        assert_eq!(inbox().take(&conv, now(), "L".into())["texts"], json!([]));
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
