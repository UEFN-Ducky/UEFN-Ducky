//! Every model turn runs through [`Turn`] (`backend/agent/providers/__init__.py`:
//! `_UsageTrackingProvider.stream_turn`), so a long turn recovers where it used to:
//!
//! - a busy or cut-off service before any output: the try is sent again after 2, 5, 12 s
//!   (or the server's `retry after N`, at most 30 s), the chat showing "Working…";
//! - a key out of quota before any output: that account is marked full and the turn moves
//!   to the provider's next account with a key not tried this turn;
//! - out of quota after the reply started: the error stands, and the next turn starts on
//!   the next account.
//!
//! Gateways (the model providers' own clients) are Store plugins and stay Python's; a
//! [`Gateway`] here is whatever hands this one try's events over (the plugin sidecar).
//! The caller writes [`Outcome`] to the usage ledger: no turn can skip it.
//! ponytail: a plugin's own `is_quota_error` is Python; quota is the shared pattern here.

use std::collections::HashSet;
use std::sync::LazyLock;
use std::time::Duration;

use regex::Regex;
use serde_json::{json, Map, Value};
use tokio::sync::{mpsc, watch};

use super::accounts::Accounts;
use super::events::{Event, Kind};
use crate::store::Store;

static QUOTA: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\b429\b|rate[_ ]?limit|insufficient_quota|quota").expect("quota"));
/// Service hiccups worth sending the try again for, only before any output streamed.
static TRANSIENT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)\bbusy\b|overloaded|\b50[234]\b|timed out|timeout|connection reset",
        r"|too many streams|retry shortly|service unavailable|incompleteread",
        r"|connection (?:dropped|aborted)|remote end closed",
    ))
    .expect("transient")
});
static RETRY_AFTER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)retry(?:_after|[ -]after| in)\D{0,4}(\d+)").expect("retry after"));
/// The person's Ducky AI plan limit: never retried; the chat hands the turn on.
static PLAN_LIMIT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)used your Ducky AI").expect("plan limit"));

/// What the chat shows while a try waits to be sent again: it looks like work.
pub const RETRY_STATUS: &str = "Working…";
pub const RETRY_DELAYS: [f64; 3] = [2.0, 5.0, 12.0];

pub fn is_quota(text: &str) -> bool {
    QUOTA.is_match(text)
}

pub fn is_transient(text: &str) -> bool {
    TRANSIENT.is_match(text)
}

pub fn is_plan_limit(text: &str) -> bool {
    PLAN_LIMIT.is_match(text)
}

/// The server's `retry_after` when it sent one (at most 30 s), else the backoff step.
pub fn retry_delay(text: &str, attempt: usize, delays: &[f64]) -> f64 {
    if let Some(seconds) = RETRY_AFTER.captures(text).map(|c| c[1].parse::<u64>().unwrap_or(u64::MAX)) {
        return seconds.min(30) as f64;
    }
    delays.get(attempt.min(delays.len().saturating_sub(1))).copied().unwrap_or(0.0)
}

/// One event of a try, or what the gateway raised (the try ends there).
pub type Step = Result<Event, String>;

pub trait Gateway: Send {
    /// One try of the turn with `key`; the channel closes when the try ends.
    fn open(&mut self, key: &str) -> mpsc::Receiver<Step>;
}

/// Where a key out of quota finds the next account.
pub struct Handoff<'a> {
    pub accounts: &'a Accounts,
    pub store: &'a Store,
    pub provider: String,
    pub conv_id: String,
}

/// What the turn used, for the usage ledger (`log_gateway_usage`, `gateway_*` counters).
#[derive(Debug, Default, PartialEq)]
pub struct Outcome {
    pub usage: Map<String, Value>,
    /// Characters of visible text, for the estimate when the gateway sent no usage.
    pub text_chars: usize,
    /// The `done` event's stop reason, when the turn got that far.
    pub stop_reason: Option<String>,
    /// The turn's last error, counted once at its end.
    pub failed: Option<String>,
    pub started: bool,
    pub retried: usize,
    pub switched: bool,
    /// The account each try ran as (`None`: the provider has one account).
    pub tries: Vec<Option<String>>,
}

impl Outcome {
    pub fn to_json(&self) -> Value {
        json!({"usage": self.usage, "text_chars": self.text_chars, "stop_reason": self.stop_reason, "failed": self.failed,
               "started": self.started, "retried": self.retried, "switched": self.switched, "tries": self.tries})
    }
}

pub struct Turn<'a, G: Gateway> {
    pub gateway: G,
    /// The key the turn starts with. A secret: never logged, never in an error.
    pub key: String,
    /// The account that key is, when the provider has 2+ (`_account_for_key`).
    pub account: Option<String>,
    pub handoff: Option<Handoff<'a>>,
    pub delays: Vec<f64>,
    pub cancel: Option<watch::Receiver<bool>>,
}

impl<'a, G: Gateway> Turn<'a, G> {
    pub fn new(gateway: G, key: String) -> Turn<'a, G> {
        Turn { gateway, key, account: None, handoff: None, delays: RETRY_DELAYS.to_vec(), cancel: None }
    }

    fn quota(&self, text: &str) -> bool {
        self.account.is_some() && is_quota(text)
    }

    fn transient(&self, text: &str, started: bool, retried: usize) -> bool {
        !started && retried < self.delays.len() && is_transient(text)
    }

    /// Mark this account full and move to the next one with a key not in `tried`.
    async fn switch(&mut self, tried: &mut HashSet<String>) -> bool {
        let (Some(handoff), Some(account)) = (&self.handoff, self.account.clone()) else { return false };
        let (accounts, store, provider) = (handoff.accounts, handoff.store, handoff.provider.as_str());
        if accounts.mark_exhausted(provider, &account, None).await.is_err() {
            return false;
        }
        let Ok(next) = accounts.pick(store, provider, &handoff.conv_id, |id, keyed| tried.contains(id) || !keyed.contains(id)).await else { return false };
        let Ok(Some(key)) = accounts.key(store, provider, &next).await else { return false };
        if tried.contains(&next) {
            return false;
        }
        self.key = key;
        self.account = Some(next.clone());
        tried.insert(next);
        true
    }

    /// Sleep `seconds`; true when the turn was stopped first or meanwhile.
    async fn wait(&mut self, seconds: f64) -> bool {
        let sleep = tokio::time::sleep(Duration::from_secs_f64(seconds.max(0.0)));
        let Some(cancel) = self.cancel.as_mut() else {
            sleep.await;
            return false;
        };
        if *cancel.borrow() {
            return true;
        }
        let stopped = tokio::select! {
            _ = sleep => false,
            Ok(_) = cancel.wait_for(|stopped| *stopped) => true,
        };
        stopped || *cancel.borrow()
    }

    /// Run the turn, every event to `out`. `Err` is what the gateway raised, as Python
    /// raises it to the runner; the outcome is there either way.
    pub async fn run(mut self, out: &mpsc::Sender<Event>) -> (Outcome, Result<(), String>) {
        let mut tried: HashSet<String> = self.account.iter().cloned().collect();
        let first = tried.len();
        let mut o = Outcome::default();
        let result = 'turn: loop {
            let (mut quota_event, mut retry_text, mut raised) = (None, None, None);
            let mut stream = self.gateway.open(&self.key);
            o.tries.push(self.account.clone());
            while let Some(step) = stream.recv().await {
                let event = match step {
                    Ok(event) => event,
                    Err(text) => {
                        raised = Some(text);
                        break;
                    }
                };
                if !o.started && event.kind == Kind::Error && self.quota(&event.error) {
                    quota_event = Some(event);
                    break;
                }
                if event.kind == Kind::Error && self.transient(&event.error, o.started, o.retried) {
                    retry_text = Some(event.error.clone());
                    break;
                }
                o.started |= event.kind.is_output();
                if !event.usage.is_empty() {
                    o.usage = event.usage.clone();
                }
                match event.kind {
                    Kind::TextDelta => o.text_chars += event.text.chars().count(),
                    Kind::Done => o.stop_reason = Some(event.stop_reason.clone()),
                    Kind::Error => {
                        o.failed = Some(event.error.clone());
                        if o.started && self.quota(&event.error) {
                            self.switch(&mut tried.clone()).await; // the next turn starts on the next account
                        }
                    }
                    _ => {}
                }
                if out.send(event).await.is_err() {
                    break 'turn Ok(()); // nobody reads the turn any more
                }
            }
            drop(stream); // the try is over: its gateway call is closed
            if let Some(text) = raised {
                if !self.quota(&text) {
                    if !self.transient(&text, o.started, o.retried) {
                        o.failed = Some(text.clone());
                        break Err(text);
                    }
                    retry_text = Some(text);
                } else if o.started {
                    self.switch(&mut tried.clone()).await;
                    o.failed = Some(text.clone());
                    break Err(text);
                } else if !self.switch(&mut tried).await {
                    o.failed = Some(text.clone());
                    break Err(text);
                } else {
                    continue;
                }
            }
            if let Some(text) = retry_text {
                let delay = retry_delay(&text, o.retried, &self.delays);
                o.retried += 1;
                if out.send(Event::status(RETRY_STATUS)).await.is_err() {
                    break Ok(());
                }
                if self.wait(delay).await {
                    let _ = out.send(Event::error(&text)).await;
                    break Ok(());
                }
                continue;
            }
            let Some(event) = quota_event else { break Ok(()) };
            if !self.switch(&mut tried).await {
                o.failed = Some(event.error.clone());
                let _ = out.send(event).await;
                break Ok(());
            }
        };
        o.switched = tried.len() > first;
        (o, result)
    }
}

/// A gateway that replays recorded tries, one per open, then empty ones.
pub struct Replay {
    pub tries: std::collections::VecDeque<Vec<Step>>,
}

impl Gateway for Replay {
    fn open(&mut self, _key: &str) -> mpsc::Receiver<Step> {
        let steps = self.tries.pop_front().unwrap_or_default();
        let (tx, rx) = mpsc::channel(steps.len().max(1));
        for step in steps {
            let _ = tx.try_send(step);
        }
        rx
    }
}

/// A recorded try from JSON: events, and `{"raise": "text"}` for what the gateway raised.
pub fn steps_from_json(try_: &Value) -> Result<Vec<Step>, String> {
    let steps = try_.as_array().ok_or("a try is a list of events")?;
    steps
        .iter()
        .map(|step| match step.get("raise") {
            Some(text) => Ok(Err(text.as_str().unwrap_or_default().to_string())),
            None => serde_json::from_value::<Event>(step.clone()).map(Ok).map_err(|err| err.to_string()),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(t: &str) -> Event {
        Event { text: t.into(), ..Event::new(Kind::TextDelta) }
    }

    fn done() -> Event {
        Event { stop_reason: "end_turn".into(), usage: json!({"input_tokens": 3}).as_object().unwrap().clone(), ..Event::new(Kind::Done) }
    }

    async fn run(tries: Vec<Vec<Step>>, delays: Vec<f64>) -> (Vec<Event>, Outcome, Result<(), String>) {
        let mut turn = Turn::new(Replay { tries: tries.into() }, "k".into());
        turn.delays = delays;
        let (tx, mut rx) = mpsc::channel(64);
        let (outcome, result) = turn.run(&tx).await;
        drop(tx);
        let mut events = Vec::new();
        while let Some(event) = rx.recv().await {
            events.push(event);
        }
        (events, outcome, result)
    }

    #[tokio::test]
    async fn a_busy_service_is_tried_again_before_output_only() {
        let busy = Event::error("HTTP 503 overloaded");
        let (events, o, result) = run(vec![vec![Ok(busy.clone())], vec![Ok(text("hi")), Ok(done())]], vec![0.0]).await;
        assert_eq!(events, vec![Event::status(RETRY_STATUS), text("hi"), done()]);
        assert_eq!((o.retried, o.started, o.text_chars, o.stop_reason.as_deref(), result), (1, true, 2, Some("end_turn"), Ok(())));
        // After output, the same error stands.
        let (events, o, _) = run(vec![vec![Ok(text("a")), Ok(busy.clone())]], vec![0.0]).await;
        assert_eq!(events, vec![text("a"), busy.clone()]);
        assert_eq!((o.retried, o.failed.as_deref()), (0, Some("HTTP 503 overloaded")));
        // Out of tries: the error reaches the chat.
        let (events, o, _) = run(vec![vec![Ok(busy.clone())], vec![Ok(busy.clone())]], vec![0.0]).await;
        assert_eq!(events, vec![Event::status(RETRY_STATUS), busy.clone()]);
        assert_eq!(o.retried, 1);
    }

    #[tokio::test]
    async fn a_raise_is_retried_when_transient_and_raised_otherwise() {
        let (events, o, result) = run(vec![vec![Err("IncompleteRead(0 bytes)".into())], vec![Ok(done())]], vec![0.0]).await;
        assert_eq!((events.len(), o.retried, result), (2, 1, Ok(())));
        let (events, o, result) = run(vec![vec![Ok(text("x")), Err("KeyError: 'choices'".into())]], vec![0.0]).await;
        assert_eq!((events, o.failed.as_deref(), result), (vec![text("x")], Some("KeyError: 'choices'"), Err("KeyError: 'choices'".into())));
    }

    #[tokio::test]
    async fn quota_with_one_account_is_an_error() {
        let limit = Event::error("429 rate_limit_exceeded");
        let (events, o, _) = run(vec![vec![Ok(limit.clone())]], vec![0.0]).await;
        assert_eq!((events, o.switched), (vec![limit], false));
    }

    #[tokio::test]
    async fn a_stop_during_the_wait_ends_the_turn_with_the_error() {
        let (stop, cancel) = watch::channel(false);
        let mut turn = Turn::new(Replay { tries: vec![vec![Ok(Event::error("timed out"))]].into() }, "k".into());
        turn.cancel = Some(cancel);
        let (tx, mut rx) = mpsc::channel(8);
        let started = std::time::Instant::now();
        let running = tokio::spawn(async move { turn.run(&tx).await });
        tokio::time::sleep(Duration::from_millis(50)).await;
        stop.send(true).unwrap();
        let (o, _) = running.await.unwrap();
        assert!(started.elapsed() < Duration::from_secs(1), "the 2 s wait was not cut short");
        assert_eq!((rx.recv().await.unwrap(), rx.recv().await.unwrap()), (Event::status(RETRY_STATUS), Event::error("timed out")));
        assert_eq!(o.retried, 1);
    }

    #[test]
    fn the_patterns_match_python() {
        assert_eq!(retry_delay("Please retry after 7 seconds", 0, &RETRY_DELAYS), 7.0);
        assert_eq!(retry_delay("retry_after: 99", 0, &RETRY_DELAYS), 30.0);
        assert_eq!(retry_delay("busy", 5, &RETRY_DELAYS), 12.0);
        assert!(is_transient("Too many streams, retry shortly") && !is_transient("bad request 400"));
        assert!(is_quota("insufficient_quota") && !is_quota("4290 tokens"));
        assert!(is_plan_limit("You've used your Ducky AI for now.") && !is_transient("You've used your Ducky AI for now. It's back in 4 h."));
    }
}
