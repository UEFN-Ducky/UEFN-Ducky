//! Say what a silent coding-agent turn is waiting on (`coding_agents/stall_notice.py`).
//!
//! After `after_s` of no event a status goes out every `every_s` naming the wait: a tool
//! that has not answered, the model (hidden thinking), or a CLI that has exited. A status
//! sent with `"waiting"` names its own wait (compacting) and is repeated with its time.
//! Before the CLI starts, [`StallNotice::set_step`] names the setup step; one quiet for
//! `stuck_after_s` calls `on_stuck` once unless it can't be stopped (a login). The turn's
//! `agent_stopped` event leaves with `waits` for the anonymous turn.wait count.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use serde_json::{json, Map, Value};
use tokio::sync::watch;

use crate::store::pyjson::{pystr, truthy};

pub type Clock = Arc<dyn Fn() -> f64 + Send + Sync>;
pub type Push = Arc<dyn Fn(Value) + Send + Sync>;
pub type Alive = Arc<dyn Fn() -> bool + Send + Sync>;
pub type OnStuck = Arc<dyn Fn(&str) + Send + Sync>;

/// The limits, as `StallNotice.__init__`'s defaults.
#[derive(Clone, Debug)]
pub struct Limits {
    pub label: String,
    pub after_s: f64,
    pub every_s: f64,
    pub step_after_s: f64,
    pub stuck_after_s: f64,
}

impl Default for Limits {
    fn default() -> Self {
        Limits { label: "the coding agent".into(), after_s: 60.0, every_s: 10.0, step_after_s: 15.0, stuck_after_s: 120.0 }
    }
}

#[derive(Default)]
struct State {
    began: f64,
    last: f64,
    /// Seconds to the first text, thinking or tool call.
    first: Option<f64>,
    /// The longest silence and what it waited on.
    quiet: f64,
    quiet_why: String,
    pending: Vec<String>,
    /// A named wait's line, and its one word.
    waiting: String,
    waiting_on: String,
    step: String,
    can_stop: bool,
    fired: bool,
}

impl State {
    /// Before `last` moves: keep the longest silence and what it waited on.
    fn gap(&mut self, now: f64) {
        let quiet = now - self.last;
        if quiet > self.quiet {
            let start = !self.step.is_empty() || self.first.is_none();
            self.quiet = quiet;
            self.quiet_why = if !self.waiting_on.is_empty() {
                self.waiting_on.clone()
            } else if start {
                "start".into()
            } else if !self.pending.is_empty() {
                "tool".into()
            } else {
                "model".into()
            };
        }
    }
}

/// `_elapsed`: 1m 05s, or 42s under a minute.
fn elapsed(seconds: f64) -> String {
    let total = seconds.trunc() as i64;
    let (minutes, secs) = (total.div_euclid(60), total.rem_euclid(60));
    if minutes != 0 {
        format!("{minutes}m {secs:02}s")
    } else {
        format!("{secs}s")
    }
}

/// ponytail: half-away-from-zero, not Python's round-half-even; the times are never ties
/// that matter for a count.
fn round1(value: f64) -> f64 {
    (value * 10.0).round() / 10.0
}

pub struct StallNotice {
    pub conv_id: String,
    pub run_id: String,
    pub limits: Limits,
    clock: Clock,
    is_alive: Alive,
    on_stuck: Option<OnStuck>,
    state: Mutex<State>,
    push: Mutex<Option<Push>>,
    stop: Mutex<Option<watch::Sender<bool>>>,
}

impl StallNotice {
    /// `clock` None: a monotonic clock; `is_alive` None: the chat's CLI still runs ([`super::exec::pid`]).
    pub fn new(conv_id: &str, run_id: &str, limits: Limits, clock: Option<Clock>, is_alive: Option<Alive>, on_stuck: Option<OnStuck>) -> Arc<StallNotice> {
        let clock = clock.unwrap_or_else(|| {
            let origin = std::time::Instant::now();
            Arc::new(move || origin.elapsed().as_secs_f64())
        });
        let conv = conv_id.to_string();
        let is_alive = is_alive.unwrap_or_else(|| Arc::new(move || super::exec::pid(&conv).is_some()));
        let now = clock();
        Arc::new(StallNotice {
            conv_id: conv_id.into(),
            run_id: run_id.into(),
            limits,
            clock,
            is_alive,
            on_stuck,
            state: Mutex::new(State { began: now, last: now, can_stop: true, ..Default::default() }),
            push: Mutex::new(None),
            stop: Mutex::new(None),
        })
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Name the setup step now running; "" once the CLI is launching.
    pub fn set_step(&self, step: &str, can_stop: bool) {
        let now = (self.clock)();
        let mut st = self.state();
        st.gap(now);
        st.step = step.into();
        st.can_stop = can_stop;
        st.last = now;
    }

    /// The turn's push with this notice in front; `agent_stopped` gets `waits`.
    pub fn wrap(self: &Arc<Self>, push: Push) -> Push {
        *self.push.lock().unwrap_or_else(PoisonError::into_inner) = Some(push.clone());
        let me = self.clone();
        Arc::new(move |event: Value| {
            me.observe(&event);
            if event["type"] == "agent_stopped" {
                let mut event = event;
                if let Some(row) = event.as_object_mut() {
                    row.insert("waits".into(), me.waits());
                }
                push(event);
            } else {
                push(event);
            }
        })
    }

    pub fn observe(&self, event: &Value) {
        let kind = if truthy(&event["type"]) { pystr(&event["type"]) } else { String::new() };
        let now = (self.clock)();
        let mut st = self.state();
        st.gap(now);
        if st.first.is_none() && matches!(kind.as_str(), "text_delta" | "thinking" | "tool") {
            st.first = Some(now - st.began);
        }
        st.last = now;
        let named = if kind == "status" { event.get("waiting").filter(|v| truthy(v)) } else { None };
        st.waiting = match named {
            Some(_) if truthy(&event["text"]) => pystr(&event["text"]),
            _ => String::new(),
        };
        st.waiting_on = match named {
            Some(Value::String(word)) => word.clone(),
            Some(_) => "other".into(),
            None => String::new(),
        };
        let tool = event.get("tool").filter(|t| t.is_object()).cloned().unwrap_or_else(|| json!({}));
        if kind == "tool" && tool["status"] == "pending" {
            let name = if truthy(&tool["name"]) { pystr(&tool["name"]) } else { "tool".into() };
            st.pending.push(name.strip_prefix("mcp__uefn__").map(str::to_string).unwrap_or(name));
        } else if kind == "tool_done" && !st.pending.is_empty() {
            // Chips pair positionally: the oldest open one closes first.
            st.pending.remove(0);
        }
    }

    /// `first_s` (absent when nothing came), `quiet_s` and `why`: start | model | tool, or
    /// the word a waiting status named (compacting).
    pub fn waits(&self) -> Value {
        let st = self.state();
        let mut out = Map::new();
        out.insert("quiet_s".into(), json!(round1(st.quiet)));
        out.insert("why".into(), json!(if st.quiet_why.is_empty() { "model" } else { st.quiet_why.as_str() }));
        if let Some(first) = st.first {
            out.insert("first_s".into(), json!(round1(first)));
        }
        Value::Object(out)
    }

    /// The status to show now, or "" while the stream is not quiet.
    pub fn text(&self) -> String {
        let (quiet, pending, step, waiting) = {
            let st = self.state();
            ((self.clock)() - st.last, st.pending.first().cloned().unwrap_or_default(), st.step.clone(), st.waiting.clone())
        };
        if !step.is_empty() {
            return if quiet >= self.limits.step_after_s { format!("Still starting · {step} · {}", elapsed(quiet)) } else { String::new() };
        }
        if !waiting.is_empty() {
            return format!("{waiting} · {}", elapsed(quiet));
        }
        if quiet < self.limits.after_s {
            return String::new();
        }
        let since = elapsed(quiet);
        if !pending.is_empty() {
            return format!("Waiting on {pending} · {since}, no answer yet");
        }
        if !(self.is_alive)() {
            return format!("No output for {since}: {} has exited, finishing the turn", self.limits.label);
        }
        format!("Waiting for the model · {since} with no output ({} is running)", self.limits.label)
    }

    fn stuck_step(&self) -> String {
        let now = (self.clock)();
        let mut st = self.state();
        if !st.step.is_empty() && st.can_stop && !st.fired && self.on_stuck.is_some() && now - st.last >= self.limits.stuck_after_s {
            st.fired = true;
            return st.step.clone();
        }
        String::new()
    }

    /// One beat: a stuck setup step is stopped (once), else the status goes out.
    pub fn tick(&self) -> String {
        let stuck = self.stuck_step();
        if !stuck.is_empty() {
            if let Some(on_stuck) = &self.on_stuck {
                on_stuck(&stuck);
            }
            return String::new();
        }
        let text = self.text();
        let push = self.push.lock().unwrap_or_else(PoisonError::into_inner).clone();
        if let (false, Some(push)) = (text.is_empty(), push) {
            let mut event = json!({"type": "status", "text": text, "conv_id": self.conv_id});
            if !self.state().waiting.is_empty() {
                event["waiting"] = json!(true); // a chat not on screen shows this line as it is
            }
            if !self.run_id.is_empty() {
                event["run_id"] = json!(self.run_id);
            }
            push(event); // the inner push: a notice is not activity
        }
        text
    }

    /// Beat every `every_s` on a task until [`StallNotice::stop`].
    pub fn start(self: &Arc<Self>) {
        let mut slot = self.stop.lock().unwrap_or_else(PoisonError::into_inner);
        if slot.is_some() {
            return;
        }
        let (stop, mut stopped) = watch::channel(false);
        *slot = Some(stop);
        let me = self.clone();
        let every = Duration::from_secs_f64(self.limits.every_s.max(0.001));
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    () = tokio::time::sleep(every) => {}
                    _ = stopped.changed() => return,
                }
                if *stopped.borrow() {
                    return;
                }
                me.tick();
            }
        });
    }

    pub fn stop(&self) {
        if let Some(stop) = self.stop.lock().unwrap_or_else(PoisonError::into_inner).take() {
            let _ = stop.send(true);
        }
    }
}

/// `/__rs/cli/stall`: `{limits, run_id, alive, ops}` on a fake clock. Ops: `push` (event),
/// `advance` (s), `tick`, `text`, `waits`, `set_step` (step, can_stop) → `{out, seen, stuck}`.
pub fn probe(body: &Value) -> Value {
    let now = Arc::new(Mutex::new(1000.0_f64));
    let clock: Clock = {
        let now = now.clone();
        Arc::new(move || *now.lock().unwrap_or_else(PoisonError::into_inner))
    };
    let limits = &body["limits"];
    let pick = |name: &str, default: f64| limits[name].as_f64().unwrap_or(default);
    let base = Limits::default();
    let limits = Limits {
        label: limits["label"].as_str().map(str::to_string).unwrap_or(base.label),
        after_s: pick("after_s", base.after_s),
        every_s: pick("every_s", base.every_s),
        step_after_s: pick("step_after_s", base.step_after_s),
        stuck_after_s: pick("stuck_after_s", base.stuck_after_s),
    };
    let alive = body["alive"].as_bool().unwrap_or(true);
    let stuck = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let on_stuck: Option<OnStuck> = body["on_stuck"].as_bool().unwrap_or(true).then(|| {
        let stuck = stuck.clone();
        Arc::new(move |step: &str| stuck.lock().unwrap_or_else(PoisonError::into_inner).push(step.to_string())) as OnStuck
    });
    let notice = StallNotice::new(body["conv_id"].as_str().unwrap_or("conv-1"), body["run_id"].as_str().unwrap_or_default(), limits, Some(clock), Some(Arc::new(move || alive)), on_stuck);
    let push = {
        let seen = seen.clone();
        notice.wrap(Arc::new(move |event| seen.lock().unwrap_or_else(PoisonError::into_inner).push(event)))
    };
    let mut out = Vec::new();
    for op in body["ops"].as_array().into_iter().flatten() {
        match op["op"].as_str().unwrap_or_default() {
            "push" => push(op["event"].clone()),
            "advance" => *now.lock().unwrap_or_else(PoisonError::into_inner) += op["s"].as_f64().unwrap_or(0.0),
            "tick" => out.push(json!(notice.tick())),
            "text" => out.push(json!(notice.text())),
            "waits" => out.push(notice.waits()),
            "set_step" => notice.set_step(op["step"].as_str().unwrap_or_default(), op["can_stop"].as_bool().unwrap_or(true)),
            other => out.push(json!(format!("no op {other}"))),
        }
    }
    let seen = seen.lock().unwrap_or_else(PoisonError::into_inner).clone();
    let stuck = stuck.lock().unwrap_or_else(PoisonError::into_inner).clone();
    json!({"ok": true, "out": out, "seen": seen, "stuck": stuck})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pending_tool_is_named_and_the_last_event_says_what_it_waited_on() {
        let got = probe(&json!({"limits": {"label": "Claude Code"}, "run_id": "run-1", "ops": [
            {"op": "push", "event": {"type": "tool", "tool": {"name": "mcp__uefn__workspace_read_file", "status": "pending"}}},
            {"op": "advance", "s": 370}, {"op": "tick"},
            {"op": "push", "event": {"type": "tool_done", "tool": {"name": "x"}}},
            {"op": "push", "event": {"type": "agent_stopped", "reason": "done"}},
        ]}));
        assert_eq!(got["out"][0], "Waiting on workspace_read_file · 6m 10s, no answer yet");
        assert_eq!(got["seen"][1]["run_id"], "run-1");
        assert_eq!(got["seen"][3]["waits"], json!({"first_s": 0.0, "quiet_s": 370.0, "why": "tool"}));
    }

    #[test]
    fn a_setup_step_is_stopped_once() {
        let got = probe(&json!({"ops": [
            {"op": "set_step", "step": "finding Codex"}, {"op": "advance", "s": 20}, {"op": "tick"},
            {"op": "advance", "s": 100}, {"op": "tick"}, {"op": "tick"},
        ]}));
        assert_eq!(got["out"][0], "Still starting · finding Codex · 20s");
        assert_eq!(got["stuck"], json!(["finding Codex"]));
    }

    #[tokio::test]
    async fn the_beat_pushes_and_stops() {
        let seen = Arc::new(Mutex::new(0usize));
        let limits = Limits { after_s: 0.0, every_s: 0.02, ..Default::default() };
        let notice = StallNotice::new("conv-2", "", limits, None, Some(Arc::new(|| true)), None);
        let count = seen.clone();
        notice.wrap(Arc::new(move |_| *count.lock().unwrap() += 1));
        notice.start();
        tokio::time::sleep(Duration::from_millis(200)).await;
        notice.stop();
        let at_stop = *seen.lock().unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(at_stop >= 1 && *seen.lock().unwrap() == at_stop);
    }
}
