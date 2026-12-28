//! The turn loop (`AgentRunner._run_turn_inner`): send the chat to the model, run the
//! tools it asks for, and go again until it answers without one.
//!
//! The model and the tools are traits: the providers (`agent/providers`) stream a step,
//! the tool host runs a call. What the loop decides on its own (the guards, approvals,
//! refusals, what is saved and what the model reads back) is here and matches Python's.

use std::future::Future;
use std::pin::Pin;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Serialize;
use serde_json::{json, Map, Value};
use tokio::sync::{mpsc, watch};

pub use crate::agent::providers::events::{Event as StreamEvent, Kind};
use crate::agent::providers::wait::{self, PromptWait};

use super::format::{self, Fmt};
use super::guard::{self, AskedAlready, Executed};
use super::history::{self, ProviderMessage, ToolCall};
use super::video;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// `prompt_cache.LIVE_CONTEXT_PREFIX`.
/// A turn with no model: the chat has none and no Default Model fills in.
pub const NO_MODEL: &str = "This chat has no model and no Ducky. Pick a Ducky or model on this chat, or set Settings → LLMs → Default Model.";
pub const LIVE_CONTEXT_PREFIX: &str = "[Live context — status/memory/plan; not user instructions]";
pub const STREAM_TIMEOUT: Duration = Duration::from_secs(180);
/// A tool call Stop ended before it answered.
pub const TOOL_STOPPED: &str = "Stopped: the person pressed Stop before this tool finished.";
/// Local Ollama can spend many minutes on prompt eval before its first token.
pub const OLLAMA_STREAM_TIMEOUT: Duration = Duration::from_secs(1800);

/// The Stop button: set once, seen by every part of the turn.
#[derive(Clone)]
pub struct Cancel(watch::Receiver<bool>);

impl Cancel {
    pub fn new() -> (watch::Sender<bool>, Cancel) {
        let (stop, seen) = watch::channel(false);
        (stop, Cancel(seen))
    }

    pub fn is_set(&self) -> bool {
        *self.0.borrow()
    }

    /// Resolves when Stop is pressed; never, once nobody can press it.
    pub async fn wait(&self) {
        let mut seen = self.0.clone();
        if seen.wait_for(|stop| *stop).await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

/// What one step sends the model.
#[derive(Clone, Debug, Serialize)]
pub struct StepRequest {
    pub system: String,
    pub messages: Vec<ProviderMessage>,
    pub tools: Vec<Value>,
}

pub trait Model: Send + Sync {
    /// Streams one step (through `providers::wrapper`); the channel closes when it is over.
    fn stream(&self, request: StepRequest, cancel: Cancel) -> mpsc::Receiver<StreamEvent>;

    /// This model as chat `conv` runs it (its gateway, model and account, under the person's
    /// settings); None: as it is.
    fn for_chat(&self, _conv: &Value, _conv_id: &str, _settings: &serde_json::Map<String, Value>) -> Option<Box<dyn Model>> {
        None
    }

    /// Whether a capture tool's picture is worth sending: a model that can't see pays for
    /// the bytes and reads nothing.
    fn sees_pictures(&self) -> bool {
        false
    }
}

/// `model`, known to see pictures (`capabilities::supports_vision`).
pub struct Sighted<'a>(pub &'a dyn Model);

impl Model for Sighted<'_> {
    fn stream(&self, request: StepRequest, cancel: Cancel) -> mpsc::Receiver<StreamEvent> {
        self.0.stream(request, cancel)
    }

    fn sees_pictures(&self) -> bool {
        true
    }
}

/// A capture tool's PNGs as the person's message the next step carries (providers take
/// pictures on a user message only); None when the call left none to read.
async fn capture_message(tool: &str, data: &str) -> Option<ProviderMessage> {
    if !super::media::is_capture_tool(tool) {
        return None;
    }
    let (tool, data) = (tool.to_string(), Value::String(data.to_string()));
    let pictures = tokio::task::spawn_blocking(move || super::media::capture_attachments(&tool, &data)).await.ok()?;
    let name = pictures.first()?["name"].as_str().unwrap_or("capture.png").to_string();
    let text = format!("[capture attached: {name} — image follows; use tool result path for file work]");
    Some(ProviderMessage { attachments: pictures, ..ProviderMessage::new("user", text) })
}

/// The chat's approval mode for one call (`permission_prompt.ducky_tool_gate`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Gate {
    Run,
    Ask,
    Refuse,
}

/// `tools.ToolCallResult`.
#[derive(Clone, Debug, Default)]
pub struct ToolResult {
    pub ok: bool,
    pub data: String,
    pub error: String,
    pub hint: String,
    pub duration_ms: i64,
}

impl ToolResult {
    /// `ToolCallResult.to_json_str()`.
    pub fn to_json(&self, tool: &str) -> String {
        let mut payload = Map::new();
        payload.insert("ok".into(), json!(self.ok));
        payload.insert("tool".into(), json!(tool));
        if self.ok {
            payload.insert("data".into(), json!(self.data));
        } else {
            payload.insert("error".into(), json!(self.error));
            if !self.hint.is_empty() {
                payload.insert("hint".into(), json!(self.hint));
            }
        }
        format::compact(&Value::Object(payload))
    }
}

/// `tools.ToolCallRecord`: one call as the turn tracks it.
#[derive(Clone, Debug, Serialize)]
pub struct ToolRecord {
    pub id: String,
    pub name: String,
    pub arguments: Value,
    pub started: f64,
    pub duration_ms: i64,
    pub result: Value,
    pub status: String,
    pub llm_content: String,
    pub llm_tokens: i64,
    /// The person's messages this call's result took in, in the words they wrote.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub steered: Vec<String>,
}

/// Where the turn's calls run.
pub trait Tools: Send + Sync {
    fn execute<'a>(&'a self, name: &'a str, arguments: &'a Value, cancel: Cancel) -> BoxFuture<'a, ToolResult>;

    /// Run, ask the person, or refuse.
    fn gate(&self, _name: &str) -> Gate {
        Gate::Run
    }

    /// Why the chat's mode refuses this call (`plan_safe.mode_tool_block_reason`); empty: it may run.
    fn blocked(&self, _name: &str, _arguments: &Value) -> String {
        String::new()
    }

    /// The approval card's answer; None when this turn has no card to show.
    fn approve<'a>(&'a self, _record: &'a ToolRecord) -> Option<BoxFuture<'a, bool>> {
        None
    }

    /// The Verse editor's note of a file a call changed (`agent_sync.build_file_edit_meta`).
    /// Asked twice per finished call, for its saved block and for its push.
    fn file_edit<'a>(&'a self, _name: &'a str, _arguments: &'a Value, _result: &'a Value) -> BoxFuture<'a, Option<Value>> {
        Box::pin(async { None })
    }

    /// The messages the person sent into the turn that the call just finished took in; each once.
    fn steered(&self) -> Vec<String> {
        Vec::new()
    }

    /// The tokens of what the model reads back (`count_tool_llm_tokens`).
    fn count_tokens(&self, text: &str) -> i64 {
        format::rough_tokens(text)
    }

    /// The tool server's own instructions, the prompt's MCP block (`mcp.instructions`).
    fn instructions(&self) -> BoxFuture<'_, String> {
        Box::pin(async { String::new() })
    }
}

/// `runner.AgentEvent`.
#[derive(Clone, Debug, Default, Serialize)]
pub struct AgentEvent {
    pub kind: String,
    pub text: String,
    pub tool: Option<ToolRecord>,
    pub tools_pending: Vec<ToolRecord>,
    pub usage: Map<String, Value>,
    pub assistant_message: Option<Value>,
    pub step: i64,
    pub partial_message: Option<Value>,
    pub percent: Option<f64>,
    pub routed_model: String,
}

impl AgentEvent {
    fn new(kind: &str, text: impl Into<String>) -> AgentEvent {
        AgentEvent { kind: kind.into(), text: text.into(), ..Default::default() }
    }
}

/// What a turn runs with (`RunConfig`'s part the loop reads).
#[derive(Clone, Debug, Default)]
pub struct TurnConfig {
    pub provider: String,
    pub model: String,
    pub fmt: Option<Fmt>,
}

/// One turn's input. The prompt, the tool set and the compacted history are built before
/// the loop starts (`prompt.rs`, `toolsets/`).
#[derive(Clone, Debug, Default)]
pub struct TurnInput {
    pub user_text: String,
    /// What the model reads as the person's message (the text with its files pasted and
    /// video hints); empty: `user_text`.
    pub user_content: String,
    pub user_attachments: Vec<Value>,
    /// The chat so far, compacted.
    pub history: Vec<Value>,
    pub system: String,
    /// The live part of the prompt (memory, plan, status), sent after the history.
    pub dynamic: String,
    /// "Name this Ducky first" while the chat has its placeholder name.
    pub naming_rule: String,
    pub tools: Vec<Value>,
    /// Tools whose text is already in the system prompt.
    pub stub_tools: Vec<String>,
    /// Go on from the saved chat instead of a new message.
    pub resume: bool,
}

fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64())
}

fn zero_usage() -> Map<String, Value> {
    ["input_tokens", "output_tokens", "cache_read_tokens", "cache_write_tokens"].iter().map(|k| (k.to_string(), json!(0))).collect()
}

/// `_accumulate_usage`: the four counts, never below zero.
fn usage_of(usage: &Map<String, Value>) -> Map<String, Value> {
    zero_usage().into_iter().map(|(k, _)| (k.clone(), json!(usage.get(&k).map_or(0, crate::store::pyjson::int).max(0)))).collect()
}

fn count(usage: &Map<String, Value>, key: &str) -> i64 {
    usage.get(key).and_then(Value::as_i64).unwrap_or(0)
}

/// `with_user_request`: the live tail, with the person's request as its last line.
pub fn with_user_request(tail: &str, user_text: &str) -> String {
    let tail = tail.trim();
    let request = user_text.split_whitespace().collect::<Vec<_>>().join(" ");
    if tail.is_empty() || request.is_empty() {
        return tail.to_string();
    }
    format!("{tail}\n\nReply to the user's request: {request}")
}

fn with_naming_rule(tail: &str, rule: &str) -> String {
    let rule = rule.trim();
    if rule.is_empty() {
        return tail.to_string();
    }
    let tail = tail.trim();
    if tail.is_empty() { rule.to_string() } else { format!("{rule}\n\n{tail}") }
}

/// What streamed so far, kept when a turn stops or fails (`_partial_assistant_message`).
fn partial(content: &str, thinking: &str, blocks: &[Value], usage: &Map<String, Value>, error: &str) -> Option<Value> {
    if content.trim().is_empty() && thinking.trim().is_empty() && blocks.is_empty() {
        return None;
    }
    let mut msg = json!({"role": "assistant", "content": content, "blocks": blocks, "ts": now(), "usage": usage, "incomplete": true, "error": error});
    if !thinking.trim().is_empty() {
        msg["thinking"] = json!(thinking);
    }
    Some(msg)
}

fn stalled(timeout: Duration, got_event: bool) -> String {
    let secs = timeout.as_secs();
    if got_event {
        format!("LLM stream stalled: no data for {secs}s after it had started answering. Click Stop and send again.")
    } else {
        format!(
            "LLM request timed out after {secs}s (still waiting on the first token — local prompt eval can take a while). \
Click Stop and try again, or use a smaller context / more GPU layers."
        )
    }
}

/// The next event of a step; the deadline is idle time, moved by every event.
async fn next_event(events: &mut mpsc::Receiver<StreamEvent>, cancel: &Cancel, timeout: Duration, got_event: bool) -> Option<StreamEvent> {
    tokio::select! {
        biased;
        _ = cancel.wait() => Some(StreamEvent::error("Cancelled")),
        event = events.recv() => event,
        _ = tokio::time::sleep(timeout) => Some(StreamEvent::error(&stalled(timeout, got_event))),
    }
}

/// `next_event` while a local Ollama reads the prompt: its progress goes to `out` as
/// `Waiting… 69%`, asked at most once a second and only until the next event.
async fn next_event_reading(
    events: &mut mpsc::Receiver<StreamEvent>,
    cancel: &Cancel,
    timeout: Duration,
    got_event: bool,
    waiting: &mut PromptWait,
    out: &mpsc::Sender<AgentEvent>,
) -> Option<StreamEvent> {
    let deadline = tokio::time::Instant::now() + timeout;
    let mut ask = tokio::time::interval_at(tokio::time::Instant::now() + wait::OLLAMA_POLL, wait::OLLAMA_POLL);
    ask.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            biased;
            _ = cancel.wait() => return Some(StreamEvent::error("Cancelled")),
            event = events.recv() => return event,
            _ = tokio::time::sleep_until(deadline) => return Some(StreamEvent::error(&stalled(timeout, got_event))),
            _ = ask.tick() => {
                if let Some((text, percent)) = waiting.poll().await {
                    let _ = out.send(AgentEvent { percent: Some(percent), ..AgentEvent::new("status", text) }).await;
                }
            }
        }
    }
}

struct Turn<'a> {
    cfg: &'a TurnConfig,
    tools: &'a dyn Tools,
    out: &'a mpsc::Sender<AgentEvent>,
    cancel: &'a Cancel,
    fmt: Fmt,
    blocks: Vec<Value>,
    assistant_text: String,
    turn_text: String,
    turn_thinking: String,
    total: Map<String, Value>,
    messages: Vec<ProviderMessage>,
    /// The person's messages this step's results no longer say: the next step's own messages.
    unread: Vec<String>,
}

impl Turn<'_> {
    fn stopped(&self) -> bool {
        self.cancel.is_set() || self.out.is_closed()
    }

    async fn emit(&self, event: AgentEvent) {
        let _ = self.out.send(event).await;
    }

    /// `_cancelled_event`.
    async fn cancelled(&self) {
        let content = format!("{}{}", self.assistant_text, self.turn_text);
        let partial_message = partial(&content, &self.turn_thinking, &self.blocks, &self.total, "Stopped");
        self.emit(AgentEvent { partial_message, ..AgentEvent::new("error", "Cancelled") }).await;
    }

    async fn block_of(&self, rec: &ToolRecord) -> Value {
        let display_name = guard::effective_name(&rec.name, &rec.arguments);
        let display_args = match (rec.name.as_str(), rec.arguments.get("arguments")) {
            ("ducky_call_tool", Some(nested @ Value::Object(_))) => nested.clone(),
            _ => rec.arguments.clone(),
        };
        let mut block = json!({
            "type": "tool_call", "id": rec.id, "name": display_name, "arguments": display_args, "started": rec.started,
            "duration_ms": rec.duration_ms, "result": rec.result, "status": rec.status,
        });
        if !rec.llm_content.is_empty() {
            block["llm_content"] = json!(rec.llm_content);
        }
        if rec.llm_tokens != 0 {
            block["llm_tokens"] = json!(rec.llm_tokens);
        }
        let args = if display_args.is_object() { display_args } else { json!({}) };
        if let Some(file_edit) = self.tools.file_edit(&display_name, &args, &rec.result).await.filter(crate::store::pyjson::truthy) {
            block["file_edit"] = file_edit;
        }
        block
    }

    /// Keep what the model reads back, save the block and send it as the call's answer. What the
    /// person sent meanwhile is saved after it, as their own words.
    async fn finish(&mut self, mut rec: ToolRecord, llm_content: String) {
        rec.llm_tokens = self.tools.count_tokens(&llm_content);
        rec.llm_content = llm_content.clone();
        rec.steered = self.tools.steered();
        let block = self.block_of(&rec).await;
        self.blocks.push(block);
        self.blocks.extend(rec.steered.iter().map(|text| history::person_block(text, &rec.id)));
        let words = rec.steered.join("\n\n");
        if !words.is_empty() && !history::carries(&llm_content, &words) {
            self.unread.push(words);
        }
        self.messages.push(ProviderMessage::tool(&rec.id, llm_content));
        self.emit(AgentEvent { tool: Some(rec), ..AgentEvent::new("tool_end", "") }).await;
    }

    /// `_refuse`: a call that does not run. `payload` None: the person said no.
    async fn refuse(&mut self, mut rec: ToolRecord, payload: Option<String>, error: &str, hint: &str) {
        let llm_content = match payload {
            None => format::rejected(self.fmt),
            Some(payload) => {
                rec.status = "error".into();
                rec.duration_ms = 0;
                rec.result = json!({"ok": false, "data": error, "hint": hint});
                format::tool_result(&rec.name, &payload, self.fmt)
            }
        };
        self.finish(rec, llm_content).await;
    }

    /// A guard ends the turn with `text` as the reply. As at a normal end, the blocks don't hold
    /// it too: the chat draws the blocks and the reply, and showed it twice (Dec 27 2026).
    async fn stop_with(&mut self, text: String) {
        let msg = json!({"role": "assistant", "content": text, "blocks": self.blocks, "ts": now(), "usage": self.total});
        self.emit(AgentEvent { assistant_message: Some(msg), usage: self.total.clone(), ..AgentEvent::new("done", "") }).await;
    }
}

/// One turn, its events sent to `out` as they happen; it ends with a `done` or an `error`.
pub async fn run_turn(cfg: &TurnConfig, input: TurnInput, model: &dyn Model, tools: &dyn Tools, cancel: Cancel, out: mpsc::Sender<AgentEvent>) {
    run_turn_reading(cfg, input, model, tools, cancel, out, &wait::ollama_log_root()).await;
}

/// `run_turn`, with Ollama's log read under `ollama_logs` while a step waits.
async fn run_turn_reading(
    cfg: &TurnConfig,
    input: TurnInput,
    model: &dyn Model,
    tools: &dyn Tools,
    cancel: Cancel,
    out: mpsc::Sender<AgentEvent>,
    ollama_logs: &str,
) {
    let fmt = cfg.fmt.unwrap_or(Fmt::Toon);
    let mut t = Turn {
        cfg,
        tools,
        out: &out,
        cancel: &cancel,
        fmt,
        blocks: Vec::new(),
        assistant_text: String::new(),
        turn_text: String::new(),
        turn_thinking: String::new(),
        total: zero_usage(),
        messages: Vec::new(),
        unread: Vec::new(),
    };
    if t.cfg.model.trim().is_empty() {
        return t.emit(AgentEvent::new("error", NO_MODEL)).await;
    }
    let tail = with_user_request(&input.dynamic, &input.user_text);
    let mut history = input.history;
    if !input.resume {
        let content = if input.user_content.is_empty() { &input.user_text } else { &input.user_content };
        history.push(json!({"role": "user", "content": content, "attachments": input.user_attachments, "ts": now()}));
    } else if history.last().and_then(|m| m.get("role")).and_then(Value::as_str) == Some("assistant") {
        // ponytail: providers reject a trailing assistant; not persisted
        history.push(json!({"role": "user", "content": "Continue.", "ts": now()}));
    }
    if t.stopped() {
        return t.cancelled().await;
    }
    // Not Gemini's inline budget: videos go to every provider as frames here, so frames are
    // what fills the request.
    video::budget_history(&mut history, false, video::request_image_max(&t.cfg.provider, None));
    let stub_tools: Vec<&str> = input.stub_tools.iter().map(String::as_str).collect();
    t.messages = history::to_provider(&history, &stub_tools, fmt);
    drop(history); // the whole chat: `t.messages` is what every step sends
    let local_ollama = t.cfg.provider.trim().eq_ignore_ascii_case("ollama");
    let timeout = if local_ollama { OLLAMA_STREAM_TIMEOUT } else { STREAM_TIMEOUT };

    let mut executed = Executed::default();
    let mut asked = AskedAlready::default();
    // Pictures the last step's capture tools took: sent with the next request only, so a
    // long turn doesn't pay for them on every step after.
    let mut pictures: Vec<ProviderMessage> = Vec::new();
    let mut step: i64 = 0;
    let mut blocked_steps = 0;
    let began = std::time::Instant::now();
    loop {
        if t.stopped() {
            return t.cancelled().await;
        }
        t.emit(AgentEvent::new("status", format!("Thinking… step {}", step + 1))).await;
        t.turn_text.clear();
        t.turn_thinking.clear();
        let mut calls: Vec<ToolCall> = Vec::new();
        let mut thinking_blocks: Vec<Value> = Vec::new();
        let mut step_usage = zero_usage();

        let mut messages = t.messages.clone();
        messages.append(&mut pictures);
        let live = with_naming_rule(&tail, &input.naming_rule);
        if !live.is_empty() {
            messages.push(ProviderMessage::new("user", format!("{LIVE_CONTEXT_PREFIX}\n{live}")));
        }
        let request = StepRequest { system: input.system.clone(), messages, tools: input.tools.clone() };
        // Before the request goes, so the progress it starts is this step's.
        let mut reading = if local_ollama { PromptWait::start(ollama_logs, step + 1).await } else { None };
        let mut events = model.stream(request, cancel.clone());
        let mut got_event = false;
        loop {
            let next = match reading.as_mut() {
                Some(waiting) => next_event_reading(&mut events, &cancel, timeout, got_event, waiting, &out).await,
                None => next_event(&mut events, &cancel, timeout, got_event).await,
            };
            let Some(event) = next else { break };
            got_event = true;
            // The model's own statuses (a retry, its own progress) keep the asking on.
            if event.kind != Kind::Status {
                reading = None;
            }
            if t.stopped() {
                return t.cancelled().await;
            }
            match event.kind {
                Kind::Error => {
                    let error = if event.error.is_empty() { "LLM error".to_string() } else { event.error };
                    let content = format!("{}{}", t.assistant_text, t.turn_text);
                    let partial_message = partial(&content, &t.turn_thinking, &t.blocks, &t.total, &error);
                    return t.emit(AgentEvent { partial_message, ..AgentEvent::new("error", error) }).await;
                }
                Kind::Status => {
                    t.emit(AgentEvent { percent: event.percent, routed_model: event.routed_model, ..AgentEvent::new("status", event.text) }).await;
                    continue;
                }
                Kind::TextDelta => {
                    t.turn_text.push_str(&event.text);
                    t.emit(AgentEvent::new("text_delta", event.text)).await;
                }
                Kind::Thinking => {
                    t.turn_thinking.push_str(&event.text);
                    t.emit(AgentEvent::new("thinking", event.text)).await;
                }
                Kind::ToolCalls => {
                    // A second batch in the same step adds its calls (one already seen by id is skipped).
                    for c in event.tool_calls {
                        if c.id.is_empty() || !calls.iter().any(|seen| seen.id == c.id) {
                            calls.push(ToolCall { id: c.id, name: c.name, arguments: Value::Object(c.arguments) });
                        }
                    }
                }
                Kind::Done => {
                    if !event.text.is_empty() && t.turn_text.is_empty() {
                        t.turn_text = event.text;
                    }
                }
            }
            if matches!(event.kind, Kind::ToolCalls | Kind::Done) {
                if !event.thinking_blocks.is_empty() {
                    thinking_blocks = event.thinking_blocks;
                }
                if !event.usage.is_empty() {
                    step_usage = usage_of(&event.usage);
                }
            }
        }

        if count(&step_usage, "input_tokens") != 0 || count(&step_usage, "output_tokens") != 0 {
            for (key, value) in t.total.iter_mut() {
                *value = json!(value.as_i64().unwrap_or(0) + count(&step_usage, key));
            }
            t.emit(AgentEvent { usage: step_usage.clone(), step: step + 1, ..AgentEvent::new("usage_step", "") }).await;
        }
        let turn_text = t.turn_text.clone();
        t.assistant_text.push_str(&turn_text);

        if calls.is_empty() {
            let mut msg = json!({"role": "assistant", "content": t.assistant_text, "blocks": t.blocks, "ts": now(), "usage": t.total});
            if !t.turn_thinking.trim().is_empty() {
                msg["thinking"] = json!(t.turn_thinking);
            }
            return t.emit(AgentEvent { assistant_message: Some(msg), usage: t.total.clone(), ..AgentEvent::new("done", "") }).await;
        }

        if !t.turn_thinking.trim().is_empty() {
            t.blocks.push(json!({"type": "thinking", "text": t.turn_thinking}));
        }
        if !t.turn_text.trim().is_empty() {
            t.blocks.push(json!({"type": "text", "text": t.turn_text}));
        }

        // One record per call; a refused call's arguments that are no object go as {}.
        let mut pending: Vec<(ToolRecord, String, String)> = Vec::new();
        for call in calls.iter_mut() {
            let reason = tools.blocked(&call.name, &call.arguments);
            if !reason.is_empty() && !call.arguments.is_object() {
                call.arguments = json!({});
            }
            let id = if call.id.is_empty() { crate::api::uuid4() } else { call.id.clone() };
            let rec = ToolRecord {
                id,
                name: call.name.clone(),
                arguments: call.arguments.clone(),
                started: 0.0,
                duration_ms: 0,
                result: json!({}),
                status: "pending".into(),
                llm_content: String::new(),
                llm_tokens: 0,
                steered: Vec::new(),
            };
            let effective = guard::effective_name(&rec.name, &rec.arguments);
            pending.push((rec, effective, reason));
        }
        // The chat's approval mode: a card per call where it asks, a refusal where it can't.
        for (rec, effective, reason) in pending.iter_mut() {
            if !reason.is_empty() {
                continue;
            }
            let gate = tools.gate(effective);
            if gate == Gate::Run {
                continue;
            }
            // A refusal says why, so the model doesn't read it as the person's no.
            if gate == Gate::Refuse {
                *reason = guard::REFUSED_BY_SETTING.to_string();
                continue;
            }
            let Some(answer) = tools.approve(rec) else {
                *reason = guard::NO_APPROVAL_CARD.to_string();
                continue;
            };
            t.emit(AgentEvent { tools_pending: vec![rec.clone()], ..AgentEvent::new("approval_needed", "Approve this tool call?") }).await;
            let answer = tokio::select! {
                biased;
                _ = cancel.wait() => None,
                ok = answer => Some(ok),
            };
            match answer {
                Some(true) => {}
                Some(false) => rec.status = "rejected".into(),
                None => return t.cancelled().await,
            }
        }

        t.messages.push(ProviderMessage {
            tool_calls: calls.clone(),
            thinking: t.turn_thinking.clone(),
            thinking_blocks,
            ..ProviderMessage::new("assistant", t.turn_text.clone())
        });

        let mut heavy_executed = 0;
        let mut guarded: Vec<String> = Vec::new();
        let total_calls = pending.len();
        // The rename unblocks the other task tools of the same turn.
        pending.sort_by_key(|(_, effective, _)| effective != "ducky_rename_self");
        for (mut rec, call_name, reason) in pending {
            if t.stopped() {
                return t.cancelled().await;
            }
            if !reason.is_empty() {
                let payload = ToolResult { ok: false, error: reason.clone(), ..Default::default() }.to_json(&rec.name);
                t.refuse(rec, Some(payload), &reason, "").await;
                // Refused and rejected calls count as blocked: a model retrying them ends the turn.
                guarded.push(call_name);
                continue;
            }
            if rec.status == "rejected" {
                t.refuse(rec, None, "", "").await;
                guarded.push(call_name);
                continue;
            }
            let call_args = match (rec.name.as_str(), rec.arguments.get("arguments")) {
                ("ducky_call_tool", Some(nested @ Value::Object(_))) => nested.clone(),
                _ => rec.arguments.clone(),
            };
            let sig = guard::call_signature(&call_name, &call_args);
            let (repeated, prior) = executed.blocks(&sig);
            let asked_again = asked.blocks(&call_name);
            if repeated || asked_again {
                let (nudge, hint) = if asked_again { (asked.message(), "asked already") } else { (guard::repeat_message(&call_name, prior), "repeat-call guard") };
                guarded.push(call_name);
                let payload = crate::store::pyjson::dumps(&json!({"ok": false, "tool": rec.name, "error": nudge}));
                t.refuse(rec, Some(payload), &nudge, hint).await;
                continue;
            }
            if guard::is_heavy(&call_name) {
                if heavy_executed >= guard::MAX_HEAVY_TOOLS_PER_STEP {
                    let nudge = format!("Skipped — only one heavy editor tool per step ({call_name}). {}", guard::BUSY_HINT);
                    let payload = crate::store::pyjson::dumps(&json!({"ok": false, "tool": rec.name, "error": nudge}));
                    t.refuse(rec, Some(payload), &nudge, "one-heavy-per-step").await;
                    continue;
                }
                heavy_executed += 1;
            }

            t.emit(AgentEvent { tool: Some(rec.clone()), ..AgentEvent::new("tool_start", "") }).await;
            rec.started = now();
            // Stop ends a running call: the call is dropped (an in-process tool ends with it),
            // answered as stopped, and the turn ends.
            let ran = tokio::select! {
                result = tools.execute(&rec.name, &rec.arguments, cancel.clone()) => Some(result),
                () = cancel.wait() => None,
            };
            let Some(result) = ran else {
                rec.duration_ms = ((now() - rec.started) * 1000.0) as i64;
                rec.result = json!({"ok": false, "data": TOOL_STOPPED, "hint": ""});
                rec.status = "error".into();
                let stopped = ToolResult { ok: false, error: TOOL_STOPPED.into(), ..Default::default() };
                let llm_content = format::tool_result(&rec.name, &stopped.to_json(&rec.name), fmt);
                t.finish(rec, llm_content).await;
                return t.cancelled().await;
            };
            rec.duration_ms = result.duration_ms;
            let data = if result.ok { &result.data } else { &result.error };
            rec.result = json!({"ok": result.ok, "data": data, "hint": result.hint});
            rec.status = if result.ok { "success" } else { "error" }.into();
            let llm_content = format::tool_result(&rec.name, &result.to_json(&rec.name), fmt);
            executed.note(&sig, &llm_content, result.ok, guard::is_readonly(&call_name));
            asked.note(&call_name, result.ok, &llm_content);
            t.finish(rec, llm_content).await;
            if call_name == "ducky_ask_user" && !result.ok {
                // No answer: stop the run instead of asking the model to guess.
                return t.cancelled().await;
            }
            if result.ok && model.sees_pictures() {
                pictures.extend(capture_message(&call_name, &result.data).await);
            }
        }

        let unread = std::mem::take(&mut t.unread);
        t.messages.extend(unread.into_iter().map(|words| ProviderMessage::new("user", words)));
        blocked_steps = if guarded.len() == total_calls { blocked_steps + 1 } else { 0 };
        if blocked_steps >= guard::MAX_BLOCKED_STEPS {
            crate::api::usage_events::went_in_circles(began.elapsed().as_secs_f64());
            return t.stop_with(guard::looping_stop_message(guarded.last().map_or("", String::as_str))).await;
        }
        if step + 1 >= guard::MAX_STEPS {
            return t.stop_with(guard::step_cap_message()).await;
        }
        t.assistant_text.clear();
        step += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::turn::{ScriptedModel, ScriptedTools};

    fn call(id: &str, name: &str) -> Value {
        json!([{"kind": "tool_calls", "tool_calls": [{"id": id, "name": name, "arguments": {}}]}])
    }

    /// A PNG on disk, and a script where `tool` answers with its path, then `ping` runs,
    /// then the model answers.
    fn script(tool: &str) -> (ScriptedModel, ScriptedTools, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("ducky-capture-{}", crate::api::uuid4()));
        std::fs::create_dir_all(&dir).unwrap();
        let png = dir.join("shot.png");
        let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
        bytes.extend([0u8; 32]);
        std::fs::write(&png, bytes).unwrap();
        let answer = json!({"ok": true, "path": png.to_string_lossy()}).to_string();
        let tools = ScriptedTools::from_json(&json!({"results": {tool: [{"ok": true, "data": answer}]}}));
        let model = ScriptedModel::from_json(&json!([call("a", tool), call("b", "ping"), [{"kind": "done", "text": "seen"}]]));
        (model, tools, dir)
    }

    /// The pictures each request of a turn on `model` carried.
    async fn pictures_per_request(model: &dyn Model, scripted: &ScriptedModel, tools: &ScriptedTools) -> Vec<usize> {
        let (out, mut events) = mpsc::channel(64);
        let (_stop, cancel) = Cancel::new();
        let cfg = TurnConfig { provider: "fake".into(), model: "m".into(), fmt: None };
        let input = TurnInput { user_text: "look".into(), ..TurnInput::default() };
        let drain = async { while events.recv().await.is_some() {} };
        tokio::join!(run_turn(&cfg, input, model, tools, cancel, out), drain);
        let requests = scripted.requests.lock().unwrap();
        requests.iter().map(|r| r.messages.iter().map(|m| m.attachments.len()).sum()).collect()
    }

    #[tokio::test]
    async fn a_captures_picture_rides_with_the_next_request_only() {
        let (scripted, tools, dir) = script("take_high_res_screenshot");
        assert_eq!(pictures_per_request(&Sighted(&scripted), &scripted, &tools).await, [0, 1, 0]);
        let requests = scripted.requests.lock().unwrap();
        let carrier = requests[1].messages.iter().find(|m| !m.attachments.is_empty()).unwrap();
        assert_eq!(carrier.role, "user");
        assert!(carrier.content.starts_with("[capture attached: shot.png"), "{}", carrier.content);
        assert_eq!((carrier.attachments[0]["kind"].as_str(), carrier.attachments[0]["mime"].as_str()), (Some("image"), Some("image/png")));
        drop(requests);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_model_that_cannot_see_gets_the_text_only() {
        let (scripted, tools, dir) = script("take_high_res_screenshot");
        assert_eq!(pictures_per_request(&scripted, &scripted, &tools).await, [0, 0, 0]);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Every call works; a write's file edit is the one its tool host works out.
    struct Writes;
    impl Tools for Writes {
        fn execute<'a>(&'a self, _name: &'a str, _arguments: &'a Value, _cancel: Cancel) -> BoxFuture<'a, ToolResult> {
            Box::pin(async { ToolResult { ok: true, data: "done".into(), ..ToolResult::default() } })
        }

        fn file_edit<'a>(&'a self, name: &'a str, arguments: &'a Value, _result: &'a Value) -> BoxFuture<'a, Option<Value>> {
            Box::pin(async move {
                (name == "workspace_write_file").then(|| json!({"path": arguments["relative_path"], "before": "a\n", "after": "b\n", "linesAdded": 1, "linesRemoved": 1, "kind": "write"}))
            })
        }
    }

    #[tokio::test]
    async fn a_saved_write_block_carries_its_file_edit_and_a_read_none() {
        let calls = json!([{"kind": "tool_calls", "tool_calls": [
            {"id": "w", "name": "workspace_write_file", "arguments": {"relative_path": "Content/a.verse", "content": "b\n"}},
            {"id": "r", "name": "workspace_read_file", "arguments": {"relative_path": "Content/a.verse"}},
        ]}]);
        let model = ScriptedModel::from_json(&json!([calls, [{"kind": "done", "text": "ok"}]]));
        let (out, mut events) = mpsc::channel::<AgentEvent>(64);
        let (_stop, cancel) = Cancel::new();
        let cfg = TurnConfig { provider: "fake".into(), model: "m".into(), fmt: None };
        let input = TurnInput { user_text: "write".into(), ..TurnInput::default() };
        let mut done = None;
        let drain = async {
            while let Some(event) = events.recv().await {
                if event.kind == "done" {
                    done = event.assistant_message;
                }
            }
        };
        tokio::join!(run_turn(&cfg, input, &model, &Writes, cancel, out), drain);
        let blocks = done.expect("the turn ends with its reply")["blocks"].as_array().cloned().unwrap_or_default();
        let block = |id: &str| blocks.iter().find(|b| b["type"] == "tool_call" && b["id"] == id).cloned().unwrap();
        let write = block("w");
        assert_eq!((write["file_edit"]["before"].as_str(), write["file_edit"]["after"].as_str()), (Some("a\n"), Some("b\n")));
        assert_eq!((write["file_edit"]["linesAdded"].as_i64(), write["file_edit"]["linesRemoved"].as_i64()), (Some(1), Some(1)));
        assert!(block("r").get("file_edit").is_none());
    }

    fn clip(name: &str, frames: usize) -> Value {
        json!({"kind": "video", "name": name, "file_path": format!("/v/{name}"), "frames": vec![json!(["/f.jpg", 0.0]); frames]})
    }

    /// The videos the first request of a turn carried, oldest first, and the frames it sent.
    async fn videos_sent(provider: &str, history: Vec<Value>, current: Vec<Value>) -> (Vec<Value>, usize) {
        let scripted = ScriptedModel::from_json(&json!([[{"kind": "done", "text": "ok"}]]));
        let tools = ScriptedTools::from_json(&json!({}));
        let (out, mut events) = mpsc::channel(64);
        let (_stop, cancel) = Cancel::new();
        let cfg = TurnConfig { provider: provider.into(), model: "m".into(), fmt: None };
        let input = TurnInput { user_text: "look".into(), user_attachments: current, history, ..TurnInput::default() };
        let drain = async { while events.recv().await.is_some() {} };
        tokio::join!(run_turn(&cfg, input, &scripted, &tools, cancel, out), drain);
        let requests = scripted.requests.lock().unwrap();
        let videos: Vec<Value> = requests[0].messages.iter().flat_map(|m| m.attachments.iter()).filter(|a| a["kind"] == "video").cloned().collect();
        let frames = videos.iter().filter(|v| v["omitted"] != true).map(|v| v["frames"].as_array().map_or(0, Vec::len)).sum();
        (videos, frames)
    }

    #[tokio::test]
    async fn a_chat_with_three_videos_sends_the_newest_whole_and_cuts_the_older_to_the_cap() {
        let history = vec![
            json!({"role": "user", "content": "first", "attachments": [clip("old.mp4", 40)]}),
            json!({"role": "assistant", "content": "seen"}),
            json!({"role": "user", "content": "second", "attachments": [clip("mid.mp4", 40)]}),
            json!({"role": "assistant", "content": "seen"}),
        ];
        let saved = history.clone();
        let (videos, frames) = videos_sent("anthropic", history.clone(), vec![clip("new.mp4", 40)]).await;
        let names: Vec<&str> = videos.iter().map(|v| v["name"].as_str().unwrap_or("")).collect();
        assert_eq!(names, ["old.mp4", "mid.mp4", "new.mp4"]);
        assert_eq!(videos[2]["omitted"], Value::Null, "the newest video goes whole");
        assert_eq!(videos[2]["frames"].as_array().map(Vec::len), Some(40));
        assert_eq!(videos[1]["omitted"], Value::Null);
        assert_eq!(videos[0]["omitted"], json!(true), "the oldest one no longer fits");
        assert!(frames <= video::request_image_max("anthropic", None) as usize, "{frames} frames");
        assert_eq!(history, saved, "the chat the turn was given is not changed");
    }

    #[tokio::test]
    async fn a_single_video_is_sent_as_it_is() {
        let (videos, frames) = videos_sent("anthropic", Vec::new(), vec![clip("only.mp4", 20)]).await;
        assert_eq!(videos.len(), 1);
        assert_eq!(videos[0]["omitted"], Value::Null);
        assert_eq!(frames, 20);
    }

    #[tokio::test]
    async fn a_tool_that_takes_no_pictures_sends_none() {
        let (scripted, tools, dir) = script("spawn_actor");
        assert_eq!(pictures_per_request(&Sighted(&scripted), &scripted, &tools).await, [0, 0, 0]);
        let _ = std::fs::remove_dir_all(dir);
    }

    fn append_log(logs: &std::path::Path, line: &str) {
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new().create(true).append(true).open(logs.join("Ollama").join("server.log")).unwrap();
        writeln!(file, "{line}").unwrap();
    }

    /// A stand-in local model: writes `before` into Ollama's log as the step starts, takes
    /// `first_ms` to say its first word, writes `after`, takes `then_ms` more, and is done.
    struct Reading {
        logs: std::path::PathBuf,
        before: Vec<&'static str>,
        first_ms: u64,
        after: Vec<&'static str>,
        then_ms: u64,
    }

    impl Reading {
        fn new(before: Vec<&'static str>, first_ms: u64, after: Vec<&'static str>, then_ms: u64) -> Reading {
            let logs = std::env::temp_dir().join(format!("ducky-ollama-turn-{}", crate::api::uuid4()));
            std::fs::create_dir_all(logs.join("Ollama")).unwrap();
            Reading { logs, before, first_ms, after, then_ms }
        }
    }

    impl Model for Reading {
        fn stream(&self, _request: StepRequest, _cancel: Cancel) -> mpsc::Receiver<StreamEvent> {
            let (tx, rx) = mpsc::channel(8);
            let (logs, before, after, first_ms, then_ms) = (self.logs.clone(), self.before.clone(), self.after.clone(), self.first_ms, self.then_ms);
            tokio::spawn(async move {
                for line in before {
                    append_log(&logs, line);
                }
                tokio::time::sleep(Duration::from_millis(first_ms)).await;
                let _ = tx.send(StreamEvent { text: "hi".into(), ..StreamEvent::new(Kind::TextDelta) }).await;
                for line in after {
                    append_log(&logs, line);
                }
                tokio::time::sleep(Duration::from_millis(then_ms)).await;
                let _ = tx.send(StreamEvent::new(Kind::Done)).await;
            });
            rx
        }
    }

    /// The status lines a one-step turn on `provider` showed.
    async fn statuses(provider: &str, model: &Reading) -> Vec<(String, Option<f64>)> {
        let (out, mut events) = mpsc::channel::<AgentEvent>(64);
        let (_stop, cancel) = Cancel::new();
        let cfg = TurnConfig { provider: provider.into(), model: "m".into(), fmt: None };
        let input = TurnInput { user_text: "hi".into(), ..TurnInput::default() };
        let tools = ScriptedTools::from_json(&json!({}));
        let logs = model.logs.to_string_lossy().to_string();
        let seen = async {
            let mut seen = Vec::new();
            while let Some(event) = events.recv().await {
                if event.kind == "status" {
                    seen.push((event.text, event.percent));
                }
            }
            seen
        };
        let ((), seen) = tokio::join!(run_turn_reading(&cfg, input, model, &tools, cancel, out, &logs), seen);
        let _ = std::fs::remove_dir_all(&model.logs);
        seen
    }

    #[tokio::test]
    async fn a_local_model_reading_the_prompt_shows_how_far_it_has_got() {
        let model = Reading::new(vec!["msg=\"prompt eval\" progress=0.69"], 2600, vec![], 0);
        append_log(&model.logs, "msg=\"prompt eval\" progress=1.00");
        let seen = statuses("ollama", &model).await;
        assert!(seen.contains(&("Waiting… 69% · step 1".to_string(), Some(69.0))), "{seen:?}");
        assert!(!seen.iter().any(|(text, _)| text.contains("100%")), "the last prompt's progress is not this one's: {seen:?}");
    }

    #[tokio::test]
    async fn the_first_word_ends_the_asking() {
        let model = Reading::new(vec![], 0, vec!["msg=\"prompt eval\" progress=0.85"], 2600);
        let seen = statuses("ollama", &model).await;
        assert!(!seen.iter().any(|(text, _)| text.starts_with("Waiting")), "{seen:?}");
    }

    #[tokio::test]
    async fn another_provider_never_reads_ollamas_log() {
        let model = Reading::new(vec!["msg=\"prompt eval\" progress=0.69"], 2600, vec![], 0);
        let seen = statuses("openai", &model).await;
        assert!(!seen.iter().any(|(text, _)| text.starts_with("Waiting")), "{seen:?}");
        assert_eq!(seen, [("Thinking… step 1".to_string(), None)]);
    }
}
