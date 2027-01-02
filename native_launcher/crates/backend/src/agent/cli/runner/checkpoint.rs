//! A coding-agent turn's reply as it streams (`coding_agents/runner.py` `_TurnCheckpoint`,
//! `checkpoint_coding_turn`, `_emit_assistant`): the blocks rebuilt from the live events,
//! saved as the chat's in-flight row at most every 0.8 s while tools run, then the final
//! row and the events that end the turn.
//!
//! ponytail: no `_notify_saved` hook: it tells the app a chat saved from an agent host's
//! process, and this backend is the app. Closing the run's changeset (`close_changeset_run`)
//! and saving the chat document are the turn's: [`Ended::stop_reason`] says how it ended.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::api::Api;
use crate::store::pyjson::{int, pystr, truthy};

pub const CHECKPOINT_EVERY: Duration = Duration::from_millis(800);
const DELTA_CHARS: usize = 80;

fn s(value: &Value) -> String {
    if truthy(value) { pystr(value) } else { String::new() }
}

/// When an event's blocks should be saved.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Save {
    No,
    /// The person's mid-turn message: saved right away.
    Now,
    /// A tool started or ended: saved within the window.
    Soon,
}

/// The reply's blocks in the embedded agent's format (thinking, text, tool_call, user).
#[derive(Default, Clone)]
pub struct Blocks(pub Vec<Value>);

fn thinking_duration_ms(ev: &Value) -> i64 {
    let d = int(&ev["duration_ms"]);
    if d > 0 { d } else { int(&ev["durationMs"]) }
}

impl Blocks {
    /// `_ingest`: one live event into the blocks.
    pub fn ingest(&mut self, ev: &Value, run_id: &str) -> Save {
        let kind = ev["type"].as_str().unwrap_or_default();
        let text = ev["text"].as_str().unwrap_or_default();
        let blocks = &mut self.0;
        match kind {
            "thinking" => {
                let duration = thinking_duration_ms(ev);
                if !text.is_empty() {
                    match blocks.last_mut().filter(|b| b["type"] == "thinking") {
                        Some(last) => {
                            last["text"] = json!(s(&last["text"]) + text);
                            if duration > 0 {
                                last["duration_ms"] = json!(duration);
                            }
                        }
                        None => {
                            let mut block = json!({"type": "thinking", "text": text});
                            if duration > 0 {
                                block["duration_ms"] = json!(duration);
                            }
                            blocks.push(block);
                        }
                    }
                } else if duration > 0 {
                    if let Some(last) = blocks.last_mut().filter(|b| b["type"] == "thinking") {
                        last["duration_ms"] = json!(duration);
                    }
                }
                // ponytail: tokens stay in memory; a save while the model writes stalls it.
                Save::No
            }
            "text_delta" | "text" if !text.is_empty() => {
                match blocks.last_mut().filter(|b| b["type"] == "text") {
                    Some(last) => last["text"] = json!(s(&last["text"]) + text),
                    None => blocks.push(json!({"type": "text", "text": text})),
                }
                // ponytail: tokens stay in memory; a save while the model writes stalls it.
                Save::No
            }
            "user_steered" if !text.is_empty() => {
                // The person's message, handed over with the last tool's result.
                let after = blocks.iter().rev().find(|b| b["type"] == "tool_call").map(|b| s(&b["id"])).unwrap_or_default();
                blocks.push(json!({"type": "user", "text": text, "after": after}));
                Save::Now
            }
            "helper" if ev["helper"].is_object() && ev["tool"].is_object() => {
                // A quick helper started, made a step or ended: one call of the turn, which carries it.
                let tool = &ev["tool"];
                let (call_id, status) = (s(&tool["id"]), Some(s(&tool["status"])).filter(|st| !st.is_empty()).unwrap_or_else(|| "pending".into()));
                let at = blocks.iter().position(|b| b["type"] == "tool_call" && b["id"] == call_id.as_str()).unwrap_or_else(|| {
                    let name = Some(s(&tool["name"])).filter(|n| !n.is_empty()).unwrap_or_else(|| "tool".into());
                    blocks.push(json!({"type": "tool_call", "id": call_id, "name": name, "arguments": arguments(tool)}));
                    blocks.len() - 1
                });
                let block = &mut blocks[at];
                block["duration_ms"] = json!(int(&tool["durationMs"]));
                block["result"] = json!({"ok": status == "success", "data": s(&tool["result"]), "hint": ""});
                block["status"] = json!(status);
                block["helper"] = ev["helper"].clone();
                Save::Soon
            }
            "tool" => {
                let tool = if ev["tool"].is_object() { &ev["tool"] } else { &Value::Null };
                // The tool server (another process) counts each call; the turn's own count is here.
                crate::api::usage::app_events::turn_tool(run_id, false);
                let name = Some(s(&tool["name"])).filter(|n| !n.is_empty()).unwrap_or_else(|| "tool".into());
                let id = Some(s(&tool["id"])).filter(|i| !i.is_empty()).unwrap_or_else(|| format!("{name}:{}", blocks.len()));
                blocks.push(json!({
                    "type": "tool_call", "id": id, "name": name, "arguments": arguments(tool), "status": "pending",
                    "result": {"ok": false, "data": "", "hint": ""},
                }));
                Save::Soon
            }
            "tool_done" => {
                let tool = if ev["tool"].is_object() { &ev["tool"] } else { &Value::Null };
                let (name, call_id) = (s(&tool["name"]), s(&tool["id"]));
                let status = Some(s(&tool["status"])).filter(|st| !st.is_empty()).unwrap_or_else(|| if ev["success"] == false { "error".into() } else { "success".into() });
                let result = json!({"ok": status == "success" || status == "done", "data": tool["result"].as_str().unwrap_or_default(), "hint": s(&tool["hint"])});
                let duration = int(&tool["durationMs"]);
                let found = blocks.iter().rposition(|b| {
                    b["type"] == "tool_call"
                        && b["status"] == "pending"
                        && if call_id.is_empty() { name.is_empty() || b["name"] == name.as_str() } else { b["id"] == call_id.as_str() }
                });
                let at = match found {
                    Some(at) => {
                        let block = &mut blocks[at];
                        block["status"] = json!(status);
                        block["duration_ms"] = json!(duration);
                        block["result"] = result;
                        at
                    }
                    None => {
                        let id = [call_id.clone(), name.clone()].into_iter().find(|i| !i.is_empty()).unwrap_or_else(|| format!("tool:{}", blocks.len()));
                        let name = if name.is_empty() { "tool".to_string() } else { name };
                        blocks.push(json!({"type": "tool_call", "id": id, "name": name, "arguments": arguments(tool), "status": status, "duration_ms": duration, "result": result}));
                        blocks.len() - 1
                    }
                };
                let block = &mut blocks[at];
                if tool["fileEdit"].is_object() {
                    block["file_edit"] = tool["fileEdit"].clone();
                }
                if tool["fileEdits"].is_array() {
                    block["file_edits"] = tool["fileEdits"].clone();
                }
                Save::Soon
            }
            _ => Save::No,
        }
    }
}

fn arguments(tool: &Value) -> Value {
    if tool["arguments"].is_object() { tool["arguments"].clone() } else { json!({}) }
}

/// The two modes every row and event of the turn carries.
#[derive(Clone, Default)]
pub struct Modes {
    pub requested: String,
    pub effective: String,
}

impl Modes {
    fn add(&self, row: &mut Value) {
        row["requested_mode"] = json!(self.requested);
        row["effective_mode"] = json!(self.effective);
    }
}

/// `checkpoint_coding_turn`'s row: the reply so far, marked incomplete.
pub fn checkpoint_message(agent_id: &str, run_id: &str, blocks: &[Value], reply: &str, error: &str, modes: &Modes, ts: f64) -> Value {
    let text = reply.trim();
    let mut msg = json!({"role": "assistant", "content": text, "text": text, "ts": ts, "coding_agent": agent_id, "run_id": run_id, "incomplete": true});
    modes.add(&mut msg);
    if !blocks.is_empty() {
        msg["blocks"] = json!(blocks);
    }
    if !error.is_empty() {
        msg["error"] = json!(error);
    }
    msg
}

/// The chat's in-flight row for `run_id` becomes `msg` (fail-soft: a lost checkpoint only
/// loses what the final row writes anyway).
async fn save_in_flight(api: &Api, conv_id: &str, run_id: &str, msg: Value) {
    let (Ok(chats), Ok(who)) = (api.repos.chats().await, api.repos.who().await) else { return };
    let (conv, run) = (conv_id.to_string(), run_id.to_string());
    let _ = if truthy(&msg["error"]) {
        // The turn failed: no row comes after this one.
        chats.upsert_run_message(who, conv, run, msg, crate::store::now(), None).await
    } else {
        chats.upsert_running_reply(who, conv, run, msg).await
    };
}

struct State {
    blocks: Blocks,
    last: Option<Instant>,
    /// Bumped by each save, so a timer armed before it stands down.
    generation: u64,
    timer: bool,
    closed: bool,
    saves: Option<watch::Sender<Option<Value>>>,
}

/// `_TurnCheckpoint`: the live events' blocks, saved by one writer task with the latest
/// blocks (latest wins), so the thread reading the agent's output never waits on a write.
pub struct Checkpoint {
    pub conv_id: String,
    pub run_id: String,
    pub agent_id: String,
    pub modes: Modes,
    state: Mutex<State>,
    writer: Mutex<Option<JoinHandle<()>>>,
}

impl Checkpoint {
    pub fn new(api: Arc<Api>, conv_id: &str, run_id: &str, agent_id: &str, modes: Modes) -> Arc<Self> {
        let (tx, mut rx) = watch::channel(None::<Value>);
        let (conv, run) = (conv_id.to_string(), run_id.to_string());
        let writer = tokio::spawn(async move {
            while rx.changed().await.is_ok() {
                let msg = rx.borrow_and_update().clone();
                if let Some(msg) = msg {
                    save_in_flight(&api, &conv, &run, msg).await;
                }
            }
        });
        Arc::new(Checkpoint {
            conv_id: conv_id.into(),
            run_id: run_id.into(),
            agent_id: agent_id.into(),
            modes,
            state: Mutex::new(State { blocks: Blocks::default(), last: None, generation: 0, timer: false, closed: false, saves: Some(tx) }),
            writer: Mutex::new(Some(writer)),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn flush_locked(&self, state: &mut State, blocks: Option<&[Value]>, error: &str) {
        state.last = Some(Instant::now());
        state.generation += 1;
        state.timer = false;
        let msg = checkpoint_message(&self.agent_id, &self.run_id, blocks.unwrap_or(&state.blocks.0), "", error, &self.modes, crate::store::now());
        if let Some(saves) = &state.saves {
            saves.send_replace(Some(msg));
        }
    }

    /// `seed`: an empty in-flight row, so a turn killed before it said anything still shows.
    pub fn seed(&self) {
        let mut state = self.lock();
        self.flush_locked(&mut state, Some(&[]), "");
    }

    /// `flush`: save now (`force`), or only when the window has passed.
    pub fn flush(&self, error: &str, force: bool) {
        let mut state = self.lock();
        if !force && state.last.is_some_and(|last| last.elapsed() < CHECKPOINT_EVERY) {
            return;
        }
        self.flush_locked(&mut state, None, error);
    }

    /// One live event (the push wrapper's half of `wrap`).
    pub fn ingest(self: &Arc<Self>, ev: &Value) {
        let mut state = self.lock();
        match state.blocks.ingest(ev, &self.run_id) {
            Save::No => {}
            Save::Now => self.flush_locked(&mut state, None, ""),
            Save::Soon if !state.timer && !state.closed => {
                state.timer = true;
                let wait = state.last.map_or(Duration::ZERO, |last| CHECKPOINT_EVERY.saturating_sub(last.elapsed()));
                let (me, generation) = (Arc::clone(self), state.generation);
                tokio::spawn(async move {
                    tokio::time::sleep(wait).await;
                    let mut state = me.lock();
                    if state.timer && state.generation == generation && !state.closed {
                        me.flush_locked(&mut state, None, "");
                    }
                });
            }
            Save::Soon => {}
        }
    }

    pub fn blocks(&self) -> Vec<Value> {
        self.lock().blocks.0.clone()
    }

    /// `close`: the turn's own final save follows, so no checkpoint may land after it; waits
    /// out the save already under way.
    pub async fn close(&self) {
        {
            let mut state = self.lock();
            state.closed = true;
            state.timer = false;
            state.saves = None;
        }
        let writer = self.writer.lock().unwrap_or_else(PoisonError::into_inner).take();
        if let Some(writer) = writer {
            let _ = writer.await;
        }
    }
}

/// What `_emit_assistant` is told about the run.
#[derive(Default)]
pub struct Final {
    pub conv_id: String,
    pub agent_id: String,
    pub run_id: String,
    pub reply: String,
    pub ok: bool,
    pub error: String,
    pub terminal_session_id: String,
    pub status: String,
    pub streamed: bool,
    pub blocks: Vec<Value>,
    pub modes: Modes,
}

/// The end of the turn: the final row, the events before its save (the reply as text
/// deltas when it was not streamed) and after it, and what the turn answers.
pub struct Ended {
    pub message: Value,
    pub before: Vec<Value>,
    pub after: Vec<Value>,
    /// The changeset run's last status: done, or the stop reason.
    pub stop_reason: String,
    pub answer: Value,
}

/// `_emit_assistant` without its writes. `pictures`: what the agent made this turn.
pub fn final_message(f: &Final, pictures: Vec<Value>, ts: f64) -> Ended {
    let (conv, run) = (f.conv_id.as_str(), f.run_id.as_str());
    let event = |mut ev: Value| {
        f.modes.add(&mut ev);
        ev
    };
    let mut text = f.reply.trim().to_string();
    if text.is_empty() && f.blocks.is_empty() && !f.ok {
        text = format!("{} finished with no captured reply.", f.agent_id);
        if !f.error.is_empty() {
            text = format!("{text}\n\n{}", f.error);
        }
    }
    let mut before = Vec::new();
    if !f.streamed {
        let chars: Vec<char> = text.chars().collect();
        for chunk in chars.chunks(DELTA_CHARS) {
            before.push(event(json!({"type": "text_delta", "text": chunk.iter().collect::<String>(), "conv_id": conv, "run_id": run})));
        }
    }
    let mut msg = json!({"role": "assistant", "content": text, "text": text, "ts": ts, "coding_agent": f.agent_id, "run_id": run, "terminal_session_id": f.terminal_session_id});
    f.modes.add(&mut msg);
    if !f.blocks.is_empty() {
        let blocks: Vec<Value> = f
            .blocks
            .iter()
            .map(|block| {
                let open = block["type"] == "tool_call" && (block["status"] == "pending" || block["status"] == "running");
                let mut block = block.clone();
                if open {
                    block["status"] = json!("cancelled");
                    block["result"] = json!({"ok": false, "data": "", "hint": "Run ended before this tool returned."});
                }
                block
            })
            .collect();
        msg["blocks"] = json!(blocks);
    }
    if !pictures.is_empty() {
        msg["attachments"] = json!(pictures);
    }
    if !f.ok {
        msg["incomplete"] = json!(true);
        if !f.error.is_empty() {
            msg["error"] = json!(f.error);
        }
    }
    let (after, stop_reason) = if f.ok {
        let after = vec![
            event(json!({"type": "assistant_done", "conv_id": conv, "run_id": run})),
            event(json!({"type": "agent_stopped", "reason": "done", "conv_id": conv, "run_id": run})),
        ];
        (after, "done".to_string())
    } else {
        let reason = if ["needs_login", "timeout", "cancelled"].contains(&f.status.as_str()) { f.status.clone() } else { "error".into() };
        let or = |fallback: String| if f.error.is_empty() { fallback } else { f.error.clone() };
        let after = vec![
            event(json!({"type": "error", "text": or(format!("{} failed", f.agent_id)), "conv_id": conv, "run_id": run, "kept_partial": true})),
            event(json!({"type": "agent_stopped", "reason": reason, "detail": or(format!("{} {reason}", f.agent_id)), "conv_id": conv, "run_id": run})),
        ];
        (after, reason)
    };
    let mut answer = json!({"ok": f.ok, "run_id": run, "reply": text, "terminal_session_id": f.terminal_session_id, "error": f.error, "status": f.status});
    f.modes.add(&mut answer);
    Ended { message: msg, before, after, stop_reason, answer }
}

/// `_emit_assistant`: the deltas pushed, the final row saved, then the closing events
/// pushed, and on success the hub told of a private talk with a group member.
/// `images_since`: pictures made since then join the row.
pub async fn emit_assistant(api: &Api, f: &Final, images_since: f64, push: &(dyn Fn(Value) + Send + Sync)) -> Ended {
    let pictures = if images_since > 0.0 {
        let said = crate::files::reply_media::words(&f.reply, &f.blocks);
        crate::files::reply_media::of_turn(api, &f.conv_id, images_since, &said).await
    } else {
        Vec::new()
    };
    let drawn = crate::files::generated_media::with_urls(&pictures);
    let mut ended = final_message(f, pictures, crate::store::now());
    // The window shows them with the reply, not only once it reads the chat again.
    if let Some(done) = ended.after.iter_mut().find(|ev| ev["type"] == "assistant_done").filter(|_| !drawn.is_empty()) {
        done["attachments"] = json!(drawn);
    }
    for ev in &ended.before {
        push(ev.clone());
    }
    if let (Ok(chats), Ok(who)) = (api.repos.chats().await, api.repos.who().await) {
        // A row that did not save still shows: the panel keeps the turn's pushes.
        let _ = chats.upsert_run_message(who, f.conv_id.clone(), f.run_id.clone(), ended.message.clone(), crate::store::now(), None).await;
    }
    for ev in &ended.after {
        push(ev.clone());
    }
    if f.ok {
        crate::agent::teams::group_turn::announce_private_member_talk(api, &f.conv_id).await;
    }
    ended
}

/// The parity probe: `{run_id, events}` → the blocks and save after each event;
/// `{checkpoints: [{agent, run_id, blocks, reply, error, modes, ts}]}` → each row;
/// `{finals: [{…Final, ts}]}` → each end.
pub fn probe(body: &Value) -> Value {
    let text = |v: &Value, k: &str| v[k].as_str().unwrap_or_default().to_string();
    let modes = |v: &Value| Modes { requested: text(&v["modes"], "requested"), effective: text(&v["modes"], "effective") };
    let list = |name: &str| body[name].as_array().cloned().unwrap_or_default();
    let mut blocks = Blocks::default();
    let steps: Vec<Value> = list("events")
        .iter()
        .map(|ev| {
            let save = match blocks.ingest(ev, &text(body, "run_id")) {
                Save::No => Value::Null,
                Save::Now => json!("now"),
                Save::Soon => json!("soon"),
            };
            json!({"save": save, "blocks": blocks.0})
        })
        .collect();
    let blocks_of = |v: &Value| v["blocks"].as_array().cloned().unwrap_or_default();
    let checkpoints: Vec<Value> = list("checkpoints")
        .iter()
        .map(|c| checkpoint_message(&text(c, "agent"), &text(c, "run_id"), &blocks_of(c), &text(c, "reply"), &text(c, "error"), &modes(c), c["ts"].as_f64().unwrap_or(0.0)))
        .collect();
    let finals: Vec<Value> = list("finals")
        .iter()
        .map(|c| {
            let f = Final {
                conv_id: text(c, "conv_id"),
                agent_id: text(c, "agent"),
                run_id: text(c, "run_id"),
                reply: text(c, "reply"),
                ok: c["ok"].as_bool().unwrap_or(true),
                error: text(c, "error"),
                terminal_session_id: text(c, "terminal_session_id"),
                status: c["status"].as_str().unwrap_or("done").to_string(),
                streamed: c["streamed"].as_bool().unwrap_or(false),
                blocks: blocks_of(c),
                modes: modes(c),
            };
            let ended = final_message(&f, c["pictures"].as_array().cloned().unwrap_or_default(), c["ts"].as_f64().unwrap_or(0.0));
            let events: Vec<Value> = ended.before.into_iter().chain(ended.after).collect();
            json!({"message": ended.message, "events": events, "answer": ended.answer, "stop_reason": ended.stop_reason})
        })
        .collect();
    json!({"ok": true, "steps": steps, "checkpoints": checkpoints, "finals": finals})
}
