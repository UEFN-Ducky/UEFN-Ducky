//! Agent-to-agent mail (`backend/agent/a2a_broker.py`): per-chat inboxes, reply
//! threads, repeats and bursts held back, FYIs bundled.
//!
//! Unlike Python's RAM-only broker, every change is written to a journal first
//! (`<data>/a2a/journal.jsonl`), so a restart resumes with the same mail and the same ids.
//! Delivery is at-least-once: [`Broker::pending`] hands mail out until it is
//! [`Broker::ack`]ed. A send that carries the id of one already taken (a retry) is not
//! queued again; its first answer comes back.
//!
//! A member's report that a lead takes ([`Broker::ack`]) stays unanswered until the lead
//! writes to that member or changes that member's part of the plan
//! ([`Broker::acknowledge_reports`]); [`Broker::retry_reports`], on the keeper's minute
//! tick, queues them again and gives them up after [`REPORT_TRIES`] tries.
//!
//! Every queued mail kicks its receiver ([`super::deliver::kick`]).

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, LazyLock};

use serde_json::{json, Value};
use tokio::sync::Mutex;

use super::orchestrator::Teams;
use crate::agent::plans::tree::new_id;

pub const RING_MAX: usize = 20;
const REPEAT_WINDOW_S: f64 = 15.0 * 60.0;
const REPEAT_SIMILARITY: f64 = 0.9;
const REPEAT_MIN_CHARS: usize = 160;
const MEMBER_BURST: usize = 4;
const MEMBER_BURST_S: f64 = 5.0 * 60.0;
const SENT_LOG_MAX: usize = 64;
const CLOSED_UNANSWERED_KEEP_S: f64 = 24.0 * 3600.0;
pub const FYI_BUNDLE_S: f64 = 90.0;
pub const FYI_MAX_WAIT_S: f64 = 300.0;
/// ponytail: the newest ids are remembered for retries; a retry older than this many
/// sends is queued again.
const IDS_MAX: usize = 10_000;
/// "Your background run ended" notices one chat keeps waiting. A chat that never takes its
/// mail (a closed or idle one) would otherwise gather one per finished run for as long as
/// Ducky runs; the oldest moves to the re-readable ring. Messages, reports and team notices
/// are never dropped.
pub const RUN_NOTICES_MAX: usize = 32;
/// A report the lead took waits this long for its action before it goes out again.
pub const REPORT_RETRY_S: f64 = 30.0;
/// Redeliveries of one report; after the last the owner is told once and it is given up.
pub const REPORT_TRIES: u64 = 3;

/// A run's "ended" notice (`sandbox::wake_chat`): a newer one supersedes it.
fn run_notice(e: &Envelope) -> bool {
    e.is_notice && e.sender_conv_id.starts_with("terminal:")
}

#[derive(Clone, Debug, PartialEq)]
pub struct Envelope {
    pub id: String,
    pub sender_conv_id: String,
    pub receiver_conv_id: String,
    pub body: String,
    pub response_id: String,
    pub is_notice: bool,
    pub enqueued_at: f64,
    pub is_report: bool,
    /// Asks for no reply, answers none and is not from the receiver's lead.
    pub fyi: bool,
    /// A report queued again because its lead did not act on it.
    pub redelivery: bool,
    /// A lead's word to a member that works ([`super::urgent`]).
    pub urgent: bool,
}

/// `UnansweredReport`: a report its lead took and has not acted on.
#[derive(Clone, Debug, PartialEq)]
struct Report {
    envelope: Envelope,
    redeliveries: u64,
    /// When the lead last took it.
    taken_at: f64,
}

fn report_row(r: &Report) -> Value {
    json!({"response_id": r.envelope.response_id, "from": r.envelope.sender_conv_id, "body": r.envelope.body, "redeliveries": r.redeliveries})
}

fn s(v: &Value) -> String {
    v.as_str().unwrap_or_default().to_string()
}

impl Thread {
    /// `asdict(Thread)`.
    pub fn to_json(&self) -> Value {
        json!({"response_id": self.response_id, "sender_conv_id": self.sender_conv_id, "receiver_conv_id": self.receiver_conv_id, "created_at": self.created_at, "noticed": false, "deliver_result": self.deliver_result})
    }
}

impl Envelope {
    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id, "sender_conv_id": self.sender_conv_id, "receiver_conv_id": self.receiver_conv_id,
            "body": self.body, "response_id": self.response_id, "is_notice": self.is_notice,
            "enqueued_at": self.enqueued_at, "is_report": self.is_report, "fyi": self.fyi, "redelivery": self.redelivery,
            "urgent": self.urgent,
        })
    }

    fn from_json(v: &Value) -> Envelope {
        Envelope {
            id: s(&v["id"]),
            sender_conv_id: s(&v["sender_conv_id"]),
            receiver_conv_id: s(&v["receiver_conv_id"]),
            body: s(&v["body"]),
            response_id: s(&v["response_id"]),
            is_notice: v["is_notice"] == true,
            enqueued_at: v["enqueued_at"].as_f64().unwrap_or_default(),
            is_report: v["is_report"] == true,
            fyi: v["fyi"] == true,
            redelivery: v["redelivery"] == true,
            urgent: v["urgent"] == true,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Thread {
    pub response_id: String,
    pub sender_conv_id: String,
    pub receiver_conv_id: String,
    pub created_at: f64,
    /// Spawn threads: the receiver's last answer goes back to the sender when its turn ends.
    pub deliver_result: bool,
}

#[derive(Default)]
struct State {
    inbox: HashMap<String, Vec<Envelope>>,
    ring: HashMap<String, VecDeque<Envelope>>,
    threads: Vec<Thread>,
    /// Requests that closed unanswered: response id → (sender, receiver, closed at).
    closed: HashMap<String, (String, String, f64)>,
    /// sender → (time, receiver, text key).
    sent: HashMap<String, VecDeque<(f64, String, String)>>,
    /// Message id → the answer its send gave, newest last.
    ids: HashMap<String, Value>,
    id_order: VecDeque<String>,
    /// Lead → its unanswered reports, oldest first (`_reports`).
    reports: HashMap<String, Vec<Report>>,
}

impl State {
    /// One journal line. Live changes and a replay both come through here.
    fn apply(&mut self, event: &Value) {
        match event["op"].as_str().unwrap_or_default() {
            "enqueue" => {
                let e = Envelope::from_json(&event["e"]);
                if !event["out"].is_null() {
                    self.remember(&e.id, event["out"].clone());
                }
                let queue = self.inbox.entry(e.receiver_conv_id.clone()).or_default();
                queue.push(e);
                if queue.iter().filter(|e| run_notice(e)).count() > RUN_NOTICES_MAX {
                    if let Some(oldest) = queue.iter().position(run_notice) {
                        let old = queue.remove(oldest);
                        self.push_ring(old);
                    }
                }
            }
            "ring" => self.push_ring(Envelope::from_json(&event["e"])),
            "id" => self.remember(&s(&event["id"]), event["out"].clone()),
            "ack" => {
                let receiver = s(&event["receiver"]);
                let at = event["at"].as_f64().unwrap_or_default();
                let ids: Vec<String> = event["ids"].as_array().into_iter().flatten().map(s).collect();
                let queue = self.inbox.entry(receiver).or_default();
                let (done, kept): (Vec<_>, Vec<_>) = std::mem::take(queue).into_iter().partition(|e| ids.contains(&e.id));
                *queue = kept;
                for e in done {
                    // Taken by the lead: the report waits for the lead's action.
                    if e.is_report {
                        self.take_report(e.clone(), at);
                    }
                    self.push_ring(e);
                }
            }
            "report" => {
                let e = Envelope::from_json(&event["e"]);
                let n = event["n"].as_u64().unwrap_or_default();
                let taken_at = event["at"].as_f64().unwrap_or_default();
                self.reports.entry(e.receiver_conv_id.clone()).or_default().push(Report { envelope: e, redeliveries: n, taken_at });
            }
            "report_done" => {
                let (lead, rid) = (s(&event["lead"]), s(&event["rid"]));
                if let Some(kept) = self.reports.get_mut(&lead) {
                    kept.retain(|r| r.envelope.response_id != rid);
                    if kept.is_empty() {
                        self.reports.remove(&lead);
                    }
                }
                if let Some(queue) = self.inbox.get_mut(&lead) {
                    queue.retain(|e| !(e.redelivery && e.response_id == rid));
                }
            }
            "ack_reports" => {
                let (lead, member) = (s(&event["lead"]), s(&event["member"]));
                if let Some(kept) = self.reports.get_mut(&lead) {
                    kept.retain(|r| r.envelope.sender_conv_id != member);
                    if kept.is_empty() {
                        self.reports.remove(&lead);
                    }
                }
                // A redelivery still queued for the lead is no longer owed.
                if let Some(queue) = self.inbox.get_mut(&lead) {
                    queue.retain(|e| !(e.redelivery && e.sender_conv_id == member));
                }
            }
            "open" => self.threads.push(Thread {
                response_id: s(&event["rid"]),
                sender_conv_id: s(&event["sender"]),
                receiver_conv_id: s(&event["receiver"]),
                created_at: event["at"].as_f64().unwrap_or_default(),
                deliver_result: event["deliver_result"] == true,
            }),
            "result" => self.threads.iter_mut().filter(|t| t.response_id == s(&event["rid"])).for_each(|t| t.deliver_result = true),
            "close" => {
                let (rid, at) = (s(&event["rid"]), event["at"].as_f64().unwrap_or_default());
                if let Some(pos) = self.threads.iter().position(|t| t.response_id == rid) {
                    let t = self.threads.remove(pos);
                    if event["unanswered"] == true {
                        self.closed.retain(|_, row| at - row.2 <= CLOSED_UNANSWERED_KEEP_S);
                        self.closed.insert(rid, (t.sender_conv_id, t.receiver_conv_id, at));
                    }
                }
            }
            "closed" => {
                self.closed.insert(s(&event["rid"]), (s(&event["sender"]), s(&event["receiver"]), event["at"].as_f64().unwrap_or_default()));
            }
            "late" => {
                self.closed.remove(&s(&event["rid"]));
            }
            "sent" => {
                let at = event["at"].as_f64().unwrap_or_default();
                // Compared for [`REPEAT_WINDOW_S`] only: every sender's older texts go.
                self.sent.retain(|_, log| {
                    log.retain(|(sent, _, _)| at - sent <= REPEAT_WINDOW_S);
                    !log.is_empty()
                });
                let log = self.sent.entry(s(&event["sender"])).or_default();
                log.push_back((at, s(&event["receiver"]), s(&event["key"])));
                if log.len() > SENT_LOG_MAX {
                    log.pop_front();
                }
            }
            "forget" => {
                let gone: Vec<String> = event["chats"].as_array().into_iter().flatten().map(s).collect();
                for id in &gone {
                    self.inbox.remove(id);
                    self.ring.remove(id);
                    self.sent.remove(id);
                    self.reports.remove(id);
                }
                self.threads.retain(|t| !gone.contains(&t.sender_conv_id) && !gone.contains(&t.receiver_conv_id));
                self.closed.retain(|_, (sender, receiver, _)| !gone.contains(sender) && !gone.contains(receiver));
            }
            _ => {} // a torn or unknown line: skipped
        }
    }

    /// A taken report: a new one is remembered, a redelivered one counts once more.
    fn take_report(&mut self, e: Envelope, at: f64) {
        let kept = self.reports.entry(e.receiver_conv_id.clone()).or_default();
        match kept.iter_mut().find(|r| r.envelope.response_id == e.response_id) {
            Some(r) if e.redelivery => {
                r.redeliveries += 1;
                r.taken_at = at;
            }
            Some(_) => {}
            None => kept.push(Report { envelope: e, redeliveries: 0, taken_at: at }),
        }
    }

    /// Anything kept for this chat, as `forget` would drop it.
    fn holds(&self, id: &str) -> bool {
        self.inbox.contains_key(id) || self.ring.contains_key(id) || self.sent.contains_key(id) || self.reports.contains_key(id)
            || self.threads.iter().any(|t| t.sender_conv_id == id || t.receiver_conv_id == id)
            || self.closed.values().any(|(sender, receiver, _)| sender == id || receiver == id)
    }

    fn has_report(&self, lead: &str, member: &str) -> bool {
        self.reports.get(lead).is_some_and(|kept| kept.iter().any(|r| r.envelope.sender_conv_id == member))
    }

    fn push_ring(&mut self, e: Envelope) {
        let ring = self.ring.entry(e.receiver_conv_id.clone()).or_default();
        ring.push_back(e);
        if ring.len() > RING_MAX {
            ring.pop_front();
        }
    }

    fn remember(&mut self, id: &str, out: Value) {
        if id.is_empty() || self.ids.insert(id.to_string(), out).is_some() {
            return;
        }
        self.id_order.push_back(id.to_string());
        if self.id_order.len() > IDS_MAX {
            let old = self.id_order.pop_front().unwrap_or_default();
            self.ids.remove(&old);
        }
    }

    /// The journal lines that rebuild this state: what a restart writes back.
    fn snapshot(&self) -> Vec<Value> {
        let mut lines: Vec<Value> = self.threads.iter().map(|t| json!({"op": "open", "rid": t.response_id, "sender": t.sender_conv_id, "receiver": t.receiver_conv_id, "at": t.created_at, "deliver_result": t.deliver_result})).collect();
        lines.extend(self.closed.iter().map(|(rid, (sender, receiver, at))| json!({"op": "closed", "rid": rid, "sender": sender, "receiver": receiver, "at": at})));
        for (sender, log) in &self.sent {
            lines.extend(log.iter().map(|(at, receiver, key)| json!({"op": "sent", "sender": sender, "at": at, "receiver": receiver, "key": key})));
        }
        lines.extend(self.id_order.iter().map(|id| json!({"op": "id", "id": id, "out": self.ids[id]})));
        lines.extend(self.ring.values().flatten().map(|e| json!({"op": "ring", "e": e.to_json()})));
        lines.extend(self.reports.values().flatten().map(|r| json!({"op": "report", "e": r.envelope.to_json(), "n": r.redeliveries, "at": r.taken_at})));
        lines.extend(self.inbox.values().flatten().map(|e| json!({"op": "enqueue", "e": e.to_json(), "out": null})));
        lines
    }

    /// `open_thread`: one open request per sender → receiver pair.
    fn find_thread(&self, sender: &str, receiver: &str) -> Option<&Thread> {
        self.threads.iter().find(|t| t.sender_conv_id == sender && t.receiver_conv_id == receiver)
    }

}

/// `_held_back`: why this message is not sent (a repeat, or a member over its burst), from
/// the sender's log. Runs outside the broker lock: the similarity check is slow.
/// ponytail: two identical sends at the same instant can both pass; the log catches the third.
fn held_back(log: &VecDeque<(f64, String, String)>, receiver: &str, body: &str, capped: bool, now: f64) -> Option<Value> {
    {
        let key = text_key(body);
        for (at, to, earlier) in log.iter().rev() {
            let similar = || earlier.chars().count().min(key.chars().count()) >= REPEAT_MIN_CHARS && ratio(earlier, &key) >= REPEAT_SIMILARITY;
            if to == receiver && now - at <= REPEAT_WINDOW_S && (*earlier == key || similar()) {
                let minutes = ((now - at) / 60.0).floor() as i64;
                let note = format!("Not sent: you sent this to them {minutes} min ago and it was delivered. Don't send it again; send only what is new.");
                return Some(json!({"response_id": "", "queued_for": "", "not_sent": "repeat", "note": note}));
            }
        }
        if !capped {
            return None;
        }
        let recent = log.iter().filter(|(at, _, _)| now - at <= MEMBER_BURST_S).count();
        (recent >= MEMBER_BURST).then(|| {
            let note = format!("Not sent: you already sent {recent} messages in the last {} minutes. Put this in your final reply instead (your lead reads it), and send teammates only finished results or a real blocker.", (MEMBER_BURST_S / 60.0) as i64);
            json!({"response_id": "", "queued_for": "", "not_sent": "too_many", "note": note})
        })
    }
}

/// `_text_key`: white space collapsed, lower case, at most 1200 characters.
fn text_key(body: &str) -> String {
    body.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase().chars().take(1200).collect()
}

/// `difflib.SequenceMatcher(None, a, b).ratio()`, autojunk included.
pub(crate) fn ratio(a: &str, b: &str) -> f64 {
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    if a.is_empty() && b.is_empty() {
        return 1.0;
    }
    let mut b2j: HashMap<char, Vec<usize>> = HashMap::new();
    for (j, ch) in b.iter().enumerate() {
        b2j.entry(*ch).or_default().push(j);
    }
    if b.len() >= 200 {
        let ntest = b.len() / 100 + 1;
        b2j.retain(|_, idxs| idxs.len() <= ntest);
    }
    let longest = |alo: usize, ahi: usize, blo: usize, bhi: usize| {
        let (mut bi, mut bj, mut size) = (alo, blo, 0usize);
        let mut j2len: HashMap<usize, usize> = HashMap::new();
        #[allow(clippy::needless_range_loop)] // difflib's indices, as Python's
        for i in alo..ahi {
            let mut next = HashMap::new();
            for &j in b2j.get(&a[i]).into_iter().flatten() {
                if j < blo {
                    continue;
                }
                if j >= bhi {
                    break;
                }
                let k = j.checked_sub(1).and_then(|p| j2len.get(&p)).copied().unwrap_or(0) + 1;
                next.insert(j, k);
                if k > size {
                    (bi, bj, size) = (i + 1 - k, j + 1 - k, k);
                }
            }
            j2len = next;
        }
        // No junk: the popular characters left out of b2j still extend a match.
        while bi > alo && bj > blo && a[bi - 1] == b[bj - 1] {
            (bi, bj, size) = (bi - 1, bj - 1, size + 1);
        }
        while bi + size < ahi && bj + size < bhi && a[bi + size] == b[bj + size] {
            size += 1;
        }
        (bi, bj, size)
    };
    let (mut matched, mut queue) = (0usize, vec![(0, a.len(), 0, b.len())]);
    while let Some((alo, ahi, blo, bhi)) = queue.pop() {
        let (i, j, k) = longest(alo, ahi, blo, bhi);
        if k > 0 {
            matched += k;
            if alo < i && blo < j {
                queue.push((alo, i, blo, j));
            }
            if i + k < ahi && j + k < bhi {
                queue.push((i + k, ahi, j + k, bhi));
            }
        }
    }
    2.0 * matched as f64 / (a.len() + b.len()) as f64
}

/// One send, as the panel and the agents' tool pass it.
pub struct Send<'a> {
    pub sender: &'a str,
    pub receiver: &'a str,
    pub body: &'a str,
    pub expect_reply: bool,
    pub response_id: &'a str,
    /// The message's id: a retry passes the first try's; empty mints one.
    pub id: &'a str,
    pub urgent: bool,
}

pub struct Broker {
    path: PathBuf,
    state: Mutex<State>,
}

#[allow(clippy::disallowed_methods)] // on a blocking thread
fn append(path: &std::path::Path, text: &str) -> std::io::Result<()> {
    use std::io::Write;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut file = std::fs::OpenOptions::new().create(true).append(true).open(path)?;
    file.write_all(text.as_bytes())?;
    file.sync_data()
}

/// Reads the journal and writes it back as one line per thing it still holds.
#[allow(clippy::disallowed_methods)] // on a blocking thread
fn replay(path: &std::path::Path) -> std::io::Result<State> {
    let mut state = State::default();
    match std::fs::read_to_string(path) {
        Ok(text) => text.lines().filter_map(|line| serde_json::from_str::<Value>(line).ok()).for_each(|event| state.apply(&event)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(state),
        Err(err) => return Err(err),
    }
    let tmp = path.with_extension("jsonl.tmp");
    std::fs::write(&tmp, lines(&state.snapshot()))?;
    std::fs::rename(&tmp, path)?;
    Ok(state)
}

fn lines(events: &[Value]) -> String {
    events.iter().map(|e| format!("{e}\n")).collect()
}

fn failed(err: impl std::fmt::Display) -> String {
    format!("a2a journal: {err}")
}

impl Broker {
    /// The broker whose journal is in `dir`, with everything it held before.
    pub async fn open(dir: PathBuf) -> Result<Broker, String> {
        let path = dir.join("journal.jsonl");
        let read = path.clone();
        let state = tokio::task::spawn_blocking(move || replay(&read)).await.map_err(failed)?.map_err(failed)?;
        Ok(Broker { path, state: Mutex::new(state) })
    }

    /// Journal first, then the change: a failed write changes nothing.
    async fn commit(&self, state: &mut State, events: Vec<Value>) -> Result<(), String> {
        let (path, text) = (self.path.clone(), lines(&events));
        tokio::task::spawn_blocking(move || append(&path, &text)).await.map_err(failed)?.map_err(failed)?;
        events.iter().for_each(|e| state.apply(e));
        for e in events.iter().filter(|e| e["op"] == "enqueue") {
            super::deliver::kick(e["e"]["receiver_conv_id"].as_str().unwrap_or_default());
        }
        Ok(())
    }

    /// `send`. Err is the refusal the sender reads.
    pub async fn send(&self, teams: &Teams, msg: Send<'_>, now: f64) -> Result<Value, String> {
        let Send { sender, receiver, body, expect_reply, response_id, id, urgent } = msg;
        if expect_reply && !response_id.is_empty() {
            return Err("pass either expect_reply=true OR response_id (a reply), not both".into());
        }
        let mut state = self.state.lock().await;
        if let Some(first) = state.ids.get(id).filter(|_| !id.is_empty()) {
            return Ok(first.clone());
        }
        let needs_action = !response_id.is_empty() && teams.answer_needs_action(sender, receiver);
        let leads = teams.leads_receiver(sender, receiver);
        let fyi = !expect_reply && response_id.is_empty() && !leads;
        if response_id.is_empty() {
            let log = state.sent.get(sender).cloned().unwrap_or_default();
            drop(state);
            if let Some(held) = held_back(&log, receiver, body, !leads && teams.teammates(sender, receiver), now) {
                return Ok(held);
            }
            state = self.state.lock().await;
        }
        let mut events = Vec::new();
        let (mut reply_to, mut late, mut closing) = (response_id.to_string(), false, false);
        if !reply_to.is_empty() {
            let answers_report = state.reports.get(sender).into_iter().flatten().any(|r| r.envelope.response_id == reply_to && r.envelope.sender_conv_id == receiver);
            match state.threads.iter().find(|t| t.response_id == reply_to) {
                // The answer to a redelivered report whose thread already closed: plain, and
                // it counts, or the report comes back every half minute forever.
                None if answers_report => reply_to.clear(),
                None if state.closed.get(&reply_to).is_some_and(|(s, r, _)| s == receiver && r == sender) => {
                    events.push(json!({"op": "late", "rid": reply_to}));
                    reply_to.clear();
                    late = true;
                }
                None => return Err("response_id is not open; reply was not delivered".into()),
                Some(t) if (sender, receiver) == (t.receiver_conv_id.as_str(), t.sender_conv_id.as_str()) => {
                    events.push(json!({"op": "close", "rid": reply_to, "unanswered": false, "at": now}));
                    closing = true;
                }
                Some(t) if (sender, receiver) != (t.sender_conv_id.as_str(), t.receiver_conv_id.as_str()) => {
                    return Err("response_id participants do not match; message was not delivered".into());
                }
                Some(_) => {}
            }
        }
        let rid = if !expect_reply {
            String::new()
        } else if let Some(open) = state.find_thread(sender, receiver) {
            open.response_id.clone()
        } else {
            let rid = new_id(12);
            events.push(json!({"op": "open", "rid": rid, "sender": sender, "receiver": receiver, "at": now, "deliver_result": false}));
            rid
        };
        let mut out = json!({"response_id": rid, "closed_thread": closing, "queued_for": receiver});
        if late {
            out["note"] = json!("That request had already closed; your answer was delivered as a plain message.");
        }
        let id = if id.is_empty() { new_id(12) } else { id.to_string() };
        let e = Envelope {
            id,
            sender_conv_id: sender.into(),
            receiver_conv_id: receiver.into(),
            body: body.into(),
            response_id: if expect_reply { rid } else { reply_to },
            is_notice: false,
            enqueued_at: now,
            is_report: closing && needs_action,
            fyi,
            redelivery: false,
            urgent,
        };
        events.push(json!({"op": "enqueue", "e": e.to_json(), "out": out}));
        // Writing to the member acts on what it reported.
        if state.has_report(sender, receiver) {
            events.push(json!({"op": "ack_reports", "lead": sender, "member": receiver}));
        }
        events.push(json!({"op": "sent", "sender": sender, "at": now, "receiver": receiver, "key": text_key(body)}));
        self.commit(&mut state, events).await?;
        Ok(out)
    }

    /// `send_notice`: a note from Ducky itself, never held back.
    pub async fn notice(&self, sender: &str, receiver: &str, body: &str, now: f64) -> Result<String, String> {
        let e = Envelope { id: new_id(12), sender_conv_id: sender.into(), receiver_conv_id: receiver.into(), body: body.into(), response_id: String::new(), is_notice: true, enqueued_at: now, is_report: false, fyi: false, redelivery: false, urgent: false };
        let id = e.id.clone();
        let mut state = self.state.lock().await;
        self.commit(&mut state, vec![json!({"op": "enqueue", "e": e.to_json(), "out": null})]).await?;
        Ok(id)
    }

    /// `open_thread`: idempotent per sender → receiver pair; `response_id` names a new one.
    pub async fn open_thread(&self, sender: &str, receiver: &str, response_id: &str, deliver_result: bool, now: f64) -> Result<String, String> {
        let mut state = self.state.lock().await;
        if let Some(open) = state.find_thread(sender, receiver).cloned() {
            if deliver_result && !open.deliver_result {
                self.commit(&mut state, vec![json!({"op": "result", "rid": open.response_id})]).await?;
            }
            return Ok(open.response_id);
        }
        let rid = if response_id.is_empty() { new_id(12) } else { response_id.to_string() };
        self.commit(&mut state, vec![json!({"op": "open", "rid": rid, "sender": sender, "receiver": receiver, "at": now, "deliver_result": deliver_result})]).await?;
        Ok(rid)
    }

    /// `close_thread`: an unanswered one still takes its late answer, once, for a day.
    pub async fn close_thread(&self, response_id: &str, unanswered: bool, now: f64) -> Result<Option<Thread>, String> {
        let mut state = self.state.lock().await;
        let Some(thread) = state.threads.iter().find(|t| t.response_id == response_id).cloned() else { return Ok(None) };
        self.commit(&mut state, vec![json!({"op": "close", "rid": response_id, "unanswered": unanswered, "at": now})]).await?;
        Ok(Some(thread))
    }

    pub async fn open_threads_for(&self, receiver: &str) -> Vec<Thread> {
        self.state.lock().await.threads.iter().filter(|t| t.receiver_conv_id == receiver).cloned().collect()
    }

    /// The receiver's mail not yet acknowledged, oldest first.
    pub async fn pending(&self, receiver: &str) -> Vec<Envelope> {
        self.state.lock().await.inbox.get(receiver).cloned().unwrap_or_default()
    }

    /// The chats with mail not yet acknowledged.
    pub async fn waiting_receivers(&self) -> Vec<String> {
        self.state.lock().await.inbox.iter().filter(|(_, q)| !q.is_empty()).map(|(k, _)| k.clone()).collect()
    }

    /// The receiver has the mail: it leaves the inbox for the re-readable ring. Unknown
    /// or already acknowledged ids change nothing.
    pub async fn ack(&self, receiver: &str, ids: &[String]) -> Result<(), String> {
        self.ack_at(receiver, ids, crate::store::now()).await
    }

    /// [`Broker::ack`] at `now`: a report taken then waits [`REPORT_RETRY_S`] from it.
    pub async fn ack_at(&self, receiver: &str, ids: &[String], now: f64) -> Result<(), String> {
        let mut state = self.state.lock().await;
        let known: Vec<&String> = ids.iter().filter(|id| state.inbox.get(receiver).is_some_and(|q| q.iter().any(|e| &e.id == *id))).collect();
        if known.is_empty() {
            return Ok(());
        }
        let event = json!({"op": "ack", "receiver": receiver, "ids": known, "at": now});
        self.commit(&mut state, vec![event]).await
    }

    /// Deleted chats' mail, read and unread, goes with them: up to [`RING_MAX`] whole letters a
    /// chat stayed in memory and in the journal for good. What they wrote to others stays.
    pub async fn forget(&self, chats: &[String]) -> Result<(), String> {
        let mut state = self.state.lock().await;
        if !chats.iter().any(|id| state.holds(id)) {
            return Ok(());
        }
        self.commit(&mut state, vec![json!({"op": "forget", "chats": chats})]).await
    }

    /// `read_inbox`: the recent mail, delivered and waiting.
    pub async fn read_inbox(&self, conv_id: &str) -> Vec<Value> {
        let state = self.state.lock().await;
        let ring = state.ring.get(conv_id).into_iter().flatten();
        let row = |e: &Envelope| json!({"from": e.sender_conv_id, "response_id": e.response_id, "is_notice": e.is_notice, "enqueued_at": e.enqueued_at, "body": e.body, "status": "received"});
        ring.chain(state.inbox.get(conv_id).into_iter().flatten()).map(row).collect()
    }

    /// `unanswered_reports`: the reports `lead` took and has not acted on.
    pub async fn unanswered_reports(&self, lead: &str) -> Vec<Value> {
        let state = self.state.lock().await;
        state.reports.get(lead).into_iter().flatten().map(report_row).collect()
    }

    /// `acknowledge_reports`: `lead` acted on what `member` reported.
    pub async fn acknowledge_reports(&self, lead: &str, member: &str) -> Result<(), String> {
        let mut state = self.state.lock().await;
        if !state.has_report(lead, member) {
            return Ok(());
        }
        self.commit(&mut state, vec![json!({"op": "ack_reports", "lead": lead, "member": member})]).await
    }

    /// `_retry_reports` for every lead with reports, skipping each one `busy` names (a turn
    /// running, waiting for its seat, or stopped by the person): it is never interrupted.
    /// A report taken [`REPORT_RETRY_S`] ago and not acted on goes back in the inbox; one
    /// already redelivered [`REPORT_TRIES`] times is given up instead. Gives, per lead, the
    /// reports given up now, for the owner's one notice; the journal keeps the count, so a
    /// restart never adds a try.
    pub async fn retry_reports(&self, now: f64, busy: impl Fn(&str) -> bool) -> Result<Vec<(String, Vec<Value>)>, String> {
        let mut state = self.state.lock().await;
        let (mut events, mut given_up) = (Vec::new(), Vec::new());
        let mut leads: Vec<String> = state.reports.keys().filter(|lead| !busy(lead.as_str())).cloned().collect();
        leads.sort();
        for lead in leads {
            let queued: Vec<String> = state.inbox.get(&lead).into_iter().flatten().filter(|e| e.redelivery).map(|e| e.response_id.clone()).collect();
            let mut spent = Vec::new();
            for r in state.reports.get(&lead).into_iter().flatten().filter(|r| !queued.contains(&r.envelope.response_id)) {
                if r.redeliveries >= REPORT_TRIES {
                    events.push(json!({"op": "report_done", "lead": lead, "rid": r.envelope.response_id}));
                    spent.push(report_row(r));
                } else if now - r.taken_at >= REPORT_RETRY_S {
                    let e = Envelope { id: new_id(12), enqueued_at: now, is_report: true, redelivery: true, is_notice: false, fyi: false, ..r.envelope.clone() };
                    events.push(json!({"op": "enqueue", "e": e.to_json(), "out": null}));
                }
            }
            if !spent.is_empty() {
                given_up.push((lead, spent));
            }
        }
        if !events.is_empty() {
            self.commit(&mut state, events).await?;
        }
        Ok(given_up)
    }

    /// `stats`: the mail waiting, the open requests and the reports not acted on.
    pub async fn stats(&self) -> Value {
        let state = self.state.lock().await;
        let queued: serde_json::Map<String, Value> = state.inbox.iter().filter(|(_, q)| !q.is_empty()).map(|(k, q)| (k.clone(), json!(q.len()))).collect();
        let reports: serde_json::Map<String, Value> = state.reports.iter().map(|(lead, rs)| (lead.clone(), rs.iter().map(report_row).collect())).collect();
        let threads: Vec<Value> = state.threads.iter().map(Thread::to_json).collect();
        json!({"unanswered_reports": reports, "held": {}, "stopped": [], "cooldowns": {}, "queued": queued, "open_threads": threads})
    }

    /// `_fyi_wait`: seconds an inbox of nothing but FYIs still waits for more (0 = now).
    pub async fn fyi_wait(&self, conv_id: &str, now: f64) -> f64 {
        let state = self.state.lock().await;
        let queue = state.inbox.get(conv_id).map(Vec::as_slice).unwrap_or_default();
        if queue.is_empty() || !queue.iter().all(|e| e.fyi) {
            return 0.0;
        }
        let newest = queue.iter().map(|e| e.enqueued_at).fold(f64::MIN, f64::max);
        let oldest = queue.iter().map(|e| e.enqueued_at).fold(f64::MAX, f64::min);
        ((newest + FYI_BUNDLE_S).min(oldest + FYI_MAX_WAIT_S) - now).max(0.0)
    }
}

static BROKERS: LazyLock<Mutex<HashMap<PathBuf, Arc<Broker>>>> = LazyLock::new(Default::default);

/// The account's broker, opened once per data folder.
pub async fn shared(api: &crate::api::Api) -> Result<Arc<Broker>, String> {
    let dir = api.repos.data_dir().join("a2a");
    let mut open = BROKERS.lock().await;
    if let Some(broker) = open.get(&dir) {
        return Ok(Arc::clone(broker));
    }
    let broker = Arc::new(Broker::open(dir.clone()).await?);
    open.insert(dir, Arc::clone(&broker));
    // Mail left waiting before a restart goes out now.
    for receiver in broker.waiting_receivers().await {
        super::deliver::kick(&receiver);
    }
    Ok(broker)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn temp() -> PathBuf {
        std::env::temp_dir().join(format!("ducky-a2a-{}", crate::api::uuid4()))
    }

    fn msg<'a>(sender: &'a str, receiver: &'a str, body: &'a str) -> Send<'a> {
        Send { sender, receiver, body, expect_reply: false, response_id: "", id: "", urgent: false }
    }

    #[tokio::test]
    async fn twenty_agents_and_a_thousand_messages_lose_none_and_repeat_none() {
        let broker = Arc::new(Broker::open(temp()).await.unwrap());
        let agents: Vec<String> = (0..20).map(|i| format!("agent-{i}")).collect();
        let mut tasks = Vec::new();
        for (i, me) in agents.iter().enumerate() {
            let (broker, agents, me) = (Arc::clone(&broker), agents.clone(), me.clone());
            tasks.push(tokio::spawn(async move {
                let mut got = Vec::new();
                for k in 0..50 {
                    let to = &agents[(i + 1 + k % 19) % 20];
                    let body = format!("{me} message {k}");
                    let out = broker.send(&Teams::default(), msg(&me, to, &body), 1000.0 + k as f64).await.unwrap();
                    assert_eq!(out["queued_for"], json!(to));
                    // Drain while others still send; an ack that races a new message keeps it.
                    let mine = broker.pending(&me).await;
                    let ids: Vec<String> = mine.iter().map(|e| e.id.clone()).collect();
                    broker.ack(&me, &ids).await.unwrap();
                    got.extend(ids);
                }
                (me, got)
            }));
        }
        let mut seen = HashSet::new();
        let mut total = 0;
        let mut drained = Vec::new();
        for task in tasks {
            drained.push(task.await.unwrap());
        }
        for (me, mut got) in drained {
            let rest: Vec<String> = broker.pending(&me).await.into_iter().map(|e| e.id).collect();
            broker.ack(&me, &rest).await.unwrap();
            got.extend(rest);
            total += got.len();
            seen.extend(got);
        }
        assert_eq!((total, seen.len()), (1000, 1000));
        for me in &agents {
            assert!(broker.pending(me).await.is_empty());
        }
    }

    #[tokio::test]
    async fn run_notices_to_a_chat_that_never_takes_its_mail_stay_capped() {
        let dir = temp();
        let broker = Broker::open(dir.clone()).await.unwrap();
        broker.send(&Teams::default(), msg("a", "b", "a real message"), 1.0).await.unwrap();
        broker.notice("lead", "b", "a member's result", 1.5).await.unwrap();
        for k in 0..(RUN_NOTICES_MAX * 3) {
            broker.notice(&format!("terminal:t{k}"), "b", &format!("run {k} finished"), 2.0 + k as f64).await.unwrap();
        }
        let check = |waiting: Vec<Envelope>| {
            assert_eq!(waiting.iter().filter(|e| run_notice(e)).count(), RUN_NOTICES_MAX);
            assert_eq!((waiting[0].body.as_str(), waiting[1].body.as_str()), ("a real message", "a member's result"));
            assert_eq!(waiting[2].body, format!("run {} finished", RUN_NOTICES_MAX * 2));
            assert_eq!(waiting.last().unwrap().body, format!("run {} finished", RUN_NOTICES_MAX * 3 - 1));
        };
        check(broker.pending("b").await);
        assert_eq!(broker.read_inbox("b").await.len(), RUN_NOTICES_MAX + 2 + RING_MAX);
        drop(broker);
        // The journal's replay keeps the same cap.
        let broker = Broker::open(dir).await.unwrap();
        check(broker.pending("b").await);
    }

    #[tokio::test]
    async fn a_deleted_chats_mail_goes_with_it_and_stays_gone_after_a_restart() {
        let dir = temp();
        let broker = Broker::open(dir.clone()).await.unwrap();
        let teams = Teams::default();
        for k in 0..6 {
            broker.send(&teams, msg("a", "gone", &format!("note {k}")), 1.0).await.unwrap();
        }
        let read: Vec<String> = broker.pending("gone").await.iter().take(4).map(|e| e.id.clone()).collect();
        broker.ack("gone", &read).await.unwrap();
        broker.send(&teams, msg("gone", "a", "my last words"), 2.0).await.unwrap();
        broker.send(&teams, Send { expect_reply: true, ..msg("a", "gone", "question?") }, 3.0).await.unwrap();
        broker.send(&teams, msg("a", "b", "for b"), 4.0).await.unwrap();
        assert_eq!(broker.read_inbox("gone").await.len(), 7);

        broker.forget(&["gone".to_string(), "never-wrote".to_string()]).await.unwrap();
        drop(broker);
        for broker in [Broker::open(dir.clone()).await.unwrap(), Broker::open(dir.clone()).await.unwrap()] {
            assert!(!broker.state.lock().await.holds("gone"));
            assert!(broker.read_inbox("gone").await.is_empty());
            assert_eq!(broker.pending("a").await[0].body, "my last words");
            assert_eq!(broker.pending("b").await[0].body, "for b");
        }
        // A chat with no mail writes nothing.
        let broker = Broker::open(dir.clone()).await.unwrap();
        let size = || std::fs::metadata(dir.join("journal.jsonl")).unwrap().len();
        let before = size();
        broker.forget(&["gone".to_string()]).await.unwrap();
        assert_eq!(size(), before);
    }

    #[tokio::test]
    async fn sent_texts_are_kept_only_while_a_repeat_is_refused() {
        let broker = Broker::open(temp()).await.unwrap();
        let teams = Teams::default();
        broker.send(&teams, msg("a", "b", "early"), 0.0).await.unwrap();
        broker.send(&teams, msg("c", "b", "later"), REPEAT_WINDOW_S - 1.0).await.unwrap();
        assert_eq!(broker.send(&teams, msg("a", "b", "early"), REPEAT_WINDOW_S).await.unwrap()["not_sent"], "repeat");
        broker.send(&teams, msg("c", "b", "much later"), REPEAT_WINDOW_S + 1.0).await.unwrap();
        let state = broker.state.lock().await;
        assert_eq!((state.sent.contains_key("a"), state.sent["c"].len()), (false, 2));
    }

    #[tokio::test]
    async fn a_restart_keeps_unacknowledged_mail_threads_and_ids() {
        let dir = temp();
        let broker = Broker::open(dir.clone()).await.unwrap();
        let teams = Teams::default();
        for k in 0..10 {
            broker.send(&teams, msg("a", "b", &format!("note {k}")), 1.0).await.unwrap();
        }
        let ask = broker.send(&teams, Send { expect_reply: true, id: "retry-1", ..msg("a", "b", "question?") }, 2.0).await.unwrap();
        let rid = ask["response_id"].as_str().unwrap().to_string();
        assert_eq!(rid.len(), 12);
        let first: Vec<String> = broker.pending("b").await.iter().take(4).map(|e| e.id.clone()).collect();
        broker.ack("b", &first).await.unwrap();
        let before = broker.pending("b").await;
        drop(broker);
        // A torn last line from a crash mid-write is skipped.
        append(&dir.join("journal.jsonl"), "{\"op\": \"enq").unwrap();

        let broker = Broker::open(dir.clone()).await.unwrap();
        assert_eq!(broker.pending("b").await, before);
        assert_eq!(broker.read_inbox("b").await.len(), 11);
        // The retry gives the first answer and queues nothing.
        let again = broker.send(&teams, Send { expect_reply: true, id: "retry-1", ..msg("a", "b", "question?") }, 3.0).await.unwrap();
        assert_eq!((again, broker.pending("b").await.len()), (ask, 7));
        // The thread opened before the restart takes its answer and closes.
        let reply = broker.send(&teams, Send { response_id: &rid, ..msg("b", "a", "answer") }, 4.0).await.unwrap();
        assert_eq!(reply["closed_thread"], true);
        assert_eq!(broker.pending("a").await[0].response_id, rid);
        assert!(broker.open_threads_for("b").await.is_empty());
        drop(broker);
        let broker = Broker::open(dir).await.unwrap();
        assert_eq!(broker.pending("a").await.len(), 1);
    }

    #[tokio::test]
    async fn replies_repeats_and_bursts_are_refused_as_python_does() {
        let broker = Broker::open(temp()).await.unwrap();
        let none = Teams::default();
        let both = Send { expect_reply: true, response_id: "x", ..msg("a", "b", "hi") };
        assert_eq!(broker.send(&none, both, 0.0).await.unwrap_err(), "pass either expect_reply=true OR response_id (a reply), not both");
        let unknown = Send { response_id: "nope", ..msg("a", "b", "hi") };
        assert_eq!(broker.send(&none, unknown, 0.0).await.unwrap_err(), "response_id is not open; reply was not delivered");
        let rid = broker.send(&none, Send { expect_reply: true, ..msg("a", "b", "q1") }, 0.0).await.unwrap()["response_id"].as_str().unwrap().to_string();
        // Idempotent per pair.
        let same = broker.send(&none, Send { expect_reply: true, ..msg("a", "b", "q2") }, 0.0).await.unwrap();
        assert_eq!(same["response_id"], json!(rid));
        let stranger = Send { response_id: &rid, ..msg("c", "b", "hi") };
        assert_eq!(broker.send(&none, stranger, 0.0).await.unwrap_err(), "response_id participants do not match; message was not delivered");
        // A follow-up the same way keeps it open; the answer closes it.
        let follow = broker.send(&none, Send { response_id: &rid, ..msg("a", "b", "more") }, 0.0).await.unwrap();
        assert_eq!(follow["closed_thread"], false);
        // Closed unanswered: the late answer is delivered once, plainly.
        broker.close_thread(&rid, true, 10.0).await.unwrap();
        let late = broker.send(&none, Send { response_id: &rid, ..msg("b", "a", "done") }, 11.0).await.unwrap();
        assert_eq!(late["note"], "That request had already closed; your answer was delivered as a plain message.");
        assert_eq!(broker.pending("a").await[0].response_id, "");
        let twice = Send { response_id: &rid, ..msg("b", "a", "done again") };
        assert_eq!(broker.send(&none, twice, 12.0).await.unwrap_err(), "response_id is not open; reply was not delivered");

        let repeat = broker.send(&none, msg("a", "b", "  Q1  "), 130.0).await.unwrap();
        assert_eq!(repeat, json!({"response_id": "", "queued_for": "", "not_sent": "repeat", "note": "Not sent: you sent this to them 2 min ago and it was delivered. Don't send it again; send only what is new."}));
        assert!(broker.send(&none, msg("a", "b", "q1"), 0.0 + REPEAT_WINDOW_S + 1.0).await.unwrap()["queued_for"] == "b");

        let team = Teams::from_chats(&[json!({"id": "g", "is_group": true, "leader_conv_id": "lead", "group_members": [{"member_conv_id": "m1"}, {"member_conv_id": "m2"}]})]);
        for k in 0..4 {
            broker.send(&team, msg("m1", "m2", &format!("step {k}")), 100.0).await.unwrap();
        }
        let burst = broker.send(&team, msg("m1", "m2", "step 4"), 101.0).await.unwrap();
        assert_eq!(burst["not_sent"], "too_many");
        assert_eq!(burst["note"], "Not sent: you already sent 4 messages in the last 5 minutes. Put this in your final reply instead (your lead reads it), and send teammates only finished results or a real blocker.");
        for k in 0..6 {
            broker.send(&team, msg("lead", "m1", &format!("task {k}")), 100.0).await.unwrap();
        }
        assert!(broker.pending("m1").await.iter().all(|e| !e.fyi));
        assert!(broker.pending("m2").await.iter().all(|e| e.fyi));
    }

    #[tokio::test]
    async fn a_report_waits_for_its_lead_to_act_and_survives_a_restart() {
        let dir = temp();
        let broker = Broker::open(dir.clone()).await.unwrap();
        let team = Teams::from_chats(&[json!({"id": "g", "is_group": true, "leader_conv_id": "lead", "group_members": [{"member_conv_id": "m1"}]})]);
        let ask = broker.send(&team, Send { expect_reply: true, ..msg("lead", "m1", "build it") }, 1.0).await.unwrap();
        let rid = ask["response_id"].as_str().unwrap().to_string();
        broker.send(&team, Send { response_id: &rid, ..msg("m1", "lead", "built") }, 2.0).await.unwrap();
        let mail: Vec<String> = broker.pending("lead").await.iter().map(|e| e.id.clone()).collect();
        assert!(broker.pending("lead").await[0].is_report);
        broker.ack_at("lead", &mail, 2.0).await.unwrap();
        assert_eq!(broker.unanswered_reports("lead").await, vec![json!({"response_id": rid, "from": "m1", "body": "built", "redeliveries": 0})]);
        // Queued once, however often the timer fires; taking it again counts it.
        broker.retry_reports(32.0, |_| false).await.unwrap();
        broker.retry_reports(62.0, |_| false).await.unwrap();
        let again: Vec<String> = broker.pending("lead").await.iter().map(|e| e.id.clone()).collect();
        assert_eq!(again.len(), 1);
        broker.ack_at("lead", &again, 63.0).await.unwrap();
        drop(broker);
        let broker = Broker::open(dir).await.unwrap();
        assert_eq!(broker.unanswered_reports("lead").await[0]["redeliveries"], 1);
        // The lead's answer on the closed thread is delivered plainly and acts on it.
        let answer = broker.send(&team, Send { response_id: &rid, ..msg("lead", "m1", "thanks") }, 70.0).await.unwrap();
        assert_eq!(answer["queued_for"], "m1");
        assert!(broker.unanswered_reports("lead").await.is_empty());
        broker.acknowledge_reports("lead", "m1").await.unwrap();
    }

    async fn take(broker: &Broker, lead: &str, at: f64) {
        let ids: Vec<String> = broker.pending(lead).await.iter().map(|e| e.id.clone()).collect();
        broker.ack_at(lead, &ids, at).await.unwrap();
    }

    /// The lead `lead` asked `m1`, and m1's answer (a report) is in the lead's inbox.
    async fn reported(broker: &Broker, team: &Teams) -> String {
        let ask = broker.send(team, Send { expect_reply: true, ..msg("lead", "m1", "build it") }, 1.0).await.unwrap();
        let rid = ask["response_id"].as_str().unwrap().to_string();
        broker.send(team, Send { response_id: &rid, ..msg("m1", "lead", "built") }, 2.0).await.unwrap();
        assert!(broker.pending("lead").await[0].is_report);
        rid
    }

    #[tokio::test]
    async fn an_ignored_report_goes_out_again_three_times_then_the_owner_is_told_once() {
        let dir = temp();
        let mut broker = Broker::open(dir.clone()).await.unwrap();
        let team = Teams::from_chats(&[json!({"id": "g", "is_group": true, "leader_conv_id": "lead", "group_members": [{"member_conv_id": "m1"}]})]);
        let rid = reported(&broker, &team).await;
        take(&broker, "lead", 10.0).await;
        let idle = |_: &str| false;
        // Too soon after the lead took it, and never while the lead works.
        assert!(broker.retry_reports(20.0, idle).await.unwrap().is_empty());
        assert!(broker.retry_reports(500.0, |lead| lead == "lead").await.unwrap().is_empty());
        assert!(broker.pending("lead").await.is_empty());
        let mut at = 40.0;
        for round in 1..=REPORT_TRIES {
            assert!(broker.retry_reports(at, idle).await.unwrap().is_empty());
            let again = broker.pending("lead").await;
            assert_eq!(again.len(), 1, "round {round}");
            assert!(again[0].redelivery && again[0].is_report && again[0].response_id == rid);
            // Queued once, however often the tick comes before the lead takes it.
            broker.retry_reports(at + 60.0, idle).await.unwrap();
            assert_eq!(broker.pending("lead").await.len(), 1);
            take(&broker, "lead", at + 61.0).await;
            assert_eq!(broker.unanswered_reports("lead").await[0]["redeliveries"], round);
            if round == 2 {
                // A restart keeps the count and when it was taken.
                drop(broker);
                broker = Broker::open(dir.clone()).await.unwrap();
                assert!(broker.retry_reports(at + 62.0, idle).await.unwrap().is_empty());
                assert!(broker.pending("lead").await.is_empty(), "taken 1 s ago: not due yet");
            }
            at += 100.0;
        }
        let told = broker.retry_reports(at, idle).await.unwrap();
        assert_eq!(told, vec![("lead".to_string(), vec![json!({"response_id": rid, "from": "m1", "body": "built", "redeliveries": 3})])]);
        assert!(broker.pending("lead").await.is_empty() && broker.unanswered_reports("lead").await.is_empty());
        assert!(broker.retry_reports(at + 1000.0, idle).await.unwrap().is_empty(), "one notice, no fourth try");
        drop(broker);
        let broker = Broker::open(dir).await.unwrap();
        assert!(broker.retry_reports(at + 2000.0, idle).await.unwrap().is_empty());
        assert!(broker.pending("lead").await.is_empty() && broker.unanswered_reports("lead").await.is_empty());
    }

    #[tokio::test]
    async fn an_answer_from_outside_the_team_is_delivered_once() {
        // A lead asked a chat outside its team; the answer came back three times as a report.
        let broker = Broker::open(temp()).await.unwrap();
        let team = Teams::from_chats(&[json!({"id": "g", "is_group": true, "leader_conv_id": "lead", "group_members": [{"member_conv_id": "m1"}]})]);
        for (asker, answerer) in [("lead", "outsider"), ("outsider", "m1"), ("outsider", "outsider2")] {
            let ask = broker.send(&team, Send { expect_reply: true, ..msg(asker, answerer, "which port is free?") }, 1.0).await.unwrap();
            let rid = ask["response_id"].as_str().unwrap().to_string();
            let answer = broker.send(&team, Send { response_id: &rid, ..msg(answerer, asker, "port 8080") }, 2.0).await.unwrap();
            assert_eq!(answer["closed_thread"], true);
            let mail: Vec<Envelope> = broker.pending(asker).await.into_iter().filter(|e| e.body == "port 8080").collect();
            assert!(mail.len() == 1 && !mail[0].is_report, "{asker} asked {answerer}");
            take(&broker, asker, 3.0).await;
            assert!(broker.unanswered_reports(asker).await.is_empty());
            assert!(broker.retry_reports(1000.0, |_| false).await.unwrap().is_empty());
            assert!(broker.pending(asker).await.is_empty(), "{asker} asked {answerer}: the answer came again");
        }
        // A member's report to its lead still comes back until the lead acts.
        let rid = reported(&broker, &team).await;
        take(&broker, "lead", 1010.0).await;
        broker.retry_reports(1050.0, |_| false).await.unwrap();
        let again = broker.pending("lead").await;
        assert!(again.len() == 1 && again[0].redelivery && again[0].response_id == rid);
    }

    #[tokio::test]
    async fn a_report_the_lead_acted_on_is_not_sent_again() {
        let broker = Broker::open(temp()).await.unwrap();
        let team = Teams::from_chats(&[json!({"id": "g", "is_group": true, "leader_conv_id": "lead", "group_members": [{"member_conv_id": "m1"}]})]);
        reported(&broker, &team).await;
        take(&broker, "lead", 10.0).await;
        broker.send(&team, msg("lead", "m1", "next: test it"), 20.0).await.unwrap();
        assert!(broker.retry_reports(1000.0, |_| false).await.unwrap().is_empty());
        assert!(broker.pending("lead").await.is_empty() && broker.unanswered_reports("lead").await.is_empty());
    }

    #[tokio::test]
    async fn mail_for_a_busy_chat_survives_a_restart_once() {
        // `deliver` leaves a busy receiver's mail unacknowledged: it is in the journal.
        let dir = temp();
        let broker = Broker::open(dir.clone()).await.unwrap();
        broker.send(&Teams::default(), Send { expect_reply: true, ..msg("lead", "busy", "do it") }, 1.0).await.unwrap();
        assert_eq!(broker.waiting_receivers().await, ["busy"]);
        drop(broker);
        let broker = Broker::open(dir).await.unwrap();
        assert_eq!(broker.waiting_receivers().await, ["busy"]);
        let mail = broker.pending("busy").await;
        assert_eq!(mail.len(), 1);
        broker.ack("busy", &[mail[0].id.clone()]).await.unwrap();
        assert!(broker.waiting_receivers().await.is_empty() && broker.pending("busy").await.is_empty());
    }

    #[tokio::test]
    async fn fyis_wait_to_be_bundled() {
        let broker = Broker::open(temp()).await.unwrap();
        broker.send(&Teams::default(), msg("a", "b", "fyi one"), 0.0).await.unwrap();
        broker.send(&Teams::default(), msg("a", "b", "fyi two"), 60.0).await.unwrap();
        assert_eq!(broker.fyi_wait("b", 70.0).await, 80.0);
        assert_eq!(broker.fyi_wait("b", 400.0).await, 0.0);
        broker.send(&Teams::default(), Send { expect_reply: true, ..msg("c", "b", "q") }, 70.0).await.unwrap();
        assert_eq!(broker.fyi_wait("b", 70.0).await, 0.0);
    }

    #[test]
    fn similarity_is_difflibs() {
        assert_eq!(ratio("abcd", "bcde"), 0.75);
        assert_eq!(ratio("", ""), 1.0);
        // Under 200 characters nothing is junk; from 200 on, the frequent characters are
        // (difflib's autojunk), so long near-copies can score low, as in Python.
        let long = "the quick brown fox jumps over the lazy dog ".repeat(4);
        assert_eq!(ratio(&long, &long.replacen("lazy", "lazy!", 1)), 352.0 / 353.0);
        assert_eq!(text_key("  A\n\tB  "), "a b");
    }
}
