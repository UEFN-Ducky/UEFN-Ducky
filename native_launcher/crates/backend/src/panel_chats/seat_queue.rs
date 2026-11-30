//! The line team-member turns start through (`seat_queue.py`): no cap unless the card's "Run
//! at once" sets one; first turns start in waves of [`WAVE_SIZE`] per [`WAVE_GAP_S`]; a
//! lagging app starts no more seats while one runs; a failed start is retried once, then the
//! lead hears of it; an admission slot whose chat has run no agent for [`STALE_S`] is freed.
//!
//! [`Line`] decides, the caller acts: each call answers the seats to start now ([`Drain`])
//! and the caller starts them, then calls [`Line::started`]. The admission slots and the
//! running agents come in through [`Slots`] (Hand-off: `api/health_admission.rs` — a
//! `pub fn held() -> Vec<String>` of its member slots, for the real `Slots`).
//!
//! ponytail: no lag-watch thread and no `restart` yet: the caller feeds [`Line::lag_sample`];
//! `restart` (a dead host's seat) needs the keeper's `run_message`.

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{json, Value};

pub const WAVE_SIZE: usize = 3;
pub const WAVE_GAP_S: f64 = 5.0;
pub const LAG_HOLD_MS: f64 = 500.0; // ponytail: one threshold for every PC
pub const STALE_S: f64 = 5.0;
pub const NO_CAP: i64 = 1_000_000;
const ENDED_OK: [&str; 4] = ["", "done", "completed", "finished"];

static START_FAILED: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)tools didn.t connect|(?:backend|agent) (?:start error|failed to start)|could not start").expect("start failed pattern"));

/// The turn ended before the agent really ran (its tools or its backend never came up).
pub fn start_failed(detail: &str) -> bool {
    START_FAILED.is_match(detail)
}

/// A hint for estimates only (one per two cores and per 2 GB of RAM, at least 2); never a cap.
pub fn pc_limit() -> i64 {
    let cores = std::thread::available_parallelism().map_or(4, |n| n.get()) as i64;
    let gb = crate::proc::memory().0 as f64 / (1u64 << 30) as f64;
    2.max((cores / 2).min((gb / 2.0) as i64))
}

/// Admission's member slots and which chats run an agent.
pub trait Slots {
    fn held(&self) -> Vec<String>;
    fn release(&mut self, conv: &str);
    fn agent_running(&self, conv: &str) -> bool;
}

/// What a call leaves to the caller: start these seats now, and call [`Line::next_wave`]
/// after `wait` seconds when it is above 0.
#[derive(Debug, Default, PartialEq)]
pub struct Drain {
    pub start: Vec<String>,
    pub wait: f64,
}

impl Drain {
    fn and(mut self, later: Drain) -> Drain {
        self.start.extend(later.start);
        self.wait = if self.wait > 0.0 { self.wait } else { later.wait };
        self
    }
}

#[derive(Default)]
pub struct Line {
    line: VecDeque<String>,
    /// Handed to its start, not yet holding an admission slot.
    starting: BTreeSet<String>,
    user_cap: Option<i64>,
    /// Seats whose first turn has started.
    seen: HashSet<String>,
    first_starts: VecDeque<f64>,
    wave_timer: bool,
    /// Seats that asked to start (the caller keeps each one's start, for the one retry).
    asked: HashSet<String>,
    retried: HashSet<String>,
    idle_since: HashMap<String, f64>,
    lag_ms: f64,
}

impl Line {
    pub fn limit(&self) -> i64 {
        self.user_cap.unwrap_or(NO_CAP)
    }

    pub fn lagging(&self) -> bool {
        self.lag_ms >= LAG_HOLD_MS
    }

    /// The running seats; frees admission slots left by turns that ended unseen.
    fn running(&mut self, slots: &mut dyn Slots, now: f64) -> BTreeSet<String> {
        let mut held: BTreeSet<String> = slots.held().into_iter().collect();
        for cid in held.clone().difference(&self.starting) {
            if slots.agent_running(cid) {
                self.idle_since.remove(cid);
            } else if now - *self.idle_since.entry(cid.clone()).or_insert(now) >= STALE_S {
                self.idle_since.remove(cid);
                slots.release(cid);
                held.remove(cid);
            }
        }
        self.idle_since.retain(|cid, _| held.contains(cid));
        held.extend(self.starting.iter().cloned());
        held
    }

    /// A lagging app starts no more seats while one already runs.
    fn room(&self, running: usize) -> bool {
        (running as i64) < self.limit() && !(running > 0 && self.lagging())
    }

    /// True while the seat runs a turn or waits in line.
    pub fn is_busy(&mut self, conv: &str, slots: &mut dyn Slots, now: f64) -> bool {
        self.running(slots, now).contains(conv) || self.line.iter().any(|c| c == conv)
    }

    pub fn is_starting(&self, conv: &str) -> bool {
        self.starting.contains(conv)
    }

    /// Start a member's turn under the cap: `started`, `queued` (it starts when a turn ends)
    /// or `busy` (already running or waiting: nothing added).
    pub fn request(&mut self, conv: &str, slots: &mut dyn Slots, now: f64) -> (&'static str, Drain) {
        if self.is_busy(conv, slots, now) {
            return ("busy", Drain::default());
        }
        self.asked.insert(conv.to_string());
        self.line.push_back(conv.to_string());
        let drain = self.drain(slots, now);
        (if self.line.iter().any(|c| c == conv) { "queued" } else { "started" }, drain)
    }

    /// The "Run at once" slider: an optional cap (0 / None = no cap). Answers the cap.
    pub fn set_run_at_once(&mut self, n: Option<i64>, slots: &mut dyn Slots, now: f64) -> (i64, Drain) {
        self.user_cap = n.filter(|n| *n != 0).map(|n| n.max(1));
        let drain = self.drain(slots, now);
        (self.limit(), drain)
    }

    /// Fold one late wake into the lag (rises at once, falls slowly); drains when it clears.
    pub fn lag_sample(&mut self, late_ms: f64, slots: &mut dyn Slots, now: f64) -> Drain {
        let was = self.lagging();
        self.lag_ms = if late_ms > self.lag_ms { late_ms } else { self.lag_ms * 0.8 + late_ms * 0.2 };
        if was && !self.lagging() {
            return self.drain(slots, now);
        }
        Drain::default()
    }

    /// Take the seat out of the line (Stop).
    pub fn drop_seat(&mut self, conv: &str) {
        self.line.retain(|c| c != conv);
    }

    /// A member's turn ended: free its place and start the next seats. `detail` is the
    /// turn's error or reply; a failed start is retried once (`.1` true), and the second
    /// failure in a row answers the lead's notice (`.2`).
    pub fn on_turn_end(&mut self, conv: &str, reason: &str, detail: &str, slots: &mut dyn Slots, now: f64) -> (Drain, bool, Option<String>) {
        let failed = start_failed(detail);
        let mut retry = false;
        self.starting.remove(conv);
        self.idle_since.remove(conv);
        if !failed {
            self.retried.remove(conv);
        } else {
            self.seen.remove(conv);
            if !self.retried.remove(conv) && self.asked.contains(conv) {
                self.retried.insert(conv.to_string());
                retry = true;
            }
        }
        if failed || !ENDED_OK.contains(&reason.to_lowercase().as_str()) {
            slots.release(conv); // cancelled / stopped / error: free the slot now
        }
        let mut drain = Drain::default();
        let mut notice = None;
        if retry {
            drain = self.request(conv, slots, now).1; // through the line: the cap and the waves still apply
        } else if failed {
            let detail: String = detail.trim().chars().take(300).collect();
            notice = Some(format!("Seat {conv} could not start its turn twice: {detail}\nRestart it, or recycle it with ducky_recycle_member."));
        }
        (drain.and(self.drain(slots, now)), retry, notice)
    }

    /// Start waiting seats, oldest first, while there is room.
    pub fn drain(&mut self, slots: &mut dyn Slots, now: f64) -> Drain {
        let mut running = self.running(slots, now).len();
        while self.first_starts.front().is_some_and(|at| now - at >= WAVE_GAP_S) {
            self.first_starts.pop_front();
        }
        let (mut start, mut wait) = (Vec::new(), 0.0);
        for conv in self.line.clone() {
            if !self.room(running) {
                break;
            }
            if !self.seen.contains(&conv) {
                if self.first_starts.len() >= WAVE_SIZE {
                    wait = WAVE_GAP_S - (now - self.first_starts[0]); // this wave is full: later seats may go
                    continue;
                }
                self.seen.insert(conv.clone());
                self.first_starts.push_back(now);
            }
            self.drop_seat(&conv);
            self.starting.insert(conv.clone());
            start.push(conv);
            running += 1;
        }
        if wait > 0.0 && !self.wave_timer {
            self.wave_timer = true;
        } else {
            wait = 0.0;
        }
        Drain { start, wait }
    }

    /// The wave timer fired.
    pub fn next_wave(&mut self, slots: &mut dyn Slots, now: f64) -> Drain {
        self.wave_timer = false;
        self.drain(slots, now)
    }

    /// The caller ran a seat's start: admission holds its slot now (`ok`), or the start
    /// failed and holds nothing.
    pub fn started(&mut self, conv: &str, ok: bool, slots: &mut dyn Slots, now: f64) -> Drain {
        self.starting.remove(conv);
        if !ok {
            slots.release(conv);
        }
        self.drain(slots, now)
    }

    /// For the team bar, card and Settings.
    pub fn status(&mut self, slots: &mut dyn Slots, now: f64, pc_limit: i64) -> Value {
        let (running, waiting) = (self.running(slots, now).len(), self.line.len());
        let held = self.lagging() && waiting > 0;
        let paused = if held { " · paused: app lagging" } else { "" };
        json!({"running": running, "waiting": waiting, "limit": self.limit(), "pc_limit": pc_limit,
               "held": held, "lag_ms": self.lag_ms.round_ties_even() as i64,
               "text": format!("{running} running · {waiting} waiting{paused}")})
    }
}

/// The parity probe's slots: a set of held chats and of chats running an agent.
#[derive(Default)]
struct Fake {
    held: BTreeSet<String>,
    agents: HashSet<String>,
}

impl Slots for Fake {
    fn held(&self) -> Vec<String> {
        self.held.iter().cloned().collect()
    }
    fn release(&mut self, conv: &str) {
        self.held.remove(conv);
    }
    fn agent_running(&self, conv: &str) -> bool {
        self.agents.contains(conv)
    }
}

/// Runs each started seat as `seat_queue._run` does inline: a start in `fail` raises, any
/// other takes its admission slot; depth first, as Python's nested drains.
fn run(line: &mut Line, fake: &mut Fake, drain: Drain, fail: &HashSet<String>, now: f64, log: &mut Vec<Value>) {
    if drain.wait > 0.0 {
        log.push(json!({"wait": drain.wait}));
    }
    for conv in drain.start {
        log.push(json!({"start": conv}));
        let ok = !fail.contains(&conv);
        if ok {
            fake.held.insert(conv.clone());
        }
        let next = line.started(&conv, ok, fake, now);
        run(line, fake, next, fail, now, log);
    }
}

/// The parity probe: `steps` (`{op, conv, at, ...}`) on a fresh line; each answers what it
/// returned and the seats it started, in order.
pub fn replay(steps: &Value, fail: &Value, pc_limit: i64) -> Vec<Value> {
    let (mut line, mut fake) = (Line::default(), Fake::default());
    let fail: HashSet<String> = fail.as_array().into_iter().flatten().filter_map(Value::as_str).map(String::from).collect();
    let s = |step: &Value, name: &str| step[name].as_str().unwrap_or_default().to_string();
    let mut out = Vec::new();
    for step in steps.as_array().into_iter().flatten() {
        let (conv, now) = (s(step, "conv"), step["at"].as_f64().unwrap_or(0.0));
        let mut log = Vec::new();
        let (answer, drain) = match step["op"].as_str().unwrap_or_default() {
            "request" => {
                let (got, drain) = line.request(&conv, &mut fake, now);
                (json!(got), drain)
            }
            "end" => {
                let (drain, _, notice) = line.on_turn_end(&conv, &s(step, "reason"), &s(step, "detail"), &mut fake, now);
                (json!(notice), drain)
            }
            "drop" => {
                line.drop_seat(&conv);
                (Value::Null, Drain::default())
            }
            "drain" => (Value::Null, line.drain(&mut fake, now)),
            "next_wave" => (Value::Null, line.next_wave(&mut fake, now)),
            "cap" => {
                let (cap, drain) = line.set_run_at_once(step["n"].as_i64(), &mut fake, now);
                (json!(cap), drain)
            }
            "lag" => (Value::Null, line.lag_sample(step["ms"].as_f64().unwrap_or(0.0), &mut fake, now)),
            "agent" => {
                if step["on"].as_bool().unwrap_or(false) {
                    fake.agents.insert(conv);
                } else {
                    fake.agents.remove(&conv);
                }
                (Value::Null, Drain::default())
            }
            "busy" => (json!(line.is_busy(&conv, &mut fake, now)), Drain::default()),
            "status" => (line.status(&mut fake, now, pc_limit), Drain::default()),
            other => (json!(format!("unknown op {other}")), Drain::default()),
        };
        run(&mut line, &mut fake, drain, &fail, now, &mut log);
        out.push(json!({"answer": answer, "log": log, "held": fake.held}));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_turns_start_in_waves_and_a_failed_start_is_retried_once() {
        let steps: Value = json!([
            {"op": "request", "conv": "a"}, {"op": "request", "conv": "b"}, {"op": "request", "conv": "c"},
            {"op": "request", "conv": "d"}, {"op": "next_wave", "at": 5.0},
            {"op": "end", "conv": "a", "detail": "Ducky's tools didn't connect", "at": 6.0},
            {"op": "end", "conv": "a", "detail": "Ducky's tools didn't connect", "at": 7.0},
        ]);
        let out = replay(&steps, &json!([]), 4);
        assert_eq!(out[2]["answer"], "started");
        assert_eq!(out[3]["answer"], "queued");
        assert_eq!(out[4]["log"], json!([{"start": "d"}]));
        assert_eq!(out[5]["log"], json!([{"start": "a"}]));
        assert!(out[6]["answer"].as_str().unwrap().starts_with("Seat a could not start its turn twice"));
    }
}
