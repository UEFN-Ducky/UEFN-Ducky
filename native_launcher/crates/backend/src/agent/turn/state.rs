//! Which chats have a turn running (`frontend/ui_web/agent_turns/state.py`, `pending.py`):
//! one run per chat, its Stop, what it is doing now, and the sends that wait for it.
//!
//! Turns run as tasks of this backend, which outlives the window: closing and reopening
//! the window mid-turn finds the turn still running, so no agent-host process is needed.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use tokio::sync::{watch, Notify};

use super::run::Cancel;
use crate::panel_chats::live_runs;

/// Messages kept for a chat with no model, at most.
pub const HELD_MAX: usize = 10;
/// Parent links kept before those of chats that no longer run are dropped.
pub const PARENTS_MAX: usize = 4096;
pub const HELD_FOR_MODEL: &str = "held_for_model";
pub const BUSY_QUEUED: &str = "That chat is still working on its own turn, so your message waits and runs right after it. Don't send it again.";

fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64())
}

struct Session {
    run_id: String,
    stop: watch::Sender<bool>,
    last_output: f64,
    /// Tools started and not done: id → (name, started).
    tools: HashMap<String, (String, f64)>,
    /// The AI its turn runs on, `{coding_agent, model, provider}` ([`Runs::set_ai`]); null until a turn names it.
    ai: Value,
    /// When a card it shows ends unanswered: a workflow's step started it ([`Runs::limit_cards`]).
    cards_until: Option<Instant>,
}

#[derive(Default)]
struct State {
    sessions: HashMap<String, Session>,
    live: HashSet<String>,
    /// Agent messages that came mid-turn: the next turn's text.
    pending: HashMap<String, Vec<String>>,
    /// A person's sends with attachments into a running turn: each its own next turn.
    person_sends: HashMap<String, Vec<Value>>,
    /// Sends to a chat with no model, until one is picked.
    held: HashMap<String, Vec<Value>>,
    /// Chats a sub-agent run was started from: child → parent.
    parents: HashMap<String, String>,
    /// Chats the person stopped: no automatic wake until the person sends again.
    stopped: HashSet<String>,
    /// Chats that got a message while their stopped run was still ending. A stopped run takes
    /// no next turn, so the chat starts again once that run has ended ([`Runs::take_woken`]).
    woken: HashSet<String>,
}

impl State {
    /// The chat's run was stopped and has yet to end.
    fn stopping(&self, conv_id: &str) -> bool {
        self.sessions.get(conv_id).is_some_and(|s| *s.stop.borrow())
    }

    /// A message was queued for `conv_id`: see `woken`.
    fn wake_after_stop(&mut self, conv_id: &str) {
        if self.stopping(conv_id) {
            self.woken.insert(conv_id.into());
        }
    }
}

/// Every chat's run in this backend.
#[derive(Default)]
pub struct Runs {
    state: Mutex<State>,
    idle: Notify,
    #[cfg(test)]
    test_api: Mutex<Option<Arc<crate::api::Api>>>,
}

pub static RUNS: LazyLock<Arc<Runs>> = LazyLock::new(Arc::default);

/// Why a turn did not start.
#[derive(Debug, PartialEq, Eq)]
pub enum NotStarted {
    Busy,
}

impl Runs {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Start `turn` as the chat's run: refused while another runs there. The run ends,
    /// and its chat is idle, when the future returns.
    pub fn start<F, Fut>(self: &Arc<Self>, conv_id: &str, run_id: &str, turn: F) -> Result<(), NotStarted>
    where
        F: FnOnce(Cancel) -> Fut,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let (stop, cancel) = Cancel::new();
        {
            let mut state = self.lock();
            if state.sessions.contains_key(conv_id) {
                return Err(NotStarted::Busy);
            }
            let session = Session { run_id: run_id.into(), stop, last_output: 0.0, tools: HashMap::new(), ai: Value::Null, cards_until: None };
            state.sessions.insert(conv_id.into(), session);
            state.live.insert(run_id.into());
            // This run takes what waits after its own turn.
            state.woken.remove(conv_id);
        }
        live_runs::add_live_run_id(run_id);
        let work = turn(cancel);
        let (runs, conv_id, run_id) = (Arc::clone(self), conv_id.to_string(), run_id.to_string());
        tokio::spawn(async move {
            // The turn on its own task: a panic in it ends the turn, never this bookkeeping, so
            // the chat is idle again either way (it stayed Busy until a restart).
            if let Err(err) = tokio::spawn(work).await {
                if err.is_panic() {
                    runs.crashed(&conv_id, &run_id, &crate::panicked(err));
                }
            }
            runs.finished(&conv_id, &run_id);
        });
        Ok(())
    }

    /// The app the windows hear from (a test's own when it set one).
    fn api(&self) -> Option<Arc<crate::api::Api>> {
        #[cfg(test)]
        let api = self.test_api.lock().unwrap_or_else(|e| e.into_inner()).clone().or_else(|| crate::bridge::island_host::app().cloned());
        #[cfg(not(test))]
        let api = crate::bridge::island_host::app().cloned();
        api
    }

    /// A turn that panicked: the chat hears it as any failed turn says it (`error`, then
    /// `agent_stopped`), so the person sees why and can send again at once.
    fn crashed(&self, conv_id: &str, run_id: &str, why: &str) {
        tracing::error!("the turn {run_id} of chat {conv_id} crashed: {why}");
        let text = format!("This turn stopped on an internal error ({why}). Send your message again.");
        if let Some(api) = self.api() {
            api.publish(vec![
                json!({"type": "error", "text": text, "conv_id": conv_id, "run_id": run_id}),
                json!({"type": "agent_stopped", "reason": "error", "detail": text, "conv_id": conv_id, "run_id": run_id}),
            ]);
        }
    }

    fn finished(&self, conv_id: &str, run_id: &str) {
        let close_terminals = {
            let mut state = self.lock();
            state.live.remove(run_id);
            let ended = state.sessions.get(conv_id).is_some_and(|s| s.run_id == run_id);
            if ended {
                state.sessions.remove(conv_id);
                super::lanes::forget(conv_id);
            }
            ended && !state.pending.contains_key(conv_id) && !state.person_sends.contains_key(conv_id)
        };
        live_runs::discard_live_run_id(run_id);
        self.idle.notify_waiters();
        if close_terminals {
            if let Some(api) = self.api() {
                let conv = conv_id.to_string();
                tokio::spawn(async move {
                    crate::terminals::manager::MANAGER.close_for_turn_end(&api, &conv).await;
                });
            }
        }
    }

    pub fn is_running(&self, conv_id: &str) -> bool {
        self.lock().sessions.contains_key(conv_id)
    }

    /// The chat's run was stopped and has yet to end: a coding agent gets 15 s to end, and
    /// its turn is over once its last row is stored. Such a run takes no steer and no next turn.
    pub fn is_stopping(&self, conv_id: &str) -> bool {
        self.lock().stopping(conv_id)
    }

    /// True, once, for a chat that got a message while its stopped run was still ending:
    /// the caller (that run's end) starts the chat again for it.
    pub fn take_woken(&self, conv_id: &str) -> bool {
        self.lock().woken.remove(conv_id)
    }

    pub fn running(&self) -> Vec<String> {
        let mut out: Vec<String> = self.lock().sessions.keys().cloned().collect();
        out.sort();
        out
    }

    /// The run ids still running (`live_agent_runs`): a chat page shows these as live.
    pub fn live_run_ids(&self) -> HashSet<String> {
        self.lock().live.clone()
    }

    /// The chat's running turn, if any.
    pub fn run_id(&self, conv_id: &str) -> Option<String> {
        self.lock().sessions.get(conv_id).map(|s| s.run_id.clone())
    }

    /// The AI the chat's turn runs on (`{coding_agent, model, provider}`), told as each turn
    /// starts: a run's next turn may be another AI's.
    pub fn set_ai(&self, conv_id: &str, ai: Value) {
        if let Some(session) = self.lock().sessions.get_mut(conv_id) {
            session.ai = ai;
        }
    }

    /// The running turn's AI as the windows hear it (a `turn_ai` event); None with no turn,
    /// or one that named no AI (a group's).
    pub fn turn_ai(&self, conv_id: &str) -> Option<Value> {
        let state = self.lock();
        let session = state.sessions.get(conv_id).filter(|s| s.ai.is_object())?;
        let mut event = session.ai.clone();
        event["type"] = json!("turn_ai");
        event["conv_id"] = json!(conv_id);
        event["run_id"] = json!(session.run_id);
        Some(event)
    }

    /// A workflow's step started this run and waits only so long: an approval card it shows
    /// (`tools::panel::ask::on_card`) ends at `until`. Gone with the run, or once the person
    /// writes into the chat: they are there, and it is their turn as much as the step's.
    pub fn limit_cards(&self, conv_id: &str, until: Instant) {
        if let Some(session) = self.lock().sessions.get_mut(conv_id) {
            session.cards_until = Some(until);
        }
    }

    pub fn free_cards(&self, conv_id: &str) {
        if let Some(session) = self.lock().sessions.get_mut(conv_id) {
            session.cards_until = None;
        }
    }

    pub fn cards_until(&self, conv_id: &str) -> Option<Instant> {
        self.lock().sessions.get(conv_id)?.cards_until
    }

    /// Stop the chat's turn. A person's Stop also drops what waited for it.
    pub fn cancel(&self, conv_id: &str, by_user: bool) -> bool {
        let mut state = self.lock();
        if by_user {
            state.pending.remove(conv_id);
            state.person_sends.remove(conv_id);
            state.woken.remove(conv_id);
        }
        match state.sessions.get(conv_id) {
            Some(session) => {
                let _ = session.stop.send(true);
                if by_user {
                    state.stopped.insert(conv_id.into());
                }
                true
            }
            None => false,
        }
    }

    /// The person stopped this chat and hasn't sent since (`automatic_work_blocked`).
    pub fn stopped_by_person(&self, conv_id: &str) -> bool {
        self.lock().stopped.contains(conv_id)
    }

    /// `resume_by_user`: a person's send (or an assignment the person or lead made) lifts the Stop.
    pub fn resume_by_person(&self, conv_id: &str) {
        self.lock().stopped.remove(conv_id);
        self.free_cards(conv_id);
    }

    /// True once the chat has no run, within `timeout`.
    pub async fn wait_for_idle(&self, conv_id: &str, timeout: Duration) -> bool {
        let end = Instant::now() + timeout;
        loop {
            let notified = self.idle.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if !self.is_running(conv_id) {
                return true;
            }
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() || tokio::time::timeout(left, notified).await.is_err() {
                return !self.is_running(conv_id);
            }
        }
    }

    /// The run's last output and the tools it started (`_note_activity`), from a push event.
    pub fn note_activity(&self, conv_id: &str, run_id: &str, event: &Value) {
        let mut state = self.lock();
        let Some(session) = state.sessions.get_mut(conv_id).filter(|s| s.run_id == run_id) else { return };
        let at = now();
        session.last_output = at;
        let tool = &event["tool"];
        let id = tool["id"].as_str().filter(|id| !id.is_empty()).or(tool["name"].as_str()).unwrap_or_default().to_string();
        match event["type"].as_str() {
            Some("tool") if tool["status"] == "pending" => {
                session.tools.insert(id, (tool["name"].as_str().unwrap_or_default().to_string(), at));
            }
            Some("tool_done") => {
                session.tools.remove(&id);
            }
            _ => {}
        }
    }

    /// The tool the chat's turn is in now: `{name, started_at}`.
    pub fn running_tool(&self, conv_id: &str) -> Option<Value> {
        let state = self.lock();
        let (name, started) = state.sessions.get(conv_id)?.tools.values().max_by(|a, b| a.1.total_cmp(&b.1))?.clone();
        Some(json!({"name": name, "started_at": started}))
    }

    /// Seconds since the chat's turn last sent anything.
    pub fn last_output_age_s(&self, conv_id: &str) -> Option<f64> {
        let state = self.lock();
        let last = state.sessions.get(conv_id)?.last_output;
        (last > 0.0).then(|| (now() - last).max(0.0))
    }

    /// An agent message for a busy chat: it runs as the next turn.
    pub fn queue_pending(&self, conv_id: &str, text: &str) {
        let mut state = self.lock();
        state.pending.entry(conv_id.into()).or_default().push(text.into());
        state.wake_after_stop(conv_id);
    }

    /// A person's send with attachments for a busy chat: its own next turn.
    pub fn queue_person_send(&self, conv_id: &str, text: &str, mode: &str, attachments: Vec<Value>) {
        let mode = if mode.is_empty() { "agent" } else { mode };
        let mut state = self.lock();
        state.person_sends.entry(conv_id.into()).or_default().push(json!({"text": text, "mode": mode, "attachments": attachments}));
        state.wake_after_stop(conv_id);
    }

    /// The agent messages that waited for the chat's turn, joined as one turn's text.
    pub fn take_agent_messages(&self, conv_id: &str) -> Option<String> {
        let texts = self.lock().pending.remove(conv_id).unwrap_or_default();
        (!texts.is_empty()).then(|| texts.join("\n\n"))
    }

    /// The person's sends that waited for the chat's turn, oldest first.
    pub fn take_person_sends(&self, conv_id: &str) -> Vec<Value> {
        self.lock().person_sends.remove(conv_id).unwrap_or_default()
    }

    /// Keep a send for a chat with no model (`_hold_for_model`); how many it holds now.
    pub fn hold_for_model(&self, conv_id: &str, item: Value) -> usize {
        let mut state = self.lock();
        let held = state.held.entry(conv_id.into()).or_default();
        if !held.iter().any(|h| h["text"] == item["text"]) {
            held.push(item);
        }
        let extra = held.len().saturating_sub(HELD_MAX);
        held.drain(..extra);
        held.len()
    }

    pub fn held_for_model(&self, conv_id: &str) -> usize {
        self.lock().held.get(conv_id).map_or(0, Vec::len)
    }

    /// The held sends, oldest first, once the chat has a model.
    pub fn release_held(&self, conv_id: &str) -> Vec<Value> {
        self.lock().held.remove(conv_id).unwrap_or_default()
    }

    pub fn link_parent(&self, child: &str, parent: &str) {
        let mut guard = self.lock();
        let state = &mut *guard;
        if state.parents.len() >= PARENTS_MAX {
            // One link per sub-agent ever started, otherwise. Links of chats that run (or
            // whose parent runs) stay: a lead still reads its live children.
            let running = &state.sessions;
            state.parents.retain(|c, p| running.contains_key(c) || running.contains_key(p));
        }
        state.parents.insert(child.into(), parent.into());
    }

    pub fn parent_of(&self, conv_id: &str) -> Option<String> {
        self.lock().parents.get(conv_id).cloned()
    }

    pub fn children_of(&self, conv_id: &str) -> Vec<String> {
        let mut out: Vec<String> = self.lock().parents.iter().filter(|(_, p)| *p == conv_id).map(|(c, _)| c.clone()).collect();
        out.sort();
        out
    }

    /// `run_state`: the runs and parents, for a caller in another process.
    pub fn snapshot(&self) -> Value {
        let parents: serde_json::Map<String, Value> = self.lock().parents.iter().map(|(c, p)| (c.clone(), json!(p))).collect();
        json!({"running": self.running(), "parents": parents})
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn one_run_a_chat_and_stop_ends_it() {
        let runs = Arc::new(Runs::default());
        let started = runs.start("c", "r1", |cancel| async move { cancel.wait().await });
        assert_eq!(started, Ok(()));
        assert_eq!(runs.start("c", "r2", |_| async {}), Err(NotStarted::Busy));
        assert!(runs.is_running("c") && runs.live_run_ids().contains("r1"));
        assert!(!runs.wait_for_idle("c", Duration::from_millis(20)).await);
        runs.queue_pending("c", "a");
        runs.queue_pending("c", "b");
        assert!(runs.cancel("c", false));
        assert!(runs.wait_for_idle("c", Duration::from_secs(5)).await);
        // Not the person's Stop: that one drops what waited.
        assert!(runs.live_run_ids().is_empty() && !runs.cancel("c", false));
        assert_eq!(runs.take_agent_messages("c").as_deref(), Some("a\n\nb"));
    }

    #[tokio::test]
    async fn a_steps_card_limit_ends_with_its_run_or_when_the_person_writes() {
        let runs = Arc::new(Runs::default());
        let until = Instant::now() + Duration::from_secs(60);
        runs.limit_cards("c", until);
        assert_eq!(runs.cards_until("c"), None, "an idle chat has none");
        for lifted in [false, true] {
            runs.start("c", "r", |cancel| async move { cancel.wait().await }).unwrap();
            assert_eq!(runs.cards_until("c"), None, "a run nobody limited, also after one that was");
            runs.limit_cards("c", until);
            assert_eq!(runs.cards_until("c"), Some(until));
            // What an agent or a finished command sends meanwhile is still the step's work.
            runs.queue_pending("c", "[Background] done");
            assert_eq!(runs.cards_until("c"), Some(until));
            if lifted {
                runs.resume_by_person("c");
                assert_eq!(runs.cards_until("c"), None);
            }
            runs.cancel("c", false);
            assert!(runs.wait_for_idle("c", Duration::from_secs(5)).await);
            assert_eq!(runs.cards_until("c"), None);
        }
    }

    #[tokio::test]
    async fn parent_links_stay_bounded_and_keep_the_running_ones() {
        let runs = Arc::new(Runs::default());
        runs.start("live-child", "r1", |cancel| async move { cancel.wait().await }).unwrap();
        runs.link_parent("live-child", "lead");
        for n in 0..PARENTS_MAX + 50 {
            runs.link_parent(&format!("done-{n}"), "lead");
        }
        let kept = runs.children_of("lead");
        assert!(kept.len() <= PARENTS_MAX, "{}", kept.len());
        assert!(kept.contains(&"live-child".to_string()), "a running child keeps its link");
        // After 100 short runs, lanes keep no streak for any of them.
        for n in 0..100 {
            let chat = format!("short-{n}");
            crate::agent::turn::lanes::note_failure(&chat, "tool", "boom");
            runs.start(&chat, &format!("s{n}"), |_| async {}).unwrap();
            assert!(runs.wait_for_idle(&chat, Duration::from_secs(5)).await);
            assert_eq!(crate::agent::turn::lanes::note_failure(&chat, "tool", "boom"), 1, "streak forgotten at the run's end");
        }
        runs.cancel("live-child", false);
    }


    #[tokio::test]
    async fn a_message_for_a_stopping_chat_wakes_it_once_the_stop_has_ended() {
        let runs = Arc::new(Runs::default());
        // A run that takes a moment to end after its Stop, as a coding agent's does.
        let slow = |cancel: Cancel| async move {
            cancel.wait().await;
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        runs.start("c", "r1", slow).unwrap();
        runs.queue_pending("c", "before the stop");
        assert!(!runs.is_stopping("c"));
        runs.cancel("c", false);
        assert!(runs.is_stopping("c") && !runs.take_woken("c"), "what waited before the stop wakes nothing");
        runs.queue_pending("c", "after the stop");
        assert!(runs.wait_for_idle("c", Duration::from_secs(5)).await && !runs.is_stopping("c"));
        assert!(runs.take_woken("c") && !runs.take_woken("c"), "once");
        assert_eq!(runs.take_agent_messages("c").as_deref(), Some("before the stop\n\nafter the stop"));

        // The person's second Stop drops what came after the first, and its wake.
        runs.start("c", "r2", slow).unwrap();
        runs.cancel("c", true);
        runs.queue_person_send("c", "again", "", Vec::new());
        runs.cancel("c", true);
        assert!(runs.wait_for_idle("c", Duration::from_secs(5)).await);
        assert!(!runs.take_woken("c"));
        assert!(runs.take_agent_messages("c").is_none() && runs.take_person_sends("c").is_empty());

        // A run that starts takes what waits itself: its end has nothing left to wake.
        runs.start("c", "r3", slow).unwrap();
        runs.cancel("c", false);
        runs.queue_pending("c", "late");
        assert!(runs.wait_for_idle("c", Duration::from_secs(5)).await);
        runs.start("c", "r4", |_| async {}).unwrap();
        assert!(!runs.take_woken("c"));
    }

    #[tokio::test]
    async fn a_turn_that_panics_frees_its_chat_and_says_why() {
        let dir = std::env::temp_dir().join(format!("turn-panic-{}", crate::api::uuid4()));
        let api = crate::api::Api::new(Arc::new(crate::store::http::Repos::new(dir.clone())), HashMap::new());
        let runs = Arc::new(Runs::default());
        *runs.test_api.lock().unwrap() = Some(api.clone());
        runs.start("c-panic", "r1", |_| async { panic!("a provider bug") }).unwrap();
        assert!(runs.wait_for_idle("c-panic", Duration::from_secs(5)).await, "the chat is idle again");
        assert!(runs.live_run_ids().is_empty());
        assert_eq!(runs.start("c-panic", "r2", |_| async {}), Ok(()), "a new turn starts at once");
        let page = api.push.poll(0, Duration::from_millis(200)).await;
        let said: Vec<&Value> = page.events.iter().filter(|e| e["conv_id"] == "c-panic").collect();
        assert!(said.iter().any(|e| e["type"] == "error" && e["text"].as_str().is_some_and(|t| t.contains("a provider bug"))), "{said:?}");
        assert!(said.iter().any(|e| e["type"] == "agent_stopped" && e["reason"] == "error"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_running_tool_and_held_sends() {
        let runs = Arc::new(Runs::default());
        runs.start("c", "r", |cancel| async move { cancel.wait().await }).unwrap();
        runs.note_activity("c", "r", &json!({"type": "tool", "tool": {"id": "t", "name": "ping", "status": "pending"}}));
        assert_eq!(runs.running_tool("c").unwrap()["name"], "ping");
        assert!(runs.last_output_age_s("c").is_some());
        runs.note_activity("c", "r", &json!({"type": "tool_done", "tool": {"id": "t", "name": "ping"}}));
        assert!(runs.running_tool("c").is_none());
        // The turn's AI: none until told, gone with the run, never kept for an idle chat.
        assert!(runs.turn_ai("c").is_none());
        runs.set_ai("c", json!({"coding_agent": "codex", "model": "gpt", "provider": ""}));
        runs.set_ai("idle", json!({"coding_agent": "codex"}));
        assert_eq!(runs.turn_ai("c").unwrap(), json!({"type": "turn_ai", "conv_id": "c", "run_id": "r", "coding_agent": "codex", "model": "gpt", "provider": ""}));
        assert!(runs.turn_ai("idle").is_none());
        for n in 0..12 {
            runs.hold_for_model("d", json!({"text": format!("m{n}")}));
        }
        assert_eq!(runs.hold_for_model("d", json!({"text": "m11"})), HELD_MAX);
        assert_eq!(runs.release_held("d")[0]["text"], "m2");
        runs.cancel("c", true);
        assert!(runs.wait_for_idle("c", Duration::from_secs(5)).await && runs.turn_ai("c").is_none());
    }

    #[tokio::test]
    async fn turn_end_closes_chat_terminals_unless_another_turn_is_queued() {
        use crate::terminals::manager::MANAGER;
        let dir = std::env::temp_dir().join(format!("turn-end-term-{}", crate::api::uuid4()));
        let api = crate::api::Api::new(Arc::new(crate::store::http::Repos::new(dir.clone())), HashMap::new());
        let cwd = std::env::temp_dir().to_string_lossy().to_string();
        let runs = Arc::new(Runs::default());
        *runs.test_api.lock().unwrap() = Some(api.clone());

        // 1) Normal turn end with no queued turns closes the chat's terminal automatically.
        let conv1 = format!("turn-end-{}", crate::api::uuid4());
        let t1 = MANAGER.spawn(&api, "bash", &cwd, "t1", false, &conv1, false, false, true, &[]).await;
        let sid1 = t1["session_id"].as_str().unwrap().to_string();
        runs.start(&conv1, "r1", |_| async {}).unwrap();
        assert!(runs.wait_for_idle(&conv1, Duration::from_secs(5)).await);
        for _ in 0..50 {
            if MANAGER.get(&sid1).is_none() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(MANAGER.get(&sid1).is_none(), "terminal should close on turn end");

        // 2) Turn end with a queued follow-up turn keeps the chat's terminal open.
        let conv2 = format!("turn-queued-{}", crate::api::uuid4());
        let t2 = MANAGER.spawn(&api, "bash", &cwd, "t2", false, &conv2, false, false, true, &[]).await;
        let sid2 = t2["session_id"].as_str().unwrap().to_string();
        runs.start(&conv2, "r2", |cancel| async move { cancel.wait().await }).unwrap();
        runs.queue_pending(&conv2, "follow up");
        runs.cancel(&conv2, false);
        assert!(runs.wait_for_idle(&conv2, Duration::from_secs(5)).await);
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(MANAGER.get(&sid2).is_some(), "queued turn must keep terminal open");
        let _ = MANAGER.kill(&api, &sid2, false);
        let _ = std::fs::remove_dir_all(dir);
    }
}
