//! A chat's turn on the Rust runner, when the setting `agent_runner` says "rust": what the
//! panel's send does (`agent_turns/routing.run_message`, then `run._run_agent_loop`). The
//! person's message and the turn's reply are rows of the chats store, each event is pushed
//! as `run.py` pushes it, and a Stop is the run's own [`Cancel`].
//!
//! ponytail: `run.py`'s extras around the loop are not here yet: the token `usage` report,
//! `agent_stopped`, the reply guards (delegation / write / verify / hand-off warnings) and
//! auto-resume. The prompt is the rules with the project root; the skills, memory, plan and
//! MCP blocks join once their gather is ported.

use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};
use tokio::sync::mpsc;

use super::prompt::{assemble_system_prompt, system_prompt_parts, Platform, PromptInputs};
use super::push::to_push;
use super::run::{self, AgentEvent, BoxFuture, Cancel, Model, StepRequest, StreamEvent, ToolResult, Tools, TurnConfig, TurnInput};
use super::state::RUNS;
use super::toolsets::select_tools;
use crate::api::Api;
use crate::store::pyjson::{pystr, truthy};

pub const RUNNER_SETTING: &str = "agent_runner";

/// What each event of the turn becomes: the event, and its push (None: the panel shows nothing).
pub type Sink<'a> = &'a (dyn Fn(&AgentEvent, Option<&Value>) + Send + Sync);

fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64())
}

fn text_of(value: &Value) -> String {
    value.as_str().unwrap_or_default().to_string()
}

/// The one switch: "rust" runs chats here, anything else (default "python") in Python's runner.
/// `DUCKY_AGENT_RUNNER=rust` is that switch too: the launcher then sends the person's turns,
/// Stops and steers here (`server::TURN_PATHS`), so they must run here.
pub async fn rust_runs_chats(api: &Api) -> bool {
    if std::env::var("DUCKY_AGENT_RUNNER").is_ok_and(|who| who == "rust") {
        return true;
    }
    let Ok(settings) = api.repos.settings().await else { return false };
    let Ok(fields) = settings.load_fields().await else { return false };
    fields.get(RUNNER_SETTING).is_some_and(|v| pystr(v).trim().eq_ignore_ascii_case("rust"))
}

fn error_event(message: &str) -> StreamEvent {
    let mut event = StreamEvent::new(run::Kind::Error);
    event.error = message.to_string();
    event
}

/// `_crash_row`: the turn's partial reply, marked incomplete with its error, and after any
/// tool ran one line saying so.
/// ponytail: no auto-resume and no files-written list (the write guard is not ported).
fn crash_row(partial: Option<&Value>, error: &str, tools_run: usize) -> Value {
    let mut row = partial.and_then(Value::as_object).cloned().unwrap_or_else(|| {
        Map::from_iter([("role".to_string(), json!("assistant")), ("content".to_string(), json!("")), ("ts".to_string(), json!(now()))])
    });
    row.insert("incomplete".into(), json!(true));
    row.insert("error".into(), json!(error));
    if tools_run > 0 {
        let line = format!("**Interrupted** ({error}) after {tools_run} tool call{}. Press Resume to continue.", if tools_run == 1 { "" } else { "s" });
        let prior = row.get("content").map(pystr).unwrap_or_default().trim_end().to_string();
        row.insert("content".into(), json!(if prior.is_empty() { line } else { format!("{prior}\n\n{line}") }));
    }
    Value::Object(row)
}

/// `clear_last_interrupt`: the interrupted reply loses its `incomplete` / `error` marks and
/// keeps its partial text; an empty one, or an error row, goes, so a resume does not feed
/// the model a blank assistant. True when the chat changed.
fn clear_last_interrupt(messages: &mut Vec<Value>) -> bool {
    let (error_row, empty) = {
        let Some(last) = messages.last().and_then(Value::as_object) else { return false };
        let error_row = last.get("role").is_some_and(|r| r == "error");
        if !(last.get("incomplete").is_some_and(truthy) || error_row) {
            return false;
        }
        let said = |k: &str| last.get(k).filter(|v| truthy(v)).map(pystr).unwrap_or_default();
        let content = Some(said("content")).filter(|c| !c.is_empty()).unwrap_or_else(|| said("text"));
        (error_row, content.trim().is_empty() && said("thinking").trim().is_empty() && !last.get("blocks").is_some_and(truthy))
    };
    if empty || error_row {
        messages.pop();
    } else if let Some(last) = messages.last_mut().and_then(Value::as_object_mut) {
        last.remove("incomplete");
        last.remove("error");
    }
    true
}

/// `last_user_payload`'s text: the person's last message, the one a resume goes on from.
fn last_user_text(messages: &[Value]) -> Option<String> {
    let row = messages.iter().rev().find(|m| m["role"] == "user")?;
    let text = row.get("text").filter(|v| truthy(v)).map(pystr).unwrap_or_default();
    Some(if text.is_empty() { row.get("content").filter(|v| v.is_string()).map(pystr).unwrap_or_default() } else { text })
}

/// What a turn carries besides its text.
#[derive(Debug, Default, Clone)]
pub struct TurnExtras {
    /// `continue_interrupted`: go on from the last interrupted reply; no new person's row.
    pub resume: bool,
    /// The person's files, stored with `persist_message_attachments` on their row.
    pub attachments: Vec<Value>,
}

/// One turn of `conv_id` on `model` and `tools`: the person's row first, then the reply
/// row the run keeps (`upsert_in_flight_assistant`), each saved before its push goes out.
#[allow(clippy::too_many_arguments)]
pub async fn run_chat_turn(
    api: &Api,
    conv_id: &str,
    run_id: &str,
    mode: &str,
    text: &str,
    model: &dyn Model,
    tools: &dyn Tools,
    tool_defs: &[Value],
    cancel: Cancel,
    sink: Sink<'_>,
) -> Result<(), String> {
    run_chat_turn_with(api, conv_id, run_id, mode, text, model, tools, tool_defs, cancel, sink, TurnExtras::default()).await
}

/// [`run_chat_turn`] with a resume or the person's files. The tool list is cut to the
/// chat's tool groups (`builtin_toolsets`, `mcp_plugins`).
#[allow(clippy::too_many_arguments)]
pub async fn run_chat_turn_with(
    api: &Api,
    conv_id: &str,
    run_id: &str,
    mode: &str,
    text: &str,
    model: &dyn Model,
    tools: &dyn Tools,
    tool_defs: &[Value],
    cancel: Cancel,
    sink: Sink<'_>,
    extras: TurnExtras,
) -> Result<(), String> {
    let err = |e: crate::store::Error| format!("{e:?}");
    let chats = api.repos.chats().await.map_err(err)?;
    let who = api.repos.who().await.map_err(err)?;
    let conv = chats.conv_get(who.clone(), conv_id.to_string(), None, true).await.map_err(err)?.ok_or_else(|| format!("No chat {conv_id}"))?;
    let fields = match api.repos.settings().await {
        Ok(settings) => settings.load_fields().await.unwrap_or_default(),
        Err(_) => Map::new(),
    };
    let mut history = conv["messages"].as_array().cloned().unwrap_or_default();
    let (user_text, stored) = if extras.resume {
        if clear_last_interrupt(&mut history) {
            let doc = conv.as_object().cloned().unwrap_or_default();
            super::chat_tools::save_doc(api, doc, Some(history.clone()), false).await?;
        }
        (last_user_text(&history).ok_or("Nothing to continue")?, Vec::new())
    } else {
        let ts = now();
        let stored = if extras.attachments.is_empty() {
            Vec::new()
        } else {
            let policy = crate::files::ignore::IgnorePolicy::from_settings(&fields, Vec::new())?;
            crate::files::media::persist_message_attachments(conv_id, ts, &extras.attachments, &policy)?.0
        };
        let mut user = json!({"role": "user", "content": text, "text": text, "ts": ts});
        if !stored.is_empty() {
            user["attachments"] = json!(stored);
        }
        chats.upsert_run_message(who.clone(), conv_id.to_string(), String::new(), user, now(), None).await.map_err(err)?;
        (text.to_string(), stored)
    };

    let root = fields.get("uefn_project_root").map(text_of).unwrap_or_default();
    let inputs = PromptInputs { project_root: root.clone(), folder_project: root.is_empty(), ..PromptInputs::default() };
    let system = assemble_system_prompt(&system_prompt_parts(&inputs, Platform::this()), &[], Platform::this());
    let cfg = TurnConfig { provider: text_of(&conv["provider"]), model: text_of(&conv["model"]), fmt: None };
    let allowed = crate::tools::groups::honour_tool_groups(&conv, tool_defs);
    let input = TurnInput { user_text, user_attachments: stored, history, system, tools: select_tools(&allowed, mode == "plan"), resume: extras.resume, ..TurnInput::default() };

    let bound = model.for_chat(&conv, conv_id);
    let model = bound.as_deref().unwrap_or(model);
    let (out, mut events) = mpsc::channel(64);
    let turn = run::run_turn(&cfg, input, model, tools, cancel, out);
    let save = async {
        let mut tools_run = 0;
        while let Some(event) = events.recv().await {
            let row = match event.kind.as_str() {
                "done" => event.assistant_message.clone(),
                "error" if event.text == "Cancelled" => event.partial_message.clone(),
                "error" => Some(crash_row(event.partial_message.as_ref(), if event.text.is_empty() { "LLM error" } else { &event.text }, tools_run)),
                _ => None,
            };
            if let Some(Value::Object(mut row)) = row {
                row.insert("run_id".into(), json!(run_id));
                // A row that did not save still shows: the panel keeps the turn's pushes.
                let _ = chats.upsert_run_message(who.clone(), conv_id.to_string(), run_id.to_string(), Value::Object(row), now(), None).await;
            }
            let file_edit = match (&event.kind[..], &event.tool) {
                ("tool_end", Some(rec)) => {
                    tools_run += 1;
                    tools.file_edit(&rec.name, &rec.arguments, &rec.result)
                }
                _ => None,
            };
            let push = to_push(conv_id, run_id, &event, file_edit);
            if let Some(push) = &push {
                RUNS.note_activity(conv_id, run_id, push);
            }
            sink(&event, push.as_ref());
        }
    };
    tokio::join!(turn, save);
    Ok(())
}

/// The chat's provider: [`run_chat_turn_with`] binds it to the chat as a [`ChatGateway`].
pub struct GatewayModel;

impl Model for GatewayModel {
    fn stream(&self, request: StepRequest, cancel: Cancel) -> mpsc::Receiver<StreamEvent> {
        ChatGateway::default().stream(request, cancel)
    }

    fn for_chat(&self, conv: &Value, conv_id: &str) -> Option<Box<dyn Model>> {
        Some(Box::new(ChatGateway::of(conv, conv_id)))
    }
}

/// A chat's Store gateway: it streams in the plugin sidecar (`gateway_stream`), which
/// resolves the key there, so no key passes through here.
#[derive(Default)]
pub struct ChatGateway {
    pub provider: String,
    pub model: String,
    pub thinking_effort: String,
    pub conv_id: String,
    /// The plugin hosts; None: the app's ([`crate::plugins::pool`]).
    pub pool: Option<&'static crate::plugins::sidecar::Pool>,
}

impl ChatGateway {
    /// The gateway of chat `conv` (its `provider`, `model` and `thinking_effort`).
    pub fn of(conv: &Value, conv_id: &str) -> ChatGateway {
        let effort = text_of(&conv["thinking_effort"]);
        ChatGateway {
            provider: text_of(&conv["provider"]),
            model: text_of(&conv["model"]),
            thinking_effort: if effort.is_empty() { "off".into() } else { effort },
            conv_id: conv_id.to_string(),
            pool: None,
        }
    }
}

impl Model for ChatGateway {
    fn stream(&self, request: StepRequest, cancel: Cancel) -> mpsc::Receiver<StreamEvent> {
        let (send, events) = mpsc::channel(64);
        let Some(pool) = self.pool.or_else(crate::plugins::pool) else {
            let _ = send.try_send(error_event("The plugin host isn't running, so the chat's gateway can't answer. Restart Ducky and send again."));
            return events;
        };
        let mut body = serde_json::to_value(&request).unwrap_or_else(|_| json!({}));
        for (key, value) in [("provider", &self.provider), ("model", &self.model), ("thinking_effort", &self.thinking_effort), ("conv_id", &self.conv_id)] {
            body[key] = json!(value);
        }
        let mut raw = crate::plugins::gateway_stream(pool, body, async move { cancel.wait().await });
        tokio::spawn(async move {
            while let Some(item) = raw.recv().await {
                let event = serde_json::from_value(item).unwrap_or_else(|e| error_event(&format!("The gateway sent an event the runner can't read: {e}")));
                if send.send(event).await.is_err() {
                    return;
                }
            }
        });
        events
    }
}

/// A provider on a local address: each step is POSTed as JSON and answered with one
/// `StreamEvent` per line (the parity tests' fake provider on 127.0.0.1).
pub struct HttpModel {
    pub url: String,
}

impl Model for HttpModel {
    fn stream(&self, request: StepRequest, cancel: Cancel) -> mpsc::Receiver<StreamEvent> {
        let (send, events) = mpsc::channel(64);
        let (url, body) = (self.url.clone(), serde_json::to_string(&request).unwrap_or_default());
        tokio::spawn(async move {
            let ask = async { reqwest::Client::new().post(url).header("Content-Type", "application/json").body(body).send().await?.text().await };
            let answer = tokio::select! {
                answer = ask => answer,
                _ = cancel.wait() => return,
            };
            let lines: Vec<StreamEvent> = match answer {
                Ok(text) => text.lines().filter(|l| !l.trim().is_empty()).map(|l| serde_json::from_str(l).unwrap_or_else(|e| error_event(&e.to_string()))).collect(),
                Err(e) => vec![error_event(&e.to_string())],
            };
            for event in lines {
                if send.send(event).await.is_err() {
                    return;
                }
            }
        });
        events
    }
}

/// The chat's tools: Ducky's MCP server in this process (`mcp::server::Session`), as an
/// agent connected to `/mcp` with this chat's identity calls them.
pub struct McpTools(Arc<crate::mcp::server::Session>);

impl McpTools {
    /// The session and its tool list; None when the tool server can't be reached.
    pub async fn open(api: Arc<Api>, conv_id: &str, run_id: &str) -> Option<(McpTools, Vec<Value>)> {
        let identity = json!({"conv_id": conv_id, "run_id": run_id, "coding_agent": "ducky"});
        let session = crate::mcp::server::Session::open(identity, None, Some(api)).await.ok()?;
        let list = session.handle(json!({"jsonrpc": "2.0", "id": 0, "method": "tools/list", "params": {}})).await?;
        let defs = list["result"]["tools"].as_array().cloned().unwrap_or_default();
        Some((McpTools(session), defs))
    }
}

/// An MCP `tools/call` answer as the turn's result: the text parts, ok unless `isError`.
pub fn mcp_result(answer: &Value, duration_ms: i64) -> ToolResult {
    if let Some(error) = answer.get("error") {
        return ToolResult { ok: false, error: pystr(&error["message"]), duration_ms, ..ToolResult::default() };
    }
    let result = &answer["result"];
    let parts = result["content"].as_array().map(|c| c.iter().filter_map(|p| p["text"].as_str()).collect::<Vec<_>>().join("\n")).unwrap_or_default();
    if result["isError"] == true {
        ToolResult { ok: false, error: parts, duration_ms, ..ToolResult::default() }
    } else {
        ToolResult { ok: true, data: parts, duration_ms, ..ToolResult::default() }
    }
}

impl Tools for McpTools {
    fn execute<'a>(&'a self, name: &'a str, arguments: &'a Value, _cancel: Cancel) -> BoxFuture<'a, ToolResult> {
        Box::pin(async move {
            let started = Instant::now();
            let call = json!({"jsonrpc": "2.0", "id": crate::api::uuid4(), "method": "tools/call", "params": {"name": name, "arguments": arguments}});
            let answer = self.0.handle(call).await.unwrap_or_default();
            mcp_result(&answer, started.elapsed().as_millis() as i64)
        })
    }
}

/// No tool server: every call says so.
pub struct NoTools;

impl Tools for NoTools {
    fn execute<'a>(&'a self, _name: &'a str, _arguments: &'a Value, _cancel: Cancel) -> BoxFuture<'a, ToolResult> {
        Box::pin(async { ToolResult { ok: false, error: crate::mcp::server::DOWN.to_string(), ..ToolResult::default() } })
    }
}

/// The chat's run as the switch sends it here: its gateway, its tools, pushes to the windows.
pub async fn live_turn(api: Arc<Api>, conv_id: &str, mode: &str, text: &str, cancel: Cancel) {
    let run_id = RUNS.run_id(conv_id).unwrap_or_default();
    let opened = McpTools::open(Arc::clone(&api), conv_id, &run_id).await;
    let (tools, defs): (&dyn Tools, Vec<Value>) = match &opened {
        Some((tools, defs)) => (tools as &dyn Tools, defs.clone()),
        None => (&NoTools, Vec::new()),
    };
    let sink = |_: &AgentEvent, push: Option<&Value>| {
        if let Some(push) = push {
            api.publish(vec![push.clone()]);
        }
    };
    if let Err(e) = run_chat_turn(&api, conv_id, &run_id, mode, text, &GatewayModel, tools, &defs, cancel, &sink).await {
        api.publish(vec![json!({"type": "error", "text": e, "conv_id": conv_id})]);
    }
}

/// The probe: one `start_and_wait` of a Rust turn on the fake provider at `provider_url` and
/// the scripted tools of `body`; what it pushed, its turn events and the chat's rows.
pub async fn probe(api: Arc<Api>, body: &Value) -> Value {
    let (conv_id, text) = (text_of(&body["conv_id"]), text_of(&body["text"]));
    let seen: Arc<std::sync::Mutex<(Vec<Value>, Vec<Value>)>> = Arc::default();
    let turn = {
        let (api, body, seen, conv_id) = (Arc::clone(&api), body.clone(), Arc::clone(&seen), conv_id.clone());
        move |first: String, cancel: Cancel| async move {
            let model = HttpModel { url: text_of(&body["provider_url"]) };
            let tools = super::ScriptedTools::from_json(&body);
            let defs = body["tools"].as_array().cloned().unwrap_or_default();
            let run_id = RUNS.run_id(&conv_id).unwrap_or_default();
            let sink = |event: &AgentEvent, push: Option<&Value>| {
                let mut seen = seen.lock().unwrap_or_else(|e| e.into_inner());
                seen.0.push(serde_json::to_value(event).unwrap_or_default());
                seen.1.extend(push.cloned());
            };
            if let Err(e) = run_chat_turn(&api, &conv_id, &run_id, "agent", &first, &model, &tools, &defs, cancel, &sink).await {
                seen.lock().unwrap_or_else(|e| e.into_inner()).1.push(json!({"type": "error", "text": e}));
            }
        }
    };
    let outcome = super::agents::start_and_wait(&conv_id, &text, "", body["timeout_sec"].as_f64().unwrap_or(10.0), false, turn).await;
    let rows = match (api.repos.chats().await, api.repos.who().await) {
        (Ok(chats), Ok(who)) => chats.messages_get(who, conv_id.clone()).await.unwrap_or_default(),
        _ => Vec::new(),
    };
    let (events, pushes) = std::mem::take(&mut *seen.lock().unwrap_or_else(|e| e.into_inner()));
    json!({"outcome": outcome, "events": events, "pushes": pushes, "rows": rows})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows_and_results() {
        let row = crash_row(Some(&json!({"role": "assistant", "content": "half "})), "boom", 2);
        assert_eq!(row["content"], "half\n\n**Interrupted** (boom) after 2 tool calls. Press Resume to continue.");
        assert_eq!((row["incomplete"].clone(), row["error"].clone()), (json!(true), json!("boom")));
        assert_eq!(crash_row(None, "x", 0)["content"], "");
        let ok = mcp_result(&json!({"result": {"content": [{"type": "text", "text": "a"}, {"type": "text", "text": "b"}]}}), 3);
        assert_eq!((ok.ok, ok.data.as_str(), ok.duration_ms), (true, "a\nb", 3));
        assert!(!mcp_result(&json!({"result": {"isError": true, "content": [{"type": "text", "text": "bad"}]}}), 0).ok);
        assert_eq!(mcp_result(&json!({"error": {"message": "gone"}}), 0).error, "gone");
    }

    fn fake_pool() -> &'static crate::plugins::sidecar::Pool {
        use crate::plugins::sidecar::{tests::fake_host, Pool};
        Box::leak(Box::new(Pool::new(&[], |_| fake_host(Arc::default(), Arc::default(), Arc::default()), Arc::new(|_| {}))))
    }

    fn gateway(model: &str) -> ChatGateway {
        ChatGateway { provider: "fake".into(), model: model.into(), pool: Some(fake_pool()), ..ChatGateway::default() }
    }

    #[test]
    fn the_gateway_binds_to_its_chat() {
        let bound = ChatGateway::of(&json!({"provider": "openai", "model": "gpt"}), "c1");
        assert_eq!((bound.provider.as_str(), bound.model.as_str(), bound.thinking_effort.as_str(), bound.conv_id.as_str()), ("openai", "gpt", "off", "c1"));
        assert!(GatewayModel.for_chat(&json!({}), "c").is_some() && NoModel.for_chat(&json!({}), "c").is_none());
    }

    struct NoModel;
    impl Model for NoModel {
        fn stream(&self, _r: StepRequest, _c: Cancel) -> mpsc::Receiver<StreamEvent> {
            mpsc::channel(1).1
        }
    }

    #[tokio::test]
    async fn the_gateway_streams_its_events_in_order() {
        let request = StepRequest { system: "s".into(), messages: Vec::new(), tools: Vec::new() };
        let (_stop, cancel) = Cancel::new();
        let mut events = gateway("tools").stream(request, cancel);
        let mut kinds = Vec::new();
        while let Some(event) = events.recv().await {
            kinds.push(event.kind);
            if event.kind == run::Kind::ToolCalls {
                assert_eq!((event.tool_calls[0].name.as_str(), event.tool_calls[0].arguments["p"].clone()), ("read", json!(1)));
            }
        }
        assert_eq!(kinds, vec![run::Kind::TextDelta, run::Kind::ToolCalls, run::Kind::Done]);
    }

    #[tokio::test]
    async fn a_turn_on_a_gateway_that_says_hi_answers_hi() {
        let (out, mut events) = mpsc::channel(64);
        let cfg = TurnConfig { provider: "fake".into(), model: "m".into(), fmt: None };
        let input = TurnInput { user_text: "hello".into(), ..TurnInput::default() };
        let (_stop, cancel) = Cancel::new();
        run::run_turn(&cfg, input, &gateway("m"), &NoTools, cancel, out).await;
        let mut done = None;
        while let Some(event) = events.recv().await {
            if event.kind == "done" {
                done = event.assistant_message;
            }
        }
        let done = done.expect("a done event");
        assert_eq!(done["content"], "hi");
        assert_eq!(done["usage"]["input_tokens"], 3);
    }

    #[test]
    fn a_resume_goes_on_from_the_partial_reply() {
        let user = json!({"role": "user", "text": "build it", "content": [{"type": "text"}]});
        let mut chat = vec![user.clone(), json!({"role": "assistant", "content": "half", "incomplete": true, "error": "boom"})];
        assert!(clear_last_interrupt(&mut chat));
        assert_eq!(chat[1], json!({"role": "assistant", "content": "half"}));
        assert!(!clear_last_interrupt(&mut chat), "a finished reply stays");
        chat.push(json!({"role": "assistant", "content": "  ", "incomplete": true}));
        chat.push(json!({"role": "error", "content": "x"}));
        assert!(clear_last_interrupt(&mut chat) && clear_last_interrupt(&mut chat));
        assert_eq!(chat.len(), 2);
        assert_eq!(last_user_text(&chat).as_deref(), Some("build it"));
        assert_eq!(last_user_text(&[json!({"role": "user", "content": "only content"})]).as_deref(), Some("only content"));
        assert_eq!(last_user_text(&[json!({"role": "assistant"})]), None);
    }
}
