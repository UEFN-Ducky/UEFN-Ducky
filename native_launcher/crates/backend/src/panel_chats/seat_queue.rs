//! The line team-member turns start through (`seat_queue.py`): no cap unless the card's "Run
//! at once" sets one, but seats on one small login (Claude Pro) run two at a time
//! ([`set_small`], `agent/teams/small_plan.rs`); first turns start in waves of [`WAVE_SIZE`] per [`WAVE_GAP_S`]; a
//! lagging app starts no more seats while one runs; a failed start is retried once, then the
//! lead hears of it; an admission slot whose chat has run no agent for [`STALE_S`] is freed.
//!
//! [`Line`] decides, the caller acts: each call answers the seats to start now ([`Drain`])
//! and the caller starts them, then calls [`Line::started`]. The admission slots and the
//! running agents come in through [`Slots`].
//!
//! The app's one line ([`start_seat`]): the keeper's wake of a team seat asks it, a run's end
//! ([`seat_turn_ended`]) and its own timer (the next wave, the lag watch) drain it, and the
//! card's "Run at once" sets its cap ([`set_cap`]). A chat the person writes to never waits
//! here. Its slots are the seats it started, each held until its turn ends, and every member
//! turn admission holds (`api/health_admission.rs`), wherever it started.
//!
//! ponytail: no `restart` yet: a dead host's seat needs the keeper's `run_message`.

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use regex::Regex;
use serde_json::{json, Map, Value};

use crate::agent::teams::small_plan::AT_ONCE;
use crate::api::Api;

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
    /// Seat → the small login it runs as.
    small: HashMap<String, String>,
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

    /// A seat on a small login waits while [`AT_ONCE`] others of that login run; the person's
    /// own "Run at once" is the only cap once it is set.
    fn login_room(&self, conv: &str, running: &BTreeSet<String>) -> bool {
        let Some(login) = self.small.get(conv).filter(|_| self.user_cap.is_none()) else { return true };
        running.iter().filter(|other| self.small.get(*other) == Some(login)).count() < AT_ONCE
    }

    /// True while the seat runs a turn or waits in line.
    pub fn is_busy(&mut self, conv: &str, slots: &mut dyn Slots, now: f64) -> bool {
        self.running(slots, now).contains(conv) || self.line.iter().any(|c| c == conv)
    }

    pub fn is_starting(&self, conv: &str) -> bool {
        self.starting.contains(conv)
    }

    /// True while the seat waits in line (not yet started).
    pub fn is_waiting(&self, conv: &str) -> bool {
        self.line.iter().any(|c| c == conv)
    }

    /// The seats waiting in line, oldest first.
    pub fn waiting_seats(&self) -> Vec<String> {
        self.line.iter().cloned().collect()
    }

    /// The seat once asked this line to start it: a team seat, not a chat of the person's.
    pub fn knows(&self, conv: &str) -> bool {
        self.asked.contains(conv)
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
        let mut running = self.running(slots, now);
        while self.first_starts.front().is_some_and(|at| now - at >= WAVE_GAP_S) {
            self.first_starts.pop_front();
        }
        let (mut start, mut wait) = (Vec::new(), 0.0);
        for conv in self.line.clone() {
            if !self.room(running.len()) {
                break;
            }
            if !self.login_room(&conv, &running) {
                continue; // a seat on another login may go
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
            running.insert(conv.clone());
            start.push(conv);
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

// --------------------------------------------------------------------------- the app's line

/// How often the lag watch wakes, and every how many wakes it drains the line (a slot whose
/// turn ended unseen is freed after [`STALE_S`]: only a look at the line notices).
const WATCH_MS: u64 = 500;
const DRAIN_EVERY: u32 = 10;

/// The app's slots: the seats this line started, each held until its turn ends, and the member
/// turns admission holds; a seat's agent runs while its chat runs a turn.
struct Started {
    held: BTreeSet<String>,
    runs: fn(&str) -> bool,
    /// The member turns admission holds, and freeing one of them.
    admitted: fn() -> Vec<String>,
    free: fn(&str),
}

impl Default for Started {
    fn default() -> Self {
        Started {
            held: BTreeSet::new(),
            runs: |conv| crate::agent::turn::state::RUNS.is_running(conv),
            admitted: crate::api::health::admission::held,
            free: crate::api::health::admission::release,
        }
    }
}

impl Slots for Started {
    fn held(&self) -> Vec<String> {
        let mut held = self.held.clone();
        held.extend((self.admitted)());
        held.into_iter().collect()
    }
    fn release(&mut self, conv: &str) {
        self.held.remove(conv);
        (self.free)(conv);
    }
    fn agent_running(&self, conv: &str) -> bool {
        (self.runs)(conv)
    }
}

/// The line, its slots and the task each seat starts with (its newest).
#[derive(Default)]
struct Queue {
    line: Line,
    slots: Started,
    texts: HashMap<String, String>,
    /// Seats past their size limit: their start is a fresh one (`context_limit::start_fresh`),
    /// with this limit.
    fresh: HashMap<String, i64>,
}

static QUEUE: LazyLock<Mutex<Queue>> = LazyLock::new(Mutex::default);
static WATCHING: AtomicBool = AtomicBool::new(false);

fn lock(queue: &Mutex<Queue>) -> MutexGuard<'_, Queue> {
    queue.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn now() -> f64 {
    crate::store::now()
}

/// What the line does with an answer: start a seat's turn, and call back after a wait.
trait Hands {
    fn start(&mut self, conv: &str, text: &str);
    fn later(&mut self, wait: f64);
}

/// Starts what a call answered, in order, and the seats each start lets go after it.
fn carry(queue: &Mutex<Queue>, drain: Drain, now: f64, hands: &mut dyn Hands) {
    if drain.wait > 0.0 {
        hands.later(drain.wait);
    }
    let mut todo: VecDeque<String> = drain.start.into();
    while let Some(conv) = todo.pop_front() {
        let text = lock(queue).texts.get(&conv).cloned().unwrap_or_default();
        hands.start(&conv, &text);
        let next = {
            let mut guard = lock(queue);
            let q = &mut *guard;
            q.slots.held.insert(conv.clone());
            q.line.started(&conv, true, &mut q.slots, now)
        };
        if next.wait > 0.0 {
            hands.later(next.wait);
        }
        todo.extend(next.start);
    }
}

/// A team seat asks to start with `text`: "started" or "queued" (it waits in line, with its
/// newest task). A seat that already holds its place (running, or just ended) starts at once:
/// it is counted already, so the cap and the waves still hold.
fn ask(queue: &Mutex<Queue>, conv: &str, text: &str, now: f64, hands: &mut dyn Hands) -> &'static str {
    let (got, drain) = {
        let mut guard = lock(queue);
        let q = &mut *guard;
        q.texts.insert(conv.to_string(), text.to_string());
        if q.line.is_waiting(conv) {
            return "queued";
        }
        q.line.request(conv, &mut q.slots, now)
    };
    if got == "busy" {
        hands.start(conv, text);
        return "started";
    }
    carry(queue, drain, now, hands);
    got
}

/// A chat's run ended: a seat of the line frees its place now and the next seats go; a
/// failed start is retried once, and the second failure answers the lead's notice. A chat
/// the line never started answers None and changes nothing.
fn ended(queue: &Mutex<Queue>, conv: &str, reason: &str, detail: &str, now: f64, hands: &mut dyn Hands) -> Option<String> {
    let (drain, notice) = {
        let mut guard = lock(queue);
        let q = &mut *guard;
        if !q.line.knows(conv) {
            return None;
        }
        q.slots.held.remove(conv); // its turn has ended: the slot is free now, not after STALE_S
        let (drain, _, notice) = q.line.on_turn_end(conv, reason, detail, &mut q.slots, now);
        (drain, notice)
    };
    carry(queue, drain, now, hands);
    notice
}

/// The app's hands: a seat's turn on its own runner, a wave on a tokio timer.
struct Live;

impl Hands for Live {
    fn start(&mut self, conv: &str, text: &str) {
        let fresh = lock(&QUEUE).fresh.remove(conv);
        match (fresh, crate::bridge::island_host::app(), tokio::runtime::Handle::try_current()) {
            (Some(limit), Some(api), Ok(runtime)) => {
                let (api, conv, text) = (Arc::clone(api), conv.to_string(), text.to_string());
                runtime.spawn(async move {
                    super::context_limit::start_fresh(&api, &conv, &text, limit).await;
                });
            }
            _ => {
                crate::agent::turn::agents::start_chat(conv, text, "");
            }
        }
    }
    fn later(&mut self, wait: f64) {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else { return };
        runtime.spawn(async move {
            tokio::time::sleep(Duration::from_secs_f64(wait.max(0.05))).await;
            let drain = {
                let mut guard = lock(&QUEUE);
                let q = &mut *guard;
                q.line.next_wave(&mut q.slots, now())
            };
            carry(&QUEUE, drain, now(), &mut Live);
            told();
        });
    }
}

/// The line's state for the team bar and card (`{type: "seat_queue", running, waiting,
/// limit, held, text, waiting_seats}`): a seat that waits shows that it waits.
pub fn status_now() -> Value {
    let mut guard = lock(&QUEUE);
    let q = &mut *guard;
    let mut status = q.line.status(&mut q.slots, now(), pc_limit());
    status["type"] = json!("seat_queue");
    status["waiting_seats"] = json!(q.line.waiting_seats());
    status
}

fn told() {
    if let Some(api) = crate::bridge::island_host::app() {
        api.publish(vec![status_now()]);
    }
}

/// The lag watch, once per backend: each wake that comes late feeds [`Line::lag_sample`]
/// (a lagging app starts no more seats while one runs), and every [`DRAIN_EVERY`] wakes the
/// line is drained.
fn watch() {
    if WATCHING.swap(true, Ordering::SeqCst) {
        return;
    }
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        WATCHING.store(false, Ordering::SeqCst);
        return;
    };
    runtime.spawn(async {
        let gap = Duration::from_millis(WATCH_MS);
        let mut wakes: u32 = 0;
        loop {
            let at = Instant::now();
            tokio::time::sleep(gap).await;
            let late = at.elapsed().saturating_sub(gap).as_secs_f64() * 1000.0;
            wakes += 1;
            let look = wakes >= DRAIN_EVERY;
            if look {
                wakes = 0;
            }
            let drain = {
                let mut guard = lock(&QUEUE);
                let q = &mut *guard;
                let at = now();
                let drain = q.line.lag_sample(late, &mut q.slots, at);
                if look && !q.line.line.is_empty() { drain.and(q.line.drain(&mut q.slots, at)) } else { drain }
            };
            if !drain.start.is_empty() || drain.wait > 0.0 {
                carry(&QUEUE, drain, now(), &mut Live);
                told();
            }
        }
    });
}

/// The keeper's start of a team seat: "started", or "queued" while it waits in line.
pub fn start_seat(conv: &str, text: &str) -> &'static str {
    lock(&QUEUE).fresh.remove(conv);
    watch();
    let got = ask(&QUEUE, conv, text, now(), &mut Live);
    told();
    got
}

/// [`start_seat`] for a seat past its size limit: when its place comes, it writes a handoff,
/// gets a fresh session and starts `task` with that handoff.
pub fn start_seat_fresh(conv: &str, task: &str, limit: i64) -> &'static str {
    lock(&QUEUE).fresh.insert(conv.to_string(), limit);
    watch();
    let got = ask(&QUEUE, conv, task, now(), &mut Live);
    told();
    got
}

/// A chat's run ended (`reason` cancelled / error / done, `detail` the turn's error): a seat
/// of the line lets the next ones go. Some(notice) when its start failed twice.
pub fn seat_turn_ended(conv: &str, reason: &str, detail: &str) -> Option<String> {
    if !lock(&QUEUE).line.knows(conv) {
        return None; // a chat of the person's: nothing to tell
    }
    let notice = ended(&QUEUE, conv, reason, detail, now(), &mut Live);
    told();
    notice
}

/// The seats waiting in line: the keeper counts them as busy, not idle.
pub fn waiting_seats() -> Vec<String> {
    lock(&QUEUE).line.waiting_seats()
}

/// The seat leaves the line (the person's Stop, or the person wrote to it).
pub fn drop_waiting(conv: &str) {
    let dropped = {
        let mut q = lock(&QUEUE);
        let waiting = q.line.is_waiting(conv);
        q.line.drop_seat(conv);
        waiting
    };
    if dropped {
        told();
    }
}

/// The team seats on a small login, each with that login: the keeper says so on every pass.
pub fn set_small(seats: HashMap<String, String>) {
    lock(&QUEUE).line.small = seats;
}

/// "Run at once": the cap on seats running together (None / 0 = no cap); the seats it lets
/// go start now. Answers the cap.
pub fn set_cap(n: Option<i64>) -> i64 {
    let (cap, drain) = {
        let mut guard = lock(&QUEUE);
        let q = &mut *guard;
        q.line.set_run_at_once(n, &mut q.slots, now())
    };
    carry(&QUEUE, drain, now(), &mut Live);
    told();
    cap
}

/// `seat_queue_status`: the line's state.
pub(super) async fn status_method(_api: Arc<Api>, _args: Map<String, Value>) -> Result<Value, String> {
    Ok(status_now())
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

    /// A line whose started seats keep running (`seat_queue.py`'s test fixture).
    #[derive(Default)]
    struct T {
        line: Line,
        fake: Fake,
        log: Vec<Value>,
    }

    impl T {
        fn go(&mut self, drain: Drain, now: f64) {
            let from = self.log.len();
            run(&mut self.line, &mut self.fake, drain, &HashSet::new(), now, &mut self.log);
            let started: Vec<String> = self.log[from..].iter().filter_map(|r| r["start"].as_str().map(String::from)).collect();
            self.fake.agents.extend(started);
        }
        fn req(&mut self, conv: &str, now: f64) -> &'static str {
            let (got, drain) = self.line.request(conv, &mut self.fake, now);
            self.go(drain, now);
            got
        }
        fn end(&mut self, conv: &str, now: f64) {
            self.fake.held.remove(conv);
            self.fake.agents.remove(conv);
            let (drain, _, _) = self.line.on_turn_end(conv, "done", "", &mut self.fake, now);
            self.go(drain, now);
        }
        fn cap(&mut self, n: Option<i64>, now: f64) -> i64 {
            let (cap, drain) = self.line.set_run_at_once(n, &mut self.fake, now);
            self.go(drain, now);
            cap
        }
        fn lag(&mut self, ms: f64, now: f64) {
            let drain = self.line.lag_sample(ms, &mut self.fake, now);
            self.go(drain, now);
        }
        fn started(&self) -> Vec<String> {
            self.log.iter().filter_map(|r| r["start"].as_str().map(String::from)).collect()
        }
        fn waits(&self) -> Vec<f64> {
            self.log.iter().filter_map(|r| r["wait"].as_f64()).collect()
        }
    }

    fn names(range: std::ops::Range<usize>) -> Vec<String> {
        range.map(|i| format!("s{i}")).collect()
    }

    #[test]
    fn ten_seats_start_in_waves_of_three_five_seconds_apart() {
        let mut t = T::default();
        t.cap(Some(16), 0.0);
        let got: Vec<&str> = (0..10).map(|i| t.req(&format!("s{i}"), 0.0)).collect();
        assert_eq!(got, [vec!["started"; 3], vec!["queued"; 7]].concat());
        assert_eq!(t.started(), names(0..3));
        assert_eq!(t.waits(), [WAVE_GAP_S]); // one timer for the next wave
        let drain = t.line.drain(&mut t.fake, 2.0);
        t.go(drain, 2.0);
        assert_eq!(t.started().len(), 3); // still inside the 5 s gap
        let wave = t.line.next_wave(&mut t.fake, 5.0);
        t.go(wave, 5.0);
        assert_eq!(t.started(), names(0..6));
        for at in [10.0, 15.0] {
            let wave = t.line.next_wave(&mut t.fake, at);
            t.go(wave, at);
        }
        assert_eq!(t.started(), names(0..10));
        assert_eq!(t.line.status(&mut t.fake, 15.0, 4)["text"], "10 running · 0 waiting");
    }

    #[test]
    fn run_at_once_caps_the_seats_and_no_cap_starts_every_waiting_seat() {
        let mut t = T::default();
        assert_eq!(t.cap(Some(99), 0.0), 99); // any number, past any PC hint
        assert_eq!(t.cap(Some(2), 0.0), 2);
        let got: Vec<&str> = (0..3).map(|i| t.req(&format!("s{i}"), 0.0)).collect();
        assert_eq!(got, ["started", "started", "queued"]);
        assert_eq!(t.started(), names(0..2));
        assert_eq!(t.line.waiting_seats(), ["s2"]);
        assert_eq!(t.cap(Some(0), 0.0), NO_CAP); // Run at once with no cap: the waiting seat starts
        assert_eq!(t.started(), names(0..3));
        assert!(t.line.waiting_seats().is_empty());
    }

    #[test]
    fn two_seats_of_a_small_login_run_together_and_other_logins_dont_wait() {
        let mut t = T::default();
        let on = |conv: &str, login: &str| (conv.to_string(), login.to_string());
        t.line.small = HashMap::from([on("p1", "default"), on("p2", "default"), on("p3", "default"), on("q1", "4085")]);
        assert_eq!([t.req("p1", 0.0), t.req("p2", 0.0), t.req("p3", 0.0)], ["started", "started", "queued"]);
        assert_eq!(t.req("codex", 6.0), "started", "a seat on no small login passes the one that waits");
        assert_eq!(t.req("q1", 6.0), "started", "the other login has room of its own");
        assert_eq!(t.line.waiting_seats(), ["p3"]);
        t.end("codex", 7.0);
        assert_eq!(t.line.waiting_seats(), ["p3"]);
        t.end("p1", 8.0);
        assert_eq!(t.started(), ["p1", "p2", "codex", "q1", "p3"]);
        // The person's own number is the only cap once it is set.
        let mut t = T::default();
        t.line.small = (0..3).map(|i| on(&format!("s{i}"), "default")).collect();
        t.cap(Some(3), 0.0);
        assert_eq!([t.req("s0", 0.0), t.req("s1", 0.0), t.req("s2", 0.0)], ["started"; 3]);
    }

    #[test]
    fn under_a_cap_the_next_seat_starts_when_one_ends() {
        let mut t = T::default();
        t.cap(Some(4), 0.0);
        for i in 0..3 {
            t.req(&format!("s{i}"), 0.0);
        }
        assert_eq!(t.req("s3", 5.0), "started");
        assert_eq!(t.req("s4", 5.0), "queued"); // the cap, not the wave
        t.end("s2", 6.0);
        assert_eq!(t.started(), ["s0", "s1", "s2", "s3", "s4"]);
        assert_eq!(t.line.status(&mut t.fake, 6.0, 4)["text"], "4 running · 0 waiting");
    }

    #[test]
    fn a_lagging_pc_starts_smaller_waves_and_catches_up_when_the_lag_clears() {
        let mut t = T::default();
        t.lag(900.0, 0.0); // the app wakes 900 ms late
        let got: Vec<&str> = (0..10).map(|i| t.req(&format!("s{i}"), 0.0)).collect();
        assert_eq!(got[0], "started"); // nothing runs: the first seat never waits
        assert_eq!(t.started(), ["s0"]); // a wave of one, not three
        let status = t.line.status(&mut t.fake, 0.0, 4);
        assert!(status["held"].as_bool().unwrap() && status["text"].as_str().unwrap().contains("paused: app lagging"));
        for _ in 0..20 {
            t.lag(0.0, 0.0); // the lag falls back
        }
        assert_eq!(t.started(), names(0..3)); // the rest of the wave goes
        assert!(!t.line.status(&mut t.fake, 0.0, 4)["held"].as_bool().unwrap());
    }

    #[test]
    fn a_later_turn_of_a_started_seat_skips_the_wave_and_stop_drops_a_waiting_seat() {
        let mut t = T::default();
        for i in 0..3 {
            t.req(&format!("s{i}"), 0.0);
        }
        t.end("s0", 1.0);
        assert_eq!(t.req("n", 1.0), "queued"); // a first turn: the wave is full
        assert_eq!(t.req("s0", 1.0), "started"); // not a first turn: no wave
        assert!(t.line.is_waiting("n") && t.line.knows("n") && !t.line.knows("solo"));
        t.line.drop_seat("n");
        assert!(!t.line.is_waiting("n"));
    }

    #[derive(Default)]
    struct Seen {
        starts: Vec<(String, String)>,
        waits: Vec<f64>,
    }

    impl Hands for Seen {
        fn start(&mut self, conv: &str, text: &str) {
            self.starts.push((conv.into(), text.into()));
        }
        fn later(&mut self, wait: f64) {
            self.waits.push(wait);
        }
    }

    fn running_queue() -> Mutex<Queue> {
        Mutex::new(Queue { slots: Started { held: BTreeSet::new(), runs: |_| true, admitted: Vec::new, free: |_| {} }, ..Queue::default() })
    }

    #[test]
    fn the_app_line_starts_each_seat_with_its_newest_task_and_a_turn_end_lets_the_next_go() {
        let (queue, mut seen) = (running_queue(), Seen::default());
        {
            let mut guard = lock(&queue);
            let q = &mut *guard;
            q.line.set_run_at_once(Some(1), &mut q.slots, 0.0);
        }
        assert_eq!(ask(&queue, "a", "task a", 0.0, &mut seen), "started");
        assert_eq!(ask(&queue, "b", "task b", 0.0, &mut seen), "queued");
        assert_eq!(ask(&queue, "b", "task b2", 0.0, &mut seen), "queued"); // waits with its newest task
        assert_eq!(ask(&queue, "a", "more", 0.0, &mut seen), "started"); // holds its place: no second one
        assert_eq!(ended(&queue, "solo", "done", "", 1.0, &mut seen), None); // not the line's chat
        assert_eq!(lock(&queue).line.waiting_seats(), ["b"]);
        assert_eq!(ended(&queue, "a", "done", "", 1.0, &mut seen), None);
        let want: Vec<(String, String)> = [("a", "task a"), ("a", "more"), ("b", "task b2")].iter().map(|(c, t)| (c.to_string(), t.to_string())).collect();
        assert_eq!(seen.starts, want);
        assert!(lock(&queue).line.waiting_seats().is_empty());
    }

    #[test]
    fn the_line_counts_member_turns_admission_holds_toward_its_cap() {
        // Two member turns started elsewhere (an agent_send delivery) already run.
        let queue = Mutex::new(Queue {
            slots: Started { held: BTreeSet::new(), runs: |_| true, admitted: || vec!["m1".to_string(), "m2".to_string()], free: |_| {} },
            ..Queue::default()
        });
        let mut seen = Seen::default();
        {
            let mut guard = lock(&queue);
            let q = &mut *guard;
            q.line.set_run_at_once(Some(3), &mut q.slots, 0.0);
            assert_eq!(q.line.status(&mut q.slots, 0.0, 4)["running"], 2);
        }
        assert_eq!(ask(&queue, "a", "task a", 0.0, &mut seen), "started");
        assert_eq!(ask(&queue, "b", "task b", 0.0, &mut seen), "queued", "the cap counts the two as running");
    }

    #[tokio::test]
    async fn the_apps_slots_are_admissions_member_slots() {
        use crate::api::health::admission;
        let dir = std::env::temp_dir().join(format!("ducky-seat-slots-{}", crate::api::uuid4()));
        let api = Api::new(Arc::new(crate::store::http::Repos::new(dir.clone())), HashMap::new());
        let conv = format!("member-seat-{}", crate::api::uuid4());
        admission::pretend(&conv, "member", 50.0, 64.0);
        admission::start_note(&api, &conv, "agent").await;
        let mut slots = Started::default();
        assert!(slots.held().contains(&conv), "a member turn admission holds is a running seat");
        slots.release(&conv); // a stale slot the line frees is freed in admission too
        assert!(!admission::holds(&conv) && !slots.held().contains(&conv));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_app_line_retries_a_failed_start_once_then_answers_the_notice() {
        let (queue, mut seen) = (running_queue(), Seen::default());
        ask(&queue, "a", "go", 0.0, &mut seen);
        assert_eq!(ended(&queue, "a", "error", "Ducky's tools didn't connect", 1.0, &mut seen), None);
        assert_eq!(seen.starts.len(), 2); // the one retry, with the same task
        assert_eq!(seen.starts[1], ("a".to_string(), "go".to_string()));
        let notice = ended(&queue, "a", "error", "Ducky's tools didn't connect", 2.0, &mut seen).unwrap();
        assert!(notice.starts_with("Seat a could not start its turn twice"));
        assert_eq!(seen.starts.len(), 2);
    }
}
