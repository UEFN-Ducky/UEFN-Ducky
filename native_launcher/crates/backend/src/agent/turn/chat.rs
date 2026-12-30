//! A chat's turn on the Rust runner: what the
//! panel's send does (`agent_turns/routing.run_message`, then `run._run_agent_loop`). The
//! person's message and the turn's reply are rows of the chats store, each event is pushed
//! as `run.py` pushes it, and a Stop is the run's own [`Cancel`].
//!
//! `_run_agent_loop`'s extras are here too: each model call's `usage` (kept in the chat's
//! `token_usage`), the reply guards (delegation / files written / verified / hand-off),
//! one automatic Continue after a service hiccup, the plan ticks a reply with invented files
//! did not earn reopened, a crash's log entry, and when the turn ends `agent_stopped`, its
//! changeset closed and its alert.
//!
//! ponytail: the Ducky AI limit's switch to Claude Code is `panel_chats::errors`'. Every
//! run here alerts as a person's own: none is started quiet (`_quiet_runs`) yet.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};
use tokio::sync::mpsc;

use super::evidence;
use super::history::clear_last_interrupt;
use crate::agent::cli::tick_claim;
use super::guards::{self, TurnGuards};
use super::prompt::{system_prompt_parts, Platform, PromptInputs};
use super::usage;
use super::push::to_push;
use super::run::{self, AgentEvent, BoxFuture, Cancel, Model, StepRequest, StreamEvent, ToolResult, Tools, TurnConfig, TurnInput};
use super::state::RUNS;
use super::toolsets::select_tools;
use crate::api::Api;
use crate::store::pyjson::{pystr, truthy};

/// What each event of the turn becomes: the event, and its push (None: the panel shows nothing).
pub type Sink<'a> = &'a (dyn Fn(&AgentEvent, Option<&Value>) + Send + Sync);

fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64())
}

fn text_of(value: &Value) -> String {
    value.as_str().unwrap_or_default().to_string()
}

fn error_event(message: &str) -> StreamEvent {
    let mut event = StreamEvent::new(run::Kind::Error);
    event.error = message.to_string();
    event
}

/// `_crash_row`: the turn's partial reply, marked incomplete with its error, and after any
/// tool ran one line saying what ran, the files written and what happens next.
fn crash_row(partial: Option<&Value>, error: &str, tools_run: usize, written: &BTreeSet<String>, auto_resume: bool) -> Value {
    let mut row = partial.and_then(Value::as_object).cloned().unwrap_or_else(|| {
        Map::from_iter([("role".to_string(), json!("assistant")), ("content".to_string(), json!("")), ("ts".to_string(), json!(now()))])
    });
    row.insert("incomplete".into(), json!(true));
    row.insert("error".into(), json!(error));
    if tools_run > 0 {
        let mut line = format!("**Interrupted** ({error}) after {tools_run} tool call{}", if tools_run == 1 { "" } else { "s" });
        if written.is_empty() {
            line.push_str("; no files written.");
        } else {
            let shown: Vec<String> = written.iter().take(8).map(|f| format!("`{f}`")).collect();
            let more = if written.len() > 8 { format!(" and {} more", written.len() - 8) } else { String::new() };
            line.push_str(&format!("; files written: {}{more}.", shown.join(", ")));
        }
        line.push_str(if auto_resume { " Resuming in 60 s." } else { " Press Resume to continue." });
        let prior = row.get("content").map(pystr).unwrap_or_default().trim_end().to_string();
        row.insert("content".into(), json!(if prior.is_empty() { line } else { format!("{prior}\n\n{line}") }));
    }
    Value::Object(row)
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

/// How much of a person's files one message pastes whole for the chat's model: a bigger file
/// goes by its saved path, for the model to read in parts (0: its window is unknown, so whole).
#[derive(Debug, Default, Clone)]
pub struct FileRoom {
    model: String,
    provider: String,
    inline_tokens: i64,
}

impl FileRoom {
    /// The room in chat `conv`, run by `agent` ("ducky" or a coding agent's id).
    async fn of(api: &Api, conv: &Value, fields: &Map<String, Value>, attachments: &[Value], agent: &str) -> FileRoom {
        if !attachments.iter().any(|a| a["kind"] == "file") {
            return FileRoom::default();
        }
        let (model, provider) = (text_of(&conv["model"]), text_of(&conv["provider"]));
        let models = super::pricing::Models::load(api).await;
        let inline_tokens = crate::agent_host::attachments::send_limits(&models, fields, &provider, &model, agent).inline_tokens;
        FileRoom { model, provider, inline_tokens }
    }

    /// `text` with each of `files` after it, whole or by its saved path under `dir`.
    fn blocks(&self, text: &str, files: &[Value], stored: &mut [Value], dir: &str) -> String {
        let count = |t: &str| super::context::count_tokens(t, &self.model, &self.provider);
        crate::agent_host::attachments::add_file_blocks(text, files, stored, dir, self.inline_tokens, &count)
    }
}

/// A new turn's person row (`routing.py`'s send): the files saved under the chat
/// (`persist_message_attachments`, a video's upload resolved there), the text the model reads
/// (each file whole or by path as `room` allows, a coding agent's video hints, the pictures
/// that could not be saved) and the attachments as a gateway step takes them
/// ([`crate::files::media::for_model`]).
pub async fn person_turn(conv_id: &str, text: &str, attachments: &[Value], fields: &Map<String, Value>, room: FileRoom, coding_agent: bool) -> Result<(Value, String, Vec<Value>), String> {
    use crate::files::media;
    let ts = now();
    if attachments.is_empty() {
        return Ok((json!({"role": "user", "content": text, "text": text, "ts": ts}), text.to_string(), Vec::new()));
    }
    let policy = crate::files::ignore::IgnorePolicy::from_settings(fields, Vec::new())?;
    let (conv_id, text, raw) = (conv_id.to_string(), text.to_string(), attachments.to_vec());
    let made = tokio::task::spawn_blocking(move || {
        let (mut stored, failed) = media::persist_message_attachments(&conv_id, ts, &raw, &policy)?;
        let files: Vec<Value> = raw.iter().filter(|a| a["kind"] == "file").map(|a| json!({"kind": "file", "name": a["name"], "text": a["text"]})).collect();
        let dir = media::conversations_dir().join(&conv_id).to_string_lossy().into_owned();
        let mut content = room.blocks(&text, &files, &mut stored, &dir);
        let mut extra: Vec<String> = Vec::new();
        if coding_agent {
            extra.extend(stored.iter().filter(|r| r["kind"] == "video").map(|r| media::video_hint(r, &conv_id)));
        }
        extra.push(media::failed_attachments_line(&failed));
        for line in extra.into_iter().filter(|l| !l.is_empty()) {
            content = if content.is_empty() { line } else { format!("{content}\n\n{line}") };
        }
        let runtime: Vec<Value> = stored.iter().filter(|r| r["kind"] != "file").filter_map(|r| media::for_model(r, &conv_id, &policy)).collect();
        let mut user = json!({"role": "user", "content": content, "text": text, "ts": ts});
        if !stored.is_empty() {
            user["attachments"] = json!(stored);
        }
        Ok::<_, String>((user, content, runtime))
    });
    made.await.map_err(|e| e.to_string())?
}

/// The chat so far with each person's saved files as a model step takes them (pictures'
/// bytes, videos' files on disk): stored rows only name their file under the chat.
async fn with_model_attachments(conv_id: &str, history: Vec<Value>, fields: &Map<String, Value>) -> Vec<Value> {
    let has_files = |m: &Value| m["role"] == "user" && m["attachments"].as_array().is_some_and(|a| !a.is_empty());
    if !history.iter().any(has_files) {
        return history;
    }
    let Ok(policy) = crate::files::ignore::IgnorePolicy::from_settings(fields, Vec::new()) else { return history };
    let conv_id = conv_id.to_string();
    let fallback = history.clone();
    let hydrated = tokio::task::spawn_blocking(move || {
        history
            .into_iter()
            .map(|mut m| {
                if has_files(&m) {
                    let atts: Vec<Value> = m["attachments"].as_array().into_iter().flatten().filter_map(|a| crate::files::media::for_model(a, &conv_id, &policy)).collect();
                    m["attachments"] = json!(atts);
                }
                m
            })
            .collect()
    });
    hydrated.await.unwrap_or(fallback)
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
/// chat's tool groups (`builtin_toolsets`, `mcp_plugins`). Every turn that starts ends with
/// one `agent_stopped` push: "done", "cancelled" or "error" (its detail the error).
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
    let started = Instant::now();
    let mut stop = ("error".to_string(), String::new());
    let ran = turn_body(api, conv_id, run_id, mode, text, model, tools, tool_defs, cancel, sink, extras, &mut stop).await;
    if let Err(e) = &ran {
        stop.1 = e.clone();
    }
    let push = stopped_push(conv_id, run_id, &stop.0, &stop.1);
    RUNS.note_activity(conv_id, run_id, &push);
    sink(&AgentEvent { kind: "agent_stopped".into(), text: stop.0.clone(), ..AgentEvent::default() }, Some(&push));
    end_of_run(api, conv_id, run_id, &stop.0, &pystr(&push["detail"]), started.elapsed().as_secs_f64()).await;
    ran
}

/// Said when a chat over its model's window was shortened and sent again.
pub const CHAT_SHORTENED: &str = "This chat was too long, so I shortened it.";
/// A chat still over the window after one shortening: only a fresh chat goes on from here.
pub const CHAT_STILL_TOO_LONG: &str = "This chat is still too long for this model, even shortened. Start a fresh chat to go on.";

/// `PHONE_PUSH_MIN_SECONDS`: a reply quicker than this was most likely watched: no alert.
const ALERT_AFTER_S: f64 = 20.0;

/// `close_changeset_run`'s status for a stop reason.
fn changeset_status(reason: &str) -> &'static str {
    use crate::files::journal::{STATUS_CANCELLED, STATUS_DONE, STATUS_ERROR};
    match reason {
        "done" => STATUS_DONE,
        "cancelled" | "stopped" => STATUS_CANCELLED,
        _ => STATUS_ERROR,
    }
}

/// `_alert_after_run`'s alert: (status, level) for a failure, or a finish after long work;
/// None for a team member's run (its hub announces) and the rest.
fn run_alert(reason: &str, elapsed_s: f64, member: bool) -> Option<(&'static str, &'static str)> {
    match reason {
        _ if member => None,
        "error" | "timeout" => Some(("Stopped with an error.", "error")),
        "done" if elapsed_s >= ALERT_AFTER_S => Some(("Finished.", "ok")),
        _ => None,
    }
}

/// `_push_agent_stopped`'s tail: `close_changeset_run`, then `_alert_after_run` (the run's
/// `chat.turn`, and its alert).
async fn end_of_run(api: &Api, conv_id: &str, run_id: &str, reason: &str, detail: &str, elapsed_s: f64) {
    let fields = match api.repos.settings().await {
        Ok(settings) => settings.load_fields().await.unwrap_or_default(),
        Err(_) => Map::new(),
    };
    let root = fields.get("uefn_project_root").map(pystr).unwrap_or_default();
    close_changeset(api, root.trim(), run_id, reason).await;
    crate::api::usage_events::run_end(api, run_id, reason, detail, "").await;
    let doc = match (api.repos.chats().await, api.repos.who().await) {
        (Ok(chats), Ok(who)) => chats.conv_get(who, conv_id.to_string(), None, false).await.ok().flatten(),
        _ => None,
    };
    let Some(doc) = doc else { return };
    if let Some((status, level)) = run_alert(reason, elapsed_s, !text_of(&doc["parent_conv_id"]).is_empty()) {
        let title = Some(text_of(&doc["title"]).trim().to_string()).filter(|t| !t.is_empty()).unwrap_or_else(|| "Your ducky".into());
        let alert = crate::notify::Alert { title, status: status.into(), level: level.into(), kind: "chat".into(), target_id: conv_id.into(), detail: String::new() };
        crate::notify::alert(api, alert);
    }
}

/// `close_changeset_run`: the run's changeset in project `root` gets its last status; no
/// project or no changeset: nothing.
async fn close_changeset(api: &Api, root: &str, run_id: &str, reason: &str) {
    if run_id.is_empty() || root.is_empty() {
        return;
    }
    let Ok(store) = api.repos.store().await else { return };
    let ledger = crate::files::journal::Ledger::new(store.clone(), tokio::runtime::Handle::current());
    let (root, run_id, status) = (crate::files::paths::real_path(std::path::Path::new(root)), run_id.to_string(), changeset_status(reason));
    // Bookkeeping never fails the stop.
    let _ = tokio::task::spawn_blocking(move || ledger.end_run(&root, &run_id, status)).await;
}

/// `_push_agent_stopped`'s event: why the turn ended, and for an error what it said.
fn stopped_push(conv_id: &str, run_id: &str, reason: &str, detail: &str) -> Value {
    let mut event = json!({"type": "agent_stopped", "conv_id": conv_id, "run_id": run_id, "reason": reason});
    if !detail.is_empty() {
        event["detail"] = json!(detail);
    } else if reason == "error" {
        event["detail"] = json!("Agent errored before finishing its reply");
    }
    event
}

/// The chat's prompt: its skills, memory, plan and the tool server's instructions, as
/// `(system, live)` ([`crate::agent::providers::cache::split_system`]).
async fn system_prompt(api: &Api, conv: &Value, conv_id: &str, mode: &str, fields: &Map<String, Value>, tools: &dyn Tools, tool_defs: &[Value]) -> (String, String) {
    let doc = conv.as_object().cloned().unwrap_or_default();
    let instructions = tools.instructions().await;
    let inputs = match super::chat_tools::turn_prompt_inputs(api, &doc, conv_id, mode, instructions.clone(), tool_defs).await {
        Some(inputs) => inputs,
        None => {
            let root = fields.get("uefn_project_root").map(text_of).unwrap_or_default();
            PromptInputs { folder_project: root.is_empty(), project_root: root, mcp_instructions: instructions, ..PromptInputs::default() }
        }
    };
    let omit = omitted_segments(conv);
    let omit: Vec<&str> = omit.iter().map(String::as_str).collect();
    crate::agent::providers::cache::split_system(&system_prompt_parts(&inputs, Platform::this()), &omit, Platform::this())
}

/// The chat's `context_omit` as prompt segment ids: dropping the MCP tools also drops their
/// instructions and the tool index, as the meter counts it.
fn omitted_segments(conv: &Value) -> Vec<String> {
    let omit = super::context::context_omit_set(&conv["context_omit"]);
    let mut ids: Vec<String> = omit.iter().cloned().collect();
    if super::context::mcp_tools_omitted(&omit) {
        ids.push("mcp".into());
    }
    ids
}

/// `record_api_call` + `save_conversation`: one model call in the chat's `token_usage`, and
/// the report its `usage` push shows. Only the counts, the gateway and the model are kept.
async fn record_usage(api: &Api, conv_id: &str, call: &usage::Call) -> Option<Value> {
    let (chats, who) = (api.repos.chats().await.ok()?, api.repos.who().await.ok()?);
    // The chat as it is now (a rename during the turn stays), without its messages.
    let mut doc = chats.conv_get(who, conv_id.to_string(), None, false).await.ok()??.as_object()?.clone();
    let log = usage::record_api_call(doc.get("token_usage").unwrap_or(&Value::Null), call, now());
    let report = usage::report(&log, &[]);
    doc.insert("token_usage".into(), log);
    super::chat_tools::save_doc(api, doc, None, false).await.ok()?;
    Some(report)
}

/// `_schedule_auto_resume`: after a service hiccup in a turn that ran tools, one Continue
/// in 60 s, unless the chat moved on meanwhile. False when none is due (the crash row says
/// "Press Resume").
fn schedule_resume(api: &Api, conv_id: &str, error: &str, tools_run: usize, mode: &str) -> bool {
    use crate::panel_chats::errors;
    if tools_run == 0 || !errors::is_transient(error) {
        return false;
    }
    let Some(api) = api.handle() else { return false };
    if !errors::RESUMES.lock().unwrap_or_else(|e| e.into_inner()).schedule(conv_id, now()) {
        return false;
    }
    let (conv_id, error, mode) = (conv_id.to_string(), error.to_string(), if mode == "plan" { "plan" } else { "agent" });
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_secs_f64(errors::AUTO_RESUME_DELAY_S)).await;
        let doc = match (api.repos.chats().await, api.repos.who().await) {
            (Ok(chats), Ok(who)) => chats.conv_get(who, conv_id.clone(), None, true).await.ok().flatten(),
            _ => None,
        };
        if doc.is_some_and(|doc| errors::still_due(&doc, &error)) {
            let _ = crate::workflows::services::method(&api, "continue_interrupted", json!({"conv_id": conv_id, "mode": mode})).await;
        }
    });
    true
}

/// `_continue_on_claude_code`: the Ducky AI plan limit carries the chat on with Claude Code
/// (Opus 5.5) when this PC's last detect found it ready; else the chat hears why it stops.
fn continue_on_claude_code(api: &Api, conv_id: &str, mode: &str) {
    use crate::panel_chats::errors;
    let Some(api) = api.handle() else { return };
    let (conv_id, mode) = (conv_id.to_string(), if mode == "plan" { "plan" } else { "agent" });
    tokio::spawn(async move {
        let detect = tokio::task::spawn_blocking(|| crate::agent::cli::agents::read_saved_detect(&crate::app_data_dir())).await.ok().flatten();
        if !detect.is_some_and(|d| errors::fallback_ready(&d)) {
            api.publish(vec![json!({"type": "error", "text": errors::QUOTA_NO_FALLBACK, "conv_id": conv_id})]);
            return;
        }
        let doc = match (api.repos.chats().await, api.repos.who().await) {
            (Ok(chats), Ok(who)) => chats.conv_get(who, conv_id.clone(), None, false).await.ok().flatten(),
            _ => None,
        };
        let Some(Value::Object(mut doc)) = doc else { return };
        errors::quota_fallback(&mut doc);
        if super::chat_tools::save_doc(&api, doc, None, true).await.is_err() {
            return;
        }
        api.publish(vec![json!({"type": "status", "text": errors::QUOTA_SWITCHED, "conv_id": conv_id})]);
        let _ = crate::workflows::services::method(&api, "continue_interrupted", json!({"conv_id": conv_id, "mode": mode})).await;
    });
}

#[allow(clippy::too_many_arguments)]
async fn turn_body(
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
    stop: &mut (String, String),
) -> Result<(), String> {
    let err = |e: crate::store::Error| format!("{e:?}");
    let chats = api.repos.chats().await.map_err(err)?;
    let who = api.repos.who().await.map_err(err)?;
    let mut conv = chats.conv_get(who.clone(), conv_id.to_string(), None, true).await.map_err(err)?.ok_or_else(|| format!("No chat {conv_id}"))?;
    let fields = match api.repos.settings().await {
        Ok(settings) => settings.load_fields().await.unwrap_or_default(),
        Err(_) => Map::new(),
    };
    if text_of(&conv["model"]).trim().is_empty() {
        // A chat made with no Ducky and no model runs on the Default Model (Settings → LLMs).
        let default = fields.get("default_model").map(pystr).unwrap_or_default();
        if let Some(choice) = default_api_model(&crate::agent::teams::seats::catalog().await, &default) {
            conv["model"] = json!(choice.model);
            conv["provider"] = json!(choice.provider);
        }
    }
    let mut history = conv["messages"].as_array().cloned().unwrap_or_default();
    let (user_text, user_content, stored) = if extras.resume {
        if clear_last_interrupt(&mut history) {
            let doc = conv.as_object().cloned().unwrap_or_default();
            super::chat_tools::save_doc(api, doc, Some(history.clone()), false).await?;
        }
        (last_user_text(&history).ok_or("Nothing to continue")?, String::new(), Vec::new())
    } else {
        let room = FileRoom::of(api, &conv, &fields, &extras.attachments, "ducky").await;
        let (user, content, runtime) = person_turn(conv_id, text, &extras.attachments, &fields, room, false).await?;
        chats.upsert_run_message(who.clone(), conv_id.to_string(), String::new(), user, now(), None).await.map_err(err)?;
        (text.to_string(), content, runtime)
    };
    // The runner's epoch compaction: a long chat folds into its summary first, and the model
    // gets that summary and the messages after it, as the meter counts them.
    let (summary, through) = match super::chat_tools::compact_before_turn(api, conv_id).await {
        Some(memory) => memory,
        None => (text_of(&conv["context_summary"]), conv["context_summary_through"].as_i64().unwrap_or(0)),
    };
    let full = history;
    let history = super::meter::compacted(&full, &summary, through, conv_id);
    let history = with_model_attachments(conv_id, history, &fields).await;
    // Settings' "dedupe exact blocks": a long block pasted twice is sent once, on this turn and
    // every later one. The saved rows (above) keep what the person wrote.
    let (user_text, user_content, history) = if super::extras::dedupe_on(&fields) {
        let once = |text: &str| super::extras::dedupe_exact_blocks(text, super::extras::DEFAULT_MIN_CHARS);
        (once(&user_text), once(&user_content), super::extras::dedupe_history(history))
    } else {
        (user_text, user_content, history)
    };

    let (system, dynamic) = system_prompt(api, &conv, conv_id, mode, &fields, tools, tool_defs).await;
    let cfg = TurnConfig { provider: text_of(&conv["provider"]), model: text_of(&conv["model"]), fmt: None };
    let allowed = crate::tools::groups::honour_tool_groups(&conv, tool_defs);
    let tools_off = super::context::mcp_tools_omitted(&super::context::context_omit_set(&conv["context_omit"]));
    let tool_list = if tools_off { Vec::new() } else { select_tools(&allowed, mode == "plan") };
    let mut input = TurnInput { user_text, user_content, user_attachments: stored, history, system, dynamic, tools: tool_list, resume: extras.resume, ..TurnInput::default() };

    // The guards' inputs: the chat's role, and the checks this run passes (`gates::after`).
    let toolsets: Option<Vec<String>> = conv["builtin_toolsets"].as_array().map(|ids| ids.iter().map(pystr).collect());
    let delegator = guards::is_delegator(&guards::profile_details(&text_of(&conv["ducky_personality"]), &text_of(&conv["when_to_use"])), toolsets.as_deref());
    let (app, scope) = (crate::app_data_dir(), (conv_id.to_string(), run_id.to_string()));
    evidence::bind(&app, &scope).await;

    let bound = model.for_chat(&conv, conv_id, &fields);
    drop(conv); // the whole chat: not kept while the turn runs
    let model = bound.as_deref().unwrap_or(model);
    // A capture tool's picture goes only to a model listed as seeing pictures.
    let sighted = run::Sighted(model);
    let models = super::pricing::Models::load(api).await;
    let model: &dyn Model = if super::capabilities::supports_vision(&models, &cfg.provider, &cfg.model) { &sighted } else { model };
    // The steps completed before this turn, read before it starts: read at its first tick's
    // tool_start instead, a tool that finishes first counted its own tick as done before.
    let done_before = tick_claim::completed_steps(api, conv_id, "").await;
    let images_since = now();
    let started = Instant::now();
    // What the person sends into this turn is saved with its reply (`Tools::steered`).
    let _keeping = crate::panel_chats::steer::keep(conv_id);
    // A chat over the model's window is shortened and sent once more; never twice.
    let mut shortened = false;
    loop {
        let mut retry_with: Option<(String, i64)> = None;
        let (out, mut events) = mpsc::channel(64);
        let turn = Box::pin(run::run_turn(&cfg, input.clone(), model, tools, cancel.clone(), out));
        let save = async {
            let mut watch = TurnGuards::default();
            // The plan ticks this turn made.
            let mut ticked: Vec<String> = Vec::new();
            let mut first_token_s: Option<f64> = None;
            let mut live = InFlight::default();
            while let Some(event) = events.recv().await {
                if first_token_s.is_none() && matches!(event.kind.as_str(), "text_delta" | "thinking") {
                    first_token_s = Some(started.elapsed().as_secs_f64());
                }
                // Pushes this event adds before its own: the guards' warnings, a call's usage.
                let mut said: Vec<Value> = Vec::new();
                let row = match event.kind.as_str() {
                    "done" => {
                        *stop = ("done".into(), String::new());
                        match &event.assistant_message {
                            Some(msg) => {
                                // ponytail: the compile counts as available, so a lone offline Verse scan is no proof.
                                let has_evidence = evidence::has_evidence(&app, &scope, evidence::verse_build_available()).await;
                                let undone = match guards::fake_write_warning(msg, &watch.writes) {
                                    Some(_) => {
                                        let mine: Vec<String> = ticked.iter().filter(|s| !done_before.contains(*s)).cloned().collect();
                                        let written: Vec<String> = watch.writes.written.iter().cloned().collect();
                                        tick_claim::undo_unearned_ticks(api, conv_id, run_id, &mine, &guards::reply_text(msg), &written, "").await
                                    }
                                    None => None,
                                };
                                let (msg, warnings) = watch.finish(msg, delegator, has_evidence, |_| undone);
                                said.extend(warnings.into_iter().map(|w| json!({"type": "delegation_warning", "text": w, "conv_id": conv_id})));
                                Some(msg)
                            }
                            None => None,
                        }
                    }
                    "error" if event.text == "Cancelled" => {
                        *stop = ("cancelled".into(), String::new());
                        event.partial_message.clone()
                    }
                    "error" => {
                        let reply = if event.text.is_empty() { "LLM error" } else { &event.text };
                        // After a tool ran the chat has new work in it: shortening could lose it.
                        let too_long = crate::api::usage_events::turn_reason(reply) == "context_full" && watch.tools_run == 0;
                        if too_long && !shortened {
                            if let Some(memory) = super::chat_tools::shorten_after_too_long(api, conv_id).await {
                                retry_with = Some(memory);
                                let push = json!({"type": "status", "text": CHAT_SHORTENED, "conv_id": conv_id});
                                RUNS.note_activity(conv_id, run_id, &push);
                                sink(&AgentEvent { kind: "status".into(), text: CHAT_SHORTENED.into(), ..AgentEvent::default() }, Some(&push));
                                continue;
                            }
                        }
                        let error = if too_long { CHAT_STILL_TOO_LONG } else { reply };
                        *stop = ("error".into(), error.to_string());
                        let partial = event.partial_message.as_ref().unwrap_or(&Value::Null);
                        let chars = |key: &str| partial[key].as_str().map_or(0, |t| t.chars().count());
                        let crash = crate::app_services::agent_crash_log::Crash {
                            conv_id, provider: &cfg.provider, model: &cfg.model, error, thinking_chars: chars("thinking"), answer_chars: chars("content"),
                            elapsed_s: started.elapsed().as_secs_f64(), first_token_s,
                        };
                        crate::app_services::agent_crash_log::record_crash(api, crash).await;
                        let auto = schedule_resume(api, conv_id, error, watch.tools_run, mode);
                        if crate::agent::providers::wrapper::is_plan_limit(error) {
                            continue_on_claude_code(api, conv_id, mode);
                        }
                        Some(crash_row(event.partial_message.as_ref(), error, watch.tools_run, &watch.writes.written, auto))
                    }
                    "usage_step" => {
                        let n = |k: &str| event.usage.get(k).and_then(Value::as_i64).unwrap_or(0);
                        let call = usage::Call {
                            input_tokens: n("input_tokens"), output_tokens: n("output_tokens"), step: event.step,
                            cache_read_tokens: n("cache_read_tokens"), cache_write_tokens: n("cache_write_tokens"),
                            provider: cfg.provider.clone(), model: cfg.model.clone(), cost_usd: None,
                        };
                        if let Some(report) = record_usage(api, conv_id, &call).await {
                            said.push(usage::usage_event(conv_id, &report, call.input_tokens, call.output_tokens, event.step, &Value::Object(event.usage.clone())));
                        }
                        None
                    }
                    _ => None,
                };
                // The turn's last row (done, stopped or failed) shows the pictures its tools made.
                let mut attached: Vec<Value> = Vec::new();
                if let Some(Value::Object(mut row)) = row {
                    row.insert("run_id".into(), json!(run_id));
                    attached = attach_pictures(&mut row, &turn_pictures(conv_id, images_since).await);
                    // A row that did not save still shows: the panel keeps the turn's pushes.
                    let _ = chats.upsert_run_message(who.clone(), conv_id.to_string(), run_id.to_string(), Value::Object(row), now(), None).await;
                }
                for push in &said {
                    RUNS.note_activity(conv_id, run_id, push);
                    sink(&AgentEvent { kind: text_of(&push["type"]), text: text_of(&push["text"]), ..AgentEvent::default() }, Some(push));
                }
                let file_edit = match (&event.kind[..], &event.tool) {
                    ("tool_start", Some(rec)) => {
                        watch.tool_start(rec);
                        None
                    }
                    ("tool_end", Some(rec)) => {
                        watch.tool_end(rec);
                        // The turn's `chat.turn` counts every call, and its failures besides.
                        crate::api::usage_events::turn_tool(run_id, false);
                        if rec.status != "success" {
                            crate::api::usage_events::turn_tool(run_id, true);
                        }
                        ticked.extend(tick_claim::ticked_steps(&rec.name, &rec.arguments, &rec.status, &rec.result));
                        // The reply so far is saved after each call, so a crash keeps the turn's calls.
                        let mut row = live.after_tool(rec);
                        row["run_id"] = json!(run_id);
                        let _ = chats.upsert_run_message(who.clone(), conv_id.to_string(), run_id.to_string(), row, now(), None).await;
                        tools.file_edit(&rec.name, &rec.arguments, &rec.result).await
                    }
                    ("text_delta", _) => {
                        live.text(&event.text);
                        crate::panel_chats::steer::said(conv_id, &event.text);
                        None
                    }
                    _ => None,
                };
                let mut push = to_push(conv_id, run_id, &event, file_edit);
                if let Some(push) = push.as_mut().filter(|_| !attached.is_empty()) {
                    push["attachments"] = json!(attached);
                }
                if let Some(push) = &push {
                    RUNS.note_activity(conv_id, run_id, push);
                }
                sink(&event, push.as_ref());
            }
        };
        tokio::join!(turn, save);
        let Some((summary, through)) = retry_with else { break };
        shortened = true;
        let history = with_model_attachments(conv_id, super::meter::compacted(&full, &summary, through, conv_id), &fields).await;
        input.history = if super::extras::dedupe_on(&fields) { super::extras::dedupe_history(history) } else { history };
    }
    evidence::reset(&scope);
    Ok(())
}

/// The pictures this chat's tools made since `since` (a generated image, a capture): a
/// coding agent's reply carries them (`runner._emit_assistant`), Ducky's own did not.
async fn turn_pictures(conv_id: &str, since: f64) -> Vec<Value> {
    let conv = conv_id.to_string();
    tokio::task::spawn_blocking(move || crate::files::generated_media::turn_attachments(&conv, since)).await.unwrap_or_default()
}

/// `pictures` join the row's own attachments, each once; the row's whole list, empty when it
/// has none.
fn attach_pictures(row: &mut Map<String, Value>, pictures: &[Value]) -> Vec<Value> {
    let mut all: Vec<Value> = row.get("attachments").and_then(Value::as_array).cloned().unwrap_or_default();
    for picture in pictures {
        if !all.iter().any(|kept| kept["generated"] == picture["generated"]) {
            all.push(picture.clone());
        }
    }
    if !all.is_empty() {
        row.insert("attachments".into(), json!(all));
    }
    all
}

/// The reply a built-in turn has made so far (`upsert_in_flight_assistant`'s row): its text
/// and the calls that finished, in order. The turn's own row replaces it when it ends; the
/// boot heal marks one a closed app left behind.
#[derive(Default)]
struct InFlight {
    content: String,
    unsaid: String,
    blocks: Vec<Value>,
}

impl InFlight {
    fn text(&mut self, delta: &str) {
        self.content.push_str(delta);
        self.unsaid.push_str(delta);
    }

    /// The row after `rec` finished.
    fn after_tool(&mut self, rec: &run::ToolRecord) -> Value {
        let said = std::mem::take(&mut self.unsaid);
        if !said.trim().is_empty() {
            self.blocks.push(json!({"type": "text", "text": said}));
        }
        self.blocks.push(json!({
            "type": "tool_call", "id": rec.id, "name": rec.name, "arguments": rec.arguments, "started": rec.started,
            "duration_ms": rec.duration_ms, "result": rec.result, "status": rec.status, "llm_content": rec.llm_content,
        }));
        self.blocks.extend(rec.steered.iter().map(|text| super::history::person_block(text, &rec.id)));
        json!({"role": "assistant", "content": self.content, "blocks": self.blocks, "ts": now(), "incomplete": true})
    }
}

/// The Default Model when it is an API model this built-in turn can call; None for none
/// or a coding agent's (that one runs only on a chat seated on its agent).
fn default_api_model(catalog: &crate::agent::providers::models::Catalog, default: &str) -> Option<crate::agent::providers::models::Choice> {
    let choice = crate::agent::providers::models::resolve_model_strict(catalog, &json!([]), default.trim()).ok()?;
    (choice.coding_agent == "ducky" && !choice.model.is_empty()).then_some(choice)
}

/// The chat's provider: [`run_chat_turn_with`] binds it to the chat as a [`ChatGateway`].
pub struct GatewayModel;

impl Model for GatewayModel {
    fn stream(&self, request: StepRequest, cancel: Cancel) -> mpsc::Receiver<StreamEvent> {
        ChatGateway::default().stream(request, cancel)
    }

    fn for_chat(&self, conv: &Value, conv_id: &str, settings: &Map<String, Value>) -> Option<Box<dyn Model>> {
        Some(Box::new(ChatGateway { cache: cache_switches(settings), ..ChatGateway::of(conv, conv_id) }))
    }
}

/// Settings → LLMs' two cache switches, both on until switched off: the cache markers and
/// Anthropic's one-hour lifetime. A gateway plugin's own setting wins over them in the host.
fn cache_switches(settings: &Map<String, Value>) -> (bool, bool) {
    let on = |key: &str| settings.get(key).is_none_or(truthy);
    (on("prompt_caching_enabled"), on("anthropic_extended_cache_ttl"))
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
    /// Who the call is billed to on the usage pages: the host binds it around the call.
    pub usage: crate::agent::providers::usage_log::Attribution,
    /// Settings' [`cache_switches`]: markers, one-hour lifetime.
    pub cache: (bool, bool),
}

impl ChatGateway {
    /// The gateway of chat `conv` (its `provider`, `model` and `thinking_effort`).
    pub fn of(conv: &Value, conv_id: &str) -> ChatGateway {
        let effort = text_of(&conv["thinking_effort"]);
        let first = |keys: &[&str]| keys.iter().map(|key| text_of(&conv[*key]).trim().to_string()).find(|text| !text.is_empty()).unwrap_or_default();
        let agent = first(&["coding_agent", "provider"]);
        ChatGateway {
            provider: text_of(&conv["provider"]),
            model: text_of(&conv["model"]),
            thinking_effort: if effort.is_empty() { "off".into() } else { effort },
            conv_id: conv_id.to_string(),
            pool: None,
            usage: crate::agent::providers::usage_log::Attribution {
                agent: if agent.is_empty() { "ducky".into() } else { agent },
                conv_id: conv_id.to_string(),
                ducky_label: first(&["ducky_name", "title"]),
            },
            cache: (true, true),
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
        // The system prompt is the frozen part of the chat's prompt, so it is what a gateway
        // may mark for its cache; the host turns the markers on only where the gateway's
        // promptCaching setting says so.
        let (enable_cache, anthropic_extended_ttl) = self.cache;
        let cache = crate::agent::providers::cache::Payload {
            frozen_system: request.system.clone(),
            prompt_cache_key: self.conv_id.clone(),
            enable_cache,
            anthropic_extended_ttl,
            ..Default::default()
        };
        let mut body = serde_json::to_value(&request).unwrap_or_else(|_| json!({}));
        for (key, value) in [("provider", &self.provider), ("model", &self.model), ("thinking_effort", &self.thinking_effort), ("conv_id", &self.conv_id)] {
            body[key] = json!(value);
        }
        body["cache"] = serde_json::to_value(&cache).unwrap_or(Value::Null);
        body["usage"] = serde_json::to_value(&self.usage).unwrap_or(Value::Null);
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
pub struct McpTools {
    session: Arc<crate::mcp::server::Session>,
    conv_id: String,
    /// The turn's own mode: Plan and Ask refuse every call that is not a read ([`Tools::blocked`]).
    mode: String,
    catalog: super::toolsets::Catalog,
    api: Arc<Api>,
    edits: FileEdits,
}

/// A write call's file edit, by the call (its tool and arguments): the file's text read
/// before the call ran, then the edit once worked out, which the saved block and the push
/// both show.
#[derive(Default)]
pub struct FileEdits(std::sync::Mutex<std::collections::HashMap<String, Edit>>);

enum Edit {
    Before(Option<String>),
    Done(Option<Value>),
}

/// Calls nobody asked about twice (the push is skipped when the window is gone) go once
/// the map holds this many.
const MAX_EDITS: usize = 64;

impl FileEdits {
    fn held(&self) -> std::sync::MutexGuard<'_, std::collections::HashMap<String, Edit>> {
        self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn keep(&self, key: String, edit: Edit) {
        let mut held = self.held();
        if held.len() >= MAX_EDITS {
            held.clear();
        }
        held.insert(key, edit);
    }

    /// Before a call runs: what its file holds now, for a write tool.
    pub async fn before(&self, api: &Arc<Api>, name: &str, arguments: &Value) {
        let (tool, args) = effective_call(name, arguments);
        if crate::verse_editor::agent_sync::is_write_tool(&tool) {
            let before = crate::verse_editor::agent_sync::before_write(api, &tool, &args).await;
            self.keep(edit_key(&tool, &args), Edit::Before(before));
        }
    }

    /// After it ran: its file edit, worked out once; None for a failed call or one that is
    /// no write.
    pub async fn after(&self, api: &Arc<Api>, name: &str, arguments: &Value, result: &Value) -> Option<Value> {
        let (tool, args) = effective_call(name, arguments);
        if result["ok"] != true || !crate::verse_editor::agent_sync::is_write_tool(&tool) {
            return None;
        }
        let key = edit_key(&tool, &args);
        let held = self.held().remove(&key);
        let before = match held {
            Some(Edit::Done(edit)) => return edit,
            Some(Edit::Before(before)) => before,
            None => None,
        };
        let edit = crate::verse_editor::agent_sync::file_edit_for_call(api, &tool, &args, result, before).await;
        self.keep(key, Edit::Done(edit.clone()));
        edit
    }
}

/// The tool a call runs and its arguments, `ducky_call_tool` judged by the tool it wraps.
fn effective_call(name: &str, arguments: &Value) -> (String, Value) {
    let args = match (name, arguments.get("arguments")) {
        ("ducky_call_tool", Some(nested @ Value::Object(_))) => nested.clone(),
        _ if arguments.is_object() => arguments.clone(),
        _ => json!({}),
    };
    (super::guard::effective_name(name, arguments), args)
}

fn edit_key(tool: &str, args: &Value) -> String {
    format!("{tool}\n{args}")
}

impl McpTools {
    /// The session and its tool list, as the chat's `identity`; None when the tool server
    /// can't be reached.
    pub async fn open(api: Arc<Api>, identity: Value, mode: &str) -> Option<(McpTools, Vec<Value>)> {
        let conv_id = text_of(&identity["conv_id"]);
        let session = crate::mcp::server::Session::open(identity, None, Some(Arc::clone(&api))).await.ok()?;
        let list = session.handle(json!({"jsonrpc": "2.0", "id": 0, "method": "tools/list", "params": {}})).await?;
        let defs = list["result"]["tools"].as_array().cloned().unwrap_or_default();
        let catalog = defs.iter().filter_map(|d| Some((d["name"].as_str()?.to_string(), d.clone()))).collect();
        Some((McpTools { session, conv_id, mode: mode.to_string(), catalog, api, edits: FileEdits::default() }, defs))
    }
}

/// Why the turn's `mode` refuses this call, `ducky_call_tool` judged by the tool it wraps
/// (`toolsets::mode_tool_block_reason`); empty: it may run. The built-in turn writes no run
/// checkpoint, so the tool server's own gate (`mcp::gates::calling_mode`) reads "agent": this
/// is where its Plan and Ask modes hold.
pub fn turn_block_reason(mode: &str, catalog: &super::toolsets::Catalog, name: &str, arguments: &Value) -> String {
    let mode = mode.trim().to_lowercase();
    let mode = if mode.is_empty() { "agent" } else { mode.as_str() };
    super::toolsets::mode_tool_block_reason(mode, name, arguments, catalog, false)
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
            // Before the clock starts: the read is the row's, not the tool's.
            self.edits.before(&self.api, name, arguments).await;
            let started = Instant::now();
            let call = json!({"jsonrpc": "2.0", "id": crate::api::uuid4(), "method": "tools/call", "params": {"name": name, "arguments": arguments}});
            let answer = self.session.handle(call).await.unwrap_or_default();
            mcp_result(&answer, started.elapsed().as_millis() as i64)
        })
    }

    fn blocked(&self, name: &str, arguments: &Value) -> String {
        turn_block_reason(&self.mode, &self.catalog, name, arguments)
    }

    fn file_edit<'a>(&'a self, name: &'a str, arguments: &'a Value, result: &'a Value) -> BoxFuture<'a, Option<Value>> {
        Box::pin(self.edits.after(&self.api, name, arguments, result))
    }

    fn steered(&self) -> Vec<String> {
        crate::panel_chats::steer::taken(&self.conv_id)
    }

    /// The server's `initialize` instructions, the prompt's MCP block.
    fn instructions(&self) -> BoxFuture<'_, String> {
        Box::pin(async move {
            let answer = self.session.handle(json!({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {}})).await.unwrap_or_default();
            text_of(&answer["result"]["instructions"])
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

/// A chat run by a coding agent (Claude Code, Codex, Cursor...): the person's row is saved
/// here, then the turn runs in the plugin host (`coding_agent_turn`, Python's
/// `run_coding_agent_message`), whose pushes reach the windows as the host's events.
/// `Ok(false)`: the chat is Ducky's own, so the caller runs it on its gateway.
pub async fn coding_agent_turn(api: &Api, conv_id: &str, run_id: &str, mode: &str, text: &str, extras: &TurnExtras, cancel: Cancel) -> Result<bool, String> {
    let err = |e: crate::store::Error| format!("{e:?}");
    let chats = api.repos.chats().await.map_err(err)?;
    let who = api.repos.who().await.map_err(err)?;
    let conv = chats.conv_get(who.clone(), conv_id.to_string(), None, true).await.map_err(err)?.ok_or_else(|| format!("No chat {conv_id}"))?;
    let agent = crate::agent::cli::agents::agent_key(&text_of(&conv["coding_agent"])).replace(' ', "_");
    if agent.is_empty() || agent == "ducky" || agent == "embedded" || agent == "default" {
        return Ok(false);
    }
    let Some(pool) = crate::plugins::pool() else {
        return Err("The plugin host isn't running, so this chat's coding agent can't start. Restart Ducky and send again.".into());
    };
    let turn_text = if extras.resume {
        let mut history = conv["messages"].as_array().cloned().unwrap_or_default();
        if clear_last_interrupt(&mut history) {
            super::chat_tools::save_doc(api, conv.as_object().cloned().unwrap_or_default(), Some(history), false).await?;
        }
        "Continue.".to_string()
    } else {
        let fields = match api.repos.settings().await {
            Ok(settings) => settings.load_fields().await.unwrap_or_default(),
            Err(_) => Map::new(),
        };
        // The agent reads its videos and big files itself: their paths ride in the text.
        let room = FileRoom::of(api, &conv, &fields, &extras.attachments, &agent).await;
        let (user, content, _runtime) = person_turn(conv_id, text, &extras.attachments, &fields, room, true).await?;
        chats.upsert_run_message(who, conv_id.to_string(), String::new(), user, now(), None).await.map_err(err)?;
        content
    };
    // Context checkpoints: the note goes on top; an unanswered last one compacts first.
    // A cold team session on a small login starts fresh instead: nothing to ask about its size.
    let cold_start = crate::agent::teams::small_plan::cold_team_session(api, &conv).await;
    let (turn_text, compact_first) = if cold_start { (turn_text, false) } else { crate::panel_chats::context_checkpoint::for_turn(api, &conv, turn_text).await };
    let turn_text = crate::terminals::manager::MANAGER.running_note(conv_id).await + &turn_text;
    let body = json!({"conv_id": conv_id, "run_id": run_id, "text": turn_text, "model": text_of(&conv["model"]), "mode": mode, "compact_first": compact_first, "cold_start": cold_start});
    // The whole chat was read for the lines above; the agent may now work for hours.
    drop(conv);
    crate::plugins::coding_agent_turn(pool, body, async move { cancel.wait().await }).await?;
    Ok(true)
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
    fn the_saved_reply_so_far_has_every_finished_call_in_order() {
        let rec = |id: &str| run::ToolRecord {
            id: id.into(), name: "ping".into(), arguments: json!({}), started: 1.0, duration_ms: 2, result: json!({"ok": true}),
            status: "success".into(), llm_content: "ok".into(), llm_tokens: 1, steered: Vec::new(),
        };
        let mut live = InFlight::default();
        live.text("Looking. ");
        live.after_tool(&rec("a"));
        let row = live.after_tool(&rec("b"));
        assert_eq!(row["incomplete"], true);
        assert_eq!(row["content"], "Looking. ");
        let kinds: Vec<&str> = row["blocks"].as_array().unwrap().iter().map(|b| b["type"].as_str().unwrap()).collect();
        assert_eq!(kinds, ["text", "tool_call", "tool_call"]);
        assert_eq!((row["blocks"][1]["id"].as_str(), row["blocks"][2]["id"].as_str()), (Some("a"), Some("b")));
    }

    #[test]
    fn an_omitted_part_is_left_out_of_the_turns_prompt() {
        let skill_off = omitted_segments(&json!({"context_omit": ["skill"]}));
        assert_eq!(skill_off, ["skill"]);
        let tools_off = omitted_segments(&json!({"context_omit": ["tools"]}));
        assert!(["mcp", "tool_index", "mcp_tools"].iter().all(|id| tools_off.iter().any(|x| x == id)), "{tools_off:?}");
        assert!(omitted_segments(&json!({})).is_empty());
        let mut parts = Map::new();
        parts.insert("skill".into(), json!("SKILL-INDEX-TEXT"));
        let omit: Vec<&str> = skill_off.iter().map(String::as_str).collect();
        let assemble = super::super::prompt::assemble_system_prompt;
        assert!(!assemble(&parts, &omit, Platform::Windows).contains("SKILL-INDEX-TEXT"));
        assert!(assemble(&parts, &[], Platform::Windows).contains("SKILL-INDEX-TEXT"));
    }

    #[test]
    fn rows_and_results() {
        let none = BTreeSet::new();
        let row = crash_row(Some(&json!({"role": "assistant", "content": "half "})), "boom", 2, &none, false);
        assert_eq!(row["content"], "half\n\n**Interrupted** (boom) after 2 tool calls; no files written. Press Resume to continue.");
        assert_eq!((row["incomplete"].clone(), row["error"].clone()), (json!(true), json!("boom")));
        assert_eq!(crash_row(None, "x", 0, &none, false)["content"], "");
        let written = BTreeSet::from(["a.verse".to_string()]);
        assert_eq!(crash_row(None, "x", 1, &written, true)["content"], "**Interrupted** (x) after 1 tool call; files written: `a.verse`. Resuming in 60 s.");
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
    fn a_chat_with_no_model_takes_an_api_default_model_only() {
        let catalog: crate::agent::providers::models::Catalog = serde_json::from_value(json!({
            "coding_agents": ["claude_code"], "api_backends": ["openai"],
            "agents": {"claude_code": {"models": ["opus"], "logged_in": true}}, "api_models": {"openai": ["gpt"]},
        }))
        .unwrap();
        let picked = default_api_model(&catalog, "openai:gpt").unwrap();
        assert_eq!((picked.model.as_str(), picked.provider.as_str()), ("gpt", "openai"));
        assert!(default_api_model(&catalog, "claude_code:opus").is_none());
        assert!(default_api_model(&catalog, "").is_none());
    }

    #[test]
    fn the_gateway_binds_to_its_chat() {
        let bound = ChatGateway::of(&json!({"provider": "openai", "model": "gpt"}), "c1");
        assert_eq!((bound.provider.as_str(), bound.model.as_str(), bound.thinking_effort.as_str(), bound.conv_id.as_str()), ("openai", "gpt", "off", "c1"));
        assert_eq!((bound.usage.agent.as_str(), bound.usage.conv_id.as_str(), bound.usage.ducky_label.as_str()), ("openai", "c1", ""));
        let named = ChatGateway::of(&json!({"provider": "anthropic", "ducky_name": "Builder", "title": "t"}), "c2");
        assert_eq!(named.usage.ducky_label, "Builder");
        assert_eq!(ChatGateway::of(&json!({}), "c3").usage.agent, "ducky");
        assert!(GatewayModel.for_chat(&json!({}), "c", &Map::new()).is_some() && NoModel.for_chat(&json!({}), "c", &Map::new()).is_none());
    }

    #[test]
    fn a_file_over_the_models_room_goes_by_its_saved_path_to_read_in_parts() {
        let big = "a line of words\n".repeat(4_000);
        let files = [json!({"kind": "file", "name": "big.txt", "text": big}), json!({"kind": "file", "name": "small.txt", "text": "two words"})];
        let saved = || vec![json!({"kind": "file", "name": "big.txt", "path": "attachments/1_big.txt"}), json!({"kind": "file", "name": "small.txt", "path": "attachments/1_small.txt"})];
        let room = FileRoom { model: "gpt-5".into(), provider: "openai".into(), inline_tokens: 500 };
        let mut stored = saved();
        let content = room.blocks("read it", &files, &mut stored, "C:/chats/c1");
        assert!(content.starts_with("read it") && content.contains("too big to paste whole") && content.contains("attachments/1_big.txt"), "{content}");
        assert!(!content.contains(&big) && content.contains("two words"), "only the big one goes by path");
        assert_eq!((stored[0]["sent"].clone(), stored[1]["sent"].clone()), (json!("parts"), json!("whole")));
        // An unknown window: whole, as before.
        assert!(FileRoom::default().blocks("", &files, &mut saved(), "C:/chats/c1").contains(&big));
        // Both sends size the files for their chat's model.
        let source = include_str!("chat.rs");
        let code = &source[..source.find("mod tests {").unwrap()];
        assert_eq!((code.matches("FileRoom::of(api, &conv, &fields, &extras.attachments,").count(), code.matches("&fields, room, ").count()), (2, 2));
    }

    #[test]
    fn the_cache_switches_in_settings_reach_the_step() {
        assert_eq!(cache_switches(&Map::new()), (true, true), "both are on until switched off");
        let off = json!({"prompt_caching_enabled": false, "anthropic_extended_cache_ttl": false});
        assert_eq!(cache_switches(off.as_object().unwrap()), (false, false));
        let source = include_str!("chat.rs");
        let turn = &source[..source.find("mod tests {").unwrap()];
        assert!(turn.contains("model.for_chat(&conv, conv_id, &fields)"), "the turn hands its settings on");
    }

    struct NoModel;
    impl Model for NoModel {
        fn stream(&self, _r: StepRequest, _c: Cancel) -> mpsc::Receiver<StreamEvent> {
            mpsc::channel(1).1
        }
    }

    #[tokio::test]
    async fn each_step_sends_the_host_its_cache_payload_and_who_it_is_billed_to() {
        use crate::plugins::sidecar::{tests::fake_host, Pool};
        let seen: Arc<std::sync::Mutex<Vec<Value>>> = Arc::default();
        let rows = Arc::clone(&seen);
        let pool: &'static Pool = Box::leak(Box::new(Pool::new(&[], move |_| fake_host(Arc::default(), Arc::default(), Arc::clone(&rows)), Arc::new(|_| {}))));
        let gateway = ChatGateway { pool: Some(pool), cache: (true, false), ..ChatGateway::of(&json!({"provider": "fake", "model": "m", "ducky_name": "Builder"}), "c-cache") };
        let request = StepRequest { system: "FROZEN-PREFIX".into(), messages: Vec::new(), tools: Vec::new() };
        let (_stop, cancel) = Cancel::new();
        let mut events = gateway.stream(request, cancel);
        while events.recv().await.is_some() {}
        let sent = seen.lock().unwrap().iter().find(|row| row["op"] == "gateway_stream").cloned().expect("a gateway_stream request");
        assert_eq!((sent["cache"]["frozen_system"].clone(), sent["cache"]["dynamic_system"].clone()), (json!("FROZEN-PREFIX"), json!("")));
        assert_eq!((sent["cache"]["prompt_cache_key"].clone(), sent["cache"]["enable_cache"].clone(), sent["cache"]["anthropic_extended_ttl"].clone()), (json!("c-cache"), json!(true), json!(false)));
        assert_eq!(sent["usage"], json!({"agent": "fake", "conv_id": "c-cache", "ducky_label": "Builder"}));
        assert_eq!(sent["system"], "FROZEN-PREFIX");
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

    /// A store in a temp folder holding chat `id` on model "m".
    async fn chat_api(id: &str) -> (Arc<Api>, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("ducky-turn-{}", crate::api::uuid4()));
        std::fs::create_dir_all(&dir).unwrap();
        let api = Api::new(Arc::new(crate::store::http::Repos::new(dir.clone())), std::collections::HashMap::new());
        let doc = json!({"id": id, "title": "t", "provider": "fake", "model": "m", "updated": 1.0});
        super::super::chat_tools::save_doc(&api, doc.as_object().cloned().unwrap(), Some(Vec::new()), false).await.unwrap();
        (api, dir)
    }

    /// One turn of `id` on `steps`; its pushes. `stopped`: the person pressed Stop first.
    async fn pushes_of(api: &Api, id: &str, steps: Value, tools: &dyn Tools, stopped: bool) -> Vec<Value> {
        let seen = std::sync::Mutex::new(Vec::new());
        let sink = |_: &AgentEvent, push: Option<&Value>| seen.lock().unwrap().extend(push.cloned());
        let (stop, cancel) = Cancel::new();
        if stopped {
            let _ = stop.send(true);
        }
        let model = super::super::ScriptedModel::from_json(&steps);
        run_chat_turn(api, id, &format!("run-{id}"), "agent", "go", &model, tools, &[], cancel, &sink).await.unwrap();
        seen.into_inner().unwrap()
    }

    fn of_type<'a>(pushes: &'a [Value], kind: &str) -> Vec<&'a Value> {
        pushes.iter().filter(|p| p["type"] == kind).collect()
    }

    async fn conv(api: &Api, id: &str) -> Value {
        let (chats, who) = (api.repos.chats().await.unwrap(), api.repos.who().await.unwrap());
        chats.conv_get(who, id.to_string(), None, true).await.unwrap().unwrap()
    }

    fn tool_step(name: &str) -> Value {
        json!([{"kind": "tool_calls", "tool_calls": [{"id": "t1", "name": name, "arguments": {}}]}])
    }

    #[tokio::test]
    async fn each_model_call_pushes_its_usage_and_keeps_its_tokens() {
        let (api, dir) = chat_api("c-usage").await;
        let steps = json!([[{"kind": "text_delta", "text": "hi"}, {"kind": "done", "usage": {"input_tokens": 7, "output_tokens": 2}}]]);
        let pushes = pushes_of(&api, "c-usage", steps, &NoTools, false).await;
        let usage = of_type(&pushes, "usage");
        assert_eq!(usage.len(), 1, "{pushes:?}");
        let kept = conv(&api, "c-usage").await["token_usage"].clone();
        assert!(kept.to_string().contains('7'), "{kept}");
        assert!(!kept.to_string().contains("account"), "no account data: {kept}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn every_turn_ends_with_agent_stopped() {
        let (api, dir) = chat_api("c-stop").await;
        let done = pushes_of(&api, "c-stop", json!([[{"kind": "done", "text": "ok"}]]), &NoTools, false).await;
        assert_eq!(done.last().unwrap(), &json!({"type": "agent_stopped", "conv_id": "c-stop", "run_id": "run-c-stop", "reason": "done"}));
        let stopped = pushes_of(&api, "c-stop", json!([[{"kind": "done", "text": "ok"}]]), &NoTools, true).await;
        assert_eq!(stopped.last().unwrap()["reason"], "cancelled");
        let failed = pushes_of(&api, "c-stop", json!([[{"kind": "error", "error": "boom"}]]), &NoTools, false).await;
        assert_eq!((failed.last().unwrap()["reason"].clone(), failed.last().unwrap()["detail"].clone()), (json!("error"), json!("boom")));
        assert_eq!(stopped_push("c", "r", "error", "")["detail"], "Agent errored before finishing its reply");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_reply_that_hands_work_back_is_flagged() {
        let (api, dir) = chat_api("c-guard").await;
        let steps = json!([[{"kind": "text_delta", "text": "All verified and it compiles. Run the build to check it."}, {"kind": "done"}]]);
        let pushes = pushes_of(&api, "c-guard", steps, &NoTools, false).await;
        let warnings = of_type(&pushes, "delegation_warning");
        assert!(warnings.len() >= 2, "verify + hand-off: {pushes:?}");
        let rows = conv(&api, "c-guard").await["messages"].clone();
        let reply = rows.as_array().unwrap().last().unwrap().clone();
        assert!(reply["verify_warnings"].as_array().is_some_and(|w| w.len() >= 2), "{reply}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_hiccup_after_a_tool_resumes_by_itself_once() {
        let (api, dir) = chat_api("c-resume").await;
        let tools = super::super::ScriptedTools::default();
        let steps = || json!([tool_step("ping"), [{"kind": "error", "error": "503 Service Unavailable"}]]);
        pushes_of(&api, "c-resume", steps(), &tools, false).await;
        let last = |doc: Value| doc["messages"].as_array().unwrap().last().unwrap()["content"].as_str().unwrap_or_default().to_string();
        assert!(last(conv(&api, "c-resume").await).ends_with("after 1 tool call; no files written. Resuming in 60 s."));
        pushes_of(&api, "c-resume", steps(), &tools, false).await;
        assert!(last(conv(&api, "c-resume").await).ends_with("Press Resume to continue."), "once per chat per 10 min");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A model that keeps what each step sends, then answers as `ScriptedModel`.
    struct Recorder(super::super::ScriptedModel, std::sync::Mutex<Vec<String>>);
    impl Model for Recorder {
        fn stream(&self, request: StepRequest, cancel: Cancel) -> mpsc::Receiver<StreamEvent> {
            self.1.lock().unwrap().push(serde_json::to_string(&request.messages).unwrap_or_default());
            self.0.stream(request, cancel)
        }
    }

    /// The messages the model got for one turn of `text` on chat `id`, with `dedupe` set in Settings.
    async fn sent_with_dedupe(id: &str, dedupe: bool, text: &str, earlier: Vec<Value>) -> (Vec<Value>, Value, std::path::PathBuf) {
        let (api, dir) = chat_api(id).await;
        let fields = Map::from_iter([("prompt_dedupe_exact_blocks".to_string(), json!(dedupe)), ("memory_auto_compress".to_string(), json!(false))]);
        api.repos.settings().await.unwrap().save_fields(fields, Map::new(), None).await.unwrap();
        let doc = json!({"id": id, "title": "t", "provider": "fake", "model": "m", "updated": 1.0});
        super::super::chat_tools::save_doc(&api, doc.as_object().cloned().unwrap(), Some(earlier), false).await.unwrap();
        let model = Recorder(super::super::ScriptedModel::from_json(&json!([[{"kind": "done", "text": "ok"}]])), std::sync::Mutex::new(Vec::new()));
        let (_stop, cancel) = Cancel::new();
        run_chat_turn(&api, id, &format!("run-{id}"), "agent", text, &model, &NoTools, &[], cancel, &|_: &AgentEvent, _: Option<&Value>| {}).await.unwrap();
        let steps = model.1.into_inner().unwrap();
        assert_eq!(steps.len(), 1, "the model was called once");
        (serde_json::from_str(&steps[0]).unwrap(), conv(&api, id).await, dir)
    }

    #[tokio::test]
    async fn the_dedupe_setting_sends_a_block_pasted_twice_once() {
        let big = "P".repeat(120);
        let twice = format!("{big}\n\n{big}");
        let earlier = || vec![json!({"role": "user", "content": twice}), json!({"role": "assistant", "content": "seen"})];
        let in_each = |sent: &[Value]| sent.iter().map(|m| m["content"].to_string().matches(big.as_str()).count()).filter(|n| *n > 0).collect::<Vec<_>>();
        // On: the earlier message, the new one and the live context's last line (the request)
        // each carry the block once.
        let (sent, doc, dir) = sent_with_dedupe("c-dedupe-on", true, &twice, earlier()).await;
        assert_eq!(in_each(&sent), [1, 1, 1], "{sent:?}");
        // The saved chat keeps what the person wrote.
        let rows = doc["messages"].as_array().unwrap();
        assert_eq!(rows[0]["content"], json!(twice));
        let new_row = rows.iter().rev().find(|m| m["role"] == "user").unwrap();
        assert_eq!((new_row["content"].clone(), new_row["text"].clone()), (json!(twice), json!(twice)));
        let _ = std::fs::remove_dir_all(dir);
        // Off: each goes out as written.
        let (sent, _, dir) = sent_with_dedupe("c-dedupe-off", false, &twice, earlier()).await;
        assert_eq!(in_each(&sent), [2, 2, 2], "{sent:?}");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Chat `id` with 30 messages, below the usual shortening threshold; shortening is
    /// mechanical, so no test calls a summary model.
    async fn long_chat(id: &str) -> (Arc<Api>, std::path::PathBuf) {
        let (api, dir) = chat_api(id).await;
        let fields = Map::from_iter([("memory_auto_compress".to_string(), json!(false))]);
        api.repos.settings().await.unwrap().save_fields(fields, Map::new(), None).await.unwrap();
        let rows: Vec<Value> = (0..30).map(|n| json!({"role": if n % 2 == 0 { "user" } else { "assistant" }, "content": format!("m{n}")})).collect();
        let doc = json!({"id": id, "title": "t", "provider": "fake", "model": "m", "updated": 1.0});
        super::super::chat_tools::save_doc(&api, doc.as_object().cloned().unwrap(), Some(rows), false).await.unwrap();
        (api, dir)
    }

    fn too_long_step() -> Value {
        json!([{"kind": "error", "error": "prompt is too long: 210000 tokens > 200000 maximum"}])
    }

    #[tokio::test]
    async fn a_chat_too_long_for_its_model_is_shortened_once_and_answers() {
        let (api, dir) = long_chat("c-long").await;
        let steps = json!([too_long_step(), [{"kind": "text_delta", "text": "hi"}, {"kind": "done"}]]);
        let pushes = pushes_of(&api, "c-long", steps, &NoTools, false).await;
        assert_eq!(of_type(&pushes, "status").iter().filter(|p| p["text"] == CHAT_SHORTENED).count(), 1, "{pushes:?}");
        assert!(of_type(&pushes, "error").is_empty(), "the first failure is not shown: {pushes:?}");
        assert_eq!(pushes.last().unwrap()["reason"], "done");
        let doc = conv(&api, "c-long").await;
        assert!(doc["context_summary_through"].as_i64().unwrap_or(0) > 0, "{doc}");
        let rows = doc["messages"].as_array().unwrap();
        assert_eq!(rows.last().unwrap()["content"], "hi");
        assert!(!rows.iter().any(|m| m["incomplete"] == true), "no crash row is left behind");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_chat_still_too_long_after_shortening_says_so_once() {
        let (api, dir) = long_chat("c-longer").await;
        let steps = json!([too_long_step(), too_long_step()]);
        let pushes = pushes_of(&api, "c-longer", steps, &NoTools, false).await;
        assert_eq!(of_type(&pushes, "status").iter().filter(|p| p["text"] == CHAT_SHORTENED).count(), 1, "one retry only: {pushes:?}");
        let last = pushes.last().unwrap();
        assert_eq!((last["reason"].clone(), last["detail"].clone()), (json!("error"), json!(CHAT_STILL_TOO_LONG)));
        // A chat too short to shorten says the same at once, with no retry.
        let doc = json!({"id": "c-short", "title": "t", "provider": "fake", "model": "m", "updated": 1.0});
        super::super::chat_tools::save_doc(&api, doc.as_object().cloned().unwrap(), Some(Vec::new()), false).await.unwrap();
        let pushes = pushes_of(&api, "c-short", json!([too_long_step(), [{"kind": "done", "text": "never"}]]), &NoTools, false).await;
        assert!(of_type(&pushes, "status").iter().all(|p| p["text"] != CHAT_SHORTENED), "{pushes:?}");
        assert_eq!(pushes.last().unwrap()["detail"], CHAT_STILL_TOO_LONG);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_too_long_error_after_a_tool_ran_is_not_retried() {
        let (api, dir) = long_chat("c-long-tool").await;
        let tools = super::super::ScriptedTools::default();
        let steps = json!([tool_step("ping"), too_long_step(), [{"kind": "done", "text": "never"}]]);
        let pushes = pushes_of(&api, "c-long-tool", steps, &tools, false).await;
        assert!(of_type(&pushes, "status").iter().all(|p| p["text"] != CHAT_SHORTENED), "{pushes:?}");
        assert_eq!(pushes.last().unwrap()["reason"], "error");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// `uefn_project_root` is `dir/Isle`, an empty island folder.
    async fn with_island(api: &Api, dir: &std::path::Path) -> std::path::PathBuf {
        let root = dir.join("Isle");
        std::fs::create_dir_all(root.join("Content")).unwrap();
        let fields = Map::from_iter([("uefn_project_root".to_string(), json!(root.to_string_lossy()))]);
        api.repos.settings().await.unwrap().save_fields(fields, Map::new(), None).await.unwrap();
        root
    }

    /// A tool host that writes its file for real, its file edits kept as [`McpTools`] keeps them.
    struct Writing {
        api: Arc<Api>,
        file: std::path::PathBuf,
        edits: FileEdits,
    }
    impl Tools for Writing {
        fn execute<'a>(&'a self, name: &'a str, arguments: &'a Value, _cancel: Cancel) -> BoxFuture<'a, ToolResult> {
            Box::pin(async move {
                self.edits.before(&self.api, name, arguments).await;
                if name == "workspace_write_file" {
                    std::fs::write(&self.file, arguments["content"].as_str().unwrap_or_default()).unwrap();
                }
                ToolResult { ok: true, data: "done".into(), ..ToolResult::default() }
            })
        }

        fn file_edit<'a>(&'a self, name: &'a str, arguments: &'a Value, result: &'a Value) -> BoxFuture<'a, Option<Value>> {
            Box::pin(self.edits.after(&self.api, name, arguments, result))
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_write_shows_its_before_and_after_and_a_read_shows_none() {
        let (api, dir) = chat_api("c-edit").await;
        let root = with_island(&api, &dir).await;
        std::fs::write(root.join("Isle.uefnproject"), "{}").unwrap();
        let file = root.join("Content").join("a.verse");
        std::fs::write(&file, "1\n2\n").unwrap();
        let calls = json!([{"kind": "tool_calls", "tool_calls": [
            {"id": "w", "name": "workspace_write_file", "arguments": {"relative_path": "Content/a.verse", "content": "1\nthree\n"}},
            {"id": "r", "name": "workspace_read_file", "arguments": {"relative_path": "Content/a.verse"}},
        ]}]);
        let tools = Writing { api: Arc::clone(&api), file: file.clone(), edits: FileEdits::default() };
        let pushes = pushes_of(&api, "c-edit", json!([calls, [{"kind": "done", "text": "ok"}]]), &tools, false).await;
        let done = of_type(&pushes, "tool_done");
        let pushed = |id: &str| done.iter().find(|p| p["tool"]["id"] == id).map(|p| p["tool"].clone()).unwrap();
        let edit = pushed("w")["fileEdit"].clone();
        assert_eq!((edit["before"].as_str(), edit["after"].as_str()), (Some("1\n2\n"), Some("1\nthree\n")), "{pushes:?}");
        assert_eq!((edit["linesAdded"].as_i64(), edit["linesRemoved"].as_i64()), (Some(1), Some(1)));
        assert!(pushed("r").get("fileEdit").is_none());
        // The saved row has the same edit, worked out once for both.
        let rows = conv(&api, "c-edit").await["messages"].clone();
        let saved = rows.as_array().unwrap().iter().flat_map(|m| m["blocks"].as_array().cloned().unwrap_or_default()).find(|b| b["id"] == "w").unwrap();
        assert_eq!(saved["file_edit"], edit);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A tool that makes a picture for its chat, and one for another chat at the same time.
    struct Painter(String);
    impl Tools for Painter {
        fn execute<'a>(&'a self, _name: &'a str, _arguments: &'a Value, _cancel: Cancel) -> BoxFuture<'a, ToolResult> {
            Box::pin(async move {
                use crate::files::generated_media::{save, Meta};
                let made = |conv: &str| save(b"\x89PNG picture", &Meta { conv_id: conv, mime: "image/png", gateway: "test", ..Meta::default() });
                let mine = made(&self.0);
                made(&format!("{}-someone-else", self.0));
                ToolResult { ok: true, data: pystr(&mine["name"]), ..ToolResult::default() }
            })
        }
    }

    #[tokio::test]
    async fn a_picture_a_tool_made_shows_on_the_turns_reply_and_push_and_never_in_another_chat() {
        let id = format!("c-pic-{}", crate::api::uuid4());
        let (api, dir) = chat_api(&id).await;
        let steps = json!([tool_step("make_picture"), [{"kind": "done", "text": "here it is"}]]);
        let pushes = pushes_of(&api, &id, steps, &Painter(id.clone()), false).await;
        let reply = conv(&api, &id).await["messages"].as_array().unwrap().last().unwrap().clone();
        let pictures = reply["attachments"].as_array().cloned().unwrap_or_default();
        assert_eq!(pictures.len(), 1, "one picture, once: {reply}");
        assert_eq!(pictures[0]["kind"], "image");
        assert_eq!(pictures, crate::files::generated_media::turn_attachments(&id, 0.0), "this chat's own picture");
        let theirs = crate::files::generated_media::turn_attachments(&format!("{id}-someone-else"), 0.0);
        assert!(theirs.len() == 1 && theirs[0]["generated"] != pictures[0]["generated"], "another chat's picture stays there");
        let done = of_type(&pushes, "assistant_done");
        assert_eq!(done[0]["attachments"], json!(pictures), "the last push carries it too: {pushes:?}");

        // A turn whose tools made none adds nothing, not even the earlier turn's.
        let plain = pushes_of(&api, &id, json!([[{"kind": "done", "text": "ok"}]]), &NoTools, false).await;
        let reply = conv(&api, &id).await["messages"].as_array().unwrap().last().unwrap().clone();
        assert!(reply.get("attachments").is_none(), "{reply}");
        assert!(of_type(&plain, "assistant_done")[0].get("attachments").is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_picture_already_on_the_row_is_not_added_twice() {
        let picture = [json!({"kind": "image", "name": "gen_1.png", "generated": "gen_1.png"})];
        let mut row = Map::new();
        assert!(attach_pictures(&mut row, &[]).is_empty() && !row.contains_key("attachments"), "none made: nothing added");
        assert_eq!(attach_pictures(&mut row, &picture), picture);
        assert_eq!(attach_pictures(&mut row, &picture), picture, "each once");
        assert_eq!(row["attachments"], json!(picture));
    }

    /// The chat's tools while the person writes `words` during the first call: its result takes
    /// them in as every tool's does. `stop`: they press Stop right after, and the call never ends.
    struct Steered {
        api: Arc<Api>,
        conv: String,
        words: std::sync::Mutex<Vec<&'static str>>,
        data: String,
        stop: Option<tokio::sync::watch::Sender<bool>>,
        /// The chat's saved rows as each call began.
        saved: std::sync::Mutex<Vec<Value>>,
    }
    impl Steered {
        fn new(api: &Arc<Api>, conv: &str, words: &[&'static str], data: &str) -> Steered {
            Steered { api: Arc::clone(api), conv: conv.into(), words: std::sync::Mutex::new(words.to_vec()), data: data.into(), stop: None, saved: std::sync::Mutex::default() }
        }
    }
    impl Tools for Steered {
        fn execute<'a>(&'a self, _name: &'a str, _arguments: &'a Value, _cancel: Cancel) -> BoxFuture<'a, ToolResult> {
            Box::pin(async move {
                let mut rows = conv(&self.api, &self.conv).await["messages"].clone();
                // The reply so far is saved beside the turn, so a later call may begin first.
                let later = !self.saved.lock().unwrap().is_empty();
                let until = Instant::now() + std::time::Duration::from_secs(20);
                while later && rows.as_array().and_then(|r| r.last()).is_none_or(|r| r["incomplete"] != true) && Instant::now() < until {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                    rows = conv(&self.api, &self.conv).await["messages"].clone();
                }
                self.saved.lock().unwrap().push(rows);
                for words in std::mem::take(&mut *self.words.lock().unwrap()) {
                    crate::panel_chats::steer::STEER.lock().unwrap().hold(&self.conv, words, words, now());
                }
                let result = json!({"content": [{"type": "text", "text": self.data}]});
                let result = crate::mcp::gates::with_steer(&self.api, &json!({"conv_id": self.conv}), result).await;
                if let Some(stop) = &self.stop {
                    let _ = stop.send(true);
                    std::future::pending::<()>().await;
                }
                mcp_result(&json!({"result": result}), 1)
            })
        }

        fn steered(&self) -> Vec<String> {
            crate::panel_chats::steer::taken(&self.conv)
        }
    }

    fn call_step(id: &str) -> Value {
        json!([{"kind": "tool_calls", "tool_calls": [{"id": id, "name": "ping", "arguments": {"of": id}}]}])
    }

    fn said_step(text: &str) -> Value {
        json!([{"kind": "text_delta", "text": text}, {"kind": "done"}])
    }

    /// A turn of `id`; what its pushes were and what each of its requests sent the model.
    async fn turn_of(api: &Api, id: &str, steps: Value, tools: &dyn Tools, cancel: Cancel) -> (Vec<Value>, Vec<String>) {
        let model = Recorder(super::super::ScriptedModel::from_json(&steps), std::sync::Mutex::default());
        let seen = std::sync::Mutex::new(Vec::new());
        let sink = |_: &AgentEvent, push: Option<&Value>| seen.lock().unwrap().extend(push.cloned());
        run_chat_turn(api, id, &format!("run-{}", crate::api::uuid4()), "agent", "go", &model, tools, &[], cancel, &sink).await.unwrap();
        (seen.into_inner().unwrap(), model.1.into_inner().unwrap())
    }

    /// A saved row's blocks: a call as its id, the person's message as `text<after`.
    fn blocks_of(row: &Value) -> Vec<String> {
        let one = |b: &Value| match b["type"].as_str() {
            Some("user") => format!("{}<{}", text_of(&b["text"]), text_of(&b["after"])),
            Some("tool_call") => text_of(&b["id"]),
            _ => text_of(&b["text"]),
        };
        row["blocks"].as_array().into_iter().flatten().map(one).collect()
    }

    async fn last_row(api: &Api, id: &str) -> Value {
        conv(api, id).await["messages"].as_array().unwrap().last().unwrap().clone()
    }

    #[tokio::test]
    async fn a_message_sent_into_the_turn_is_saved_where_it_came_in_and_read_once_afterwards() {
        let id = format!("c-steer-{}", crate::api::uuid4());
        let (api, dir) = chat_api(&id).await;
        let tools = Steered::new(&api, &id, &["use blue", "eta?"], "online");
        let (_stop, cancel) = Cancel::new();
        let steps = json!([call_step("t1"), [{"kind": "text_delta", "text": "Blue it is."}, call_step("t2")[0]], said_step("Done.")]);
        let (pushes, requests) = turn_of(&api, &id, steps, &tools, cancel.clone()).await;
        let row = last_row(&api, &id).await;
        assert_eq!(blocks_of(&row), ["t1", "use blue<t1", "eta?<t1", "Blue it is.", "t2"], "{row}");
        assert_eq!(row["content"], "Done.");
        // The reply so far, saved after the first call, had them already.
        let so_far = tools.saved.lock().unwrap()[1].as_array().unwrap().last().unwrap().clone();
        assert_eq!((blocks_of(&so_far), so_far["incomplete"].clone()), (vec!["t1".to_string(), "use blue<t1".into(), "eta?<t1".into()], json!(true)));
        // The bubble comes from `steer::show` alone, so the turn's own pushes hold no second one.
        assert!(of_type(&pushes, "user_steered").is_empty() && !pushes.iter().any(|p| p.get("steered").is_some()));
        assert_eq!(requests[1].matches("use blue").count(), 1, "{}", requests[1]);
        // The next turn reads them once, and not as the assistant's words.
        let (_, next) = turn_of(&api, &id, json!([said_step("ok")]), &NoTools, cancel).await;
        assert_eq!(next[0].matches("use blue").count(), 1, "{}", next[0]);
        let sent: Vec<Value> = serde_json::from_str(&next[0]).unwrap();
        assert!(sent.iter().all(|m| m["role"] != "assistant" || !m["content"].as_str().unwrap_or_default().contains("use blue")));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_stopped_or_failed_turn_keeps_the_persons_message() {
        for stopped in [true, false] {
            let id = format!("c-steer-{}", crate::api::uuid4());
            let (api, dir) = chat_api(&id).await;
            let mut tools = Steered::new(&api, &id, &["use blue"], "online");
            let (stop, cancel) = Cancel::new();
            tools.stop = stopped.then_some(stop);
            let steps = json!([call_step("t1"), [{"kind": "error", "error": "boom"}]]);
            let (pushes, _) = turn_of(&api, &id, steps, &tools, cancel).await;
            assert_eq!(pushes.last().unwrap()["reason"], if stopped { "cancelled" } else { "error" });
            let row = last_row(&api, &id).await;
            assert_eq!((blocks_of(&row), row["incomplete"].clone()), (vec!["t1".to_string(), "use blue<t1".into()], json!(true)), "{row}");
            // A stopped call's result never had the words: the model reads them all the same.
            let (_stop, cancel) = Cancel::new();
            let (_, next) = turn_of(&api, &id, json!([said_step("ok")]), &NoTools, cancel).await;
            assert_eq!(next[0].matches("use blue").count(), 1, "{}", next[0]);
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn a_result_too_long_for_the_model_does_not_cut_the_persons_message_off() {
        let id = format!("c-steer-{}", crate::api::uuid4());
        let (api, dir) = chat_api(&id).await;
        let tools = Steered::new(&api, &id, &["use blue"], &"y".repeat(20_000));
        let (_stop, cancel) = Cancel::new();
        let (_, requests) = turn_of(&api, &id, json!([call_step("t1"), said_step("Blue it is.")]), &tools, cancel).await;
        let sent: Vec<Value> = serde_json::from_str(&requests[1]).unwrap();
        assert!(sent.iter().any(|m| m["role"] == "user" && m["content"] == "use blue"), "{sent:?}");
        assert_eq!(requests[1].matches("use blue").count(), 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_turn_without_a_message_saves_what_it_always_saved() {
        let id = format!("c-steer-{}", crate::api::uuid4());
        let (api, dir) = chat_api(&id).await;
        let tools = Steered::new(&api, &id, &[], "online");
        let (_stop, cancel) = Cancel::new();
        let (_, requests) = turn_of(&api, &id, json!([call_step("t1"), said_step("Done.")]), &tools, cancel).await;
        assert_eq!(blocks_of(&last_row(&api, &id).await), ["t1"]);
        let roles: Vec<Value> = serde_json::from_str::<Vec<Value>>(&requests[1]).unwrap().iter().map(|m| m["role"].clone()).collect();
        assert_eq!(roles[..3], [json!("user"), json!("assistant"), json!("tool")]);
        assert!(crate::panel_chats::steer::taken(&id).is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_failed_write_has_no_file_edit() {
        let (api, dir) = chat_api("c-failed").await;
        let edits = FileEdits::default();
        let args = json!({"relative_path": "Content/a.verse", "content": "x\n"});
        assert_eq!(edits.after(&api, "workspace_write_file", &args, &json!({"ok": false, "data": "refused"})).await, None);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Ticks the chat's step `s1` for real when the model calls `ducky_plan_update_node`.
    struct Ticker(Arc<Api>);
    impl Tools for Ticker {
        fn execute<'a>(&'a self, _name: &'a str, _arguments: &'a Value, _cancel: Cancel) -> BoxFuture<'a, ToolResult> {
            Box::pin(async move {
                use crate::agent::plans::store;
                let mut plan = store::load_plan(&self.0, "c-tick", "").await.unwrap().unwrap();
                plan["nodes"][0]["status"] = json!("completed");
                store::save_plan(&self.0, plan, "", &Default::default()).await.unwrap();
                ToolResult { ok: true, data: "{\"ok\": true}".into(), ..ToolResult::default() }
            })
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_tick_whose_reply_invents_files_is_undone() {
        use crate::agent::plans::store;
        let (api, dir) = chat_api("c-tick").await;
        with_island(&api, &dir).await;
        let new = store::NewPlan { title: "Plan".into(), nodes: Some(json!([{"id": "s1", "content": "Build", "status": "pending"}])), ..store::NewPlan::default() };
        store::create_plan(&api, "c-tick", new, "", false).await.unwrap();
        let tick = json!([{"kind": "tool_calls", "tool_calls": [{"id": "t1", "name": "ducky_plan_update_node", "arguments": {"node_id": "s1", "status": "completed"}}]}]);
        let steps = json!([tick, [{"kind": "text_delta", "text": "I wrote `Content/Verse/ghost.verse`."}, {"kind": "done"}]]);
        let pushes = pushes_of(&api, "c-tick", steps, &Ticker(Arc::clone(&api)), false).await;
        let warnings: Vec<String> = of_type(&pushes, "delegation_warning").iter().map(|w| text_of(&w["text"])).collect();
        assert!(warnings.iter().any(|w| w.contains("plan step ticked this turn was reopened")), "{warnings:?}");
        let plan = store::load_plan(&api, "c-tick", "").await.unwrap().unwrap();
        assert_eq!(plan["nodes"][0]["status"], "pending", "{plan:?}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_crash_is_logged_with_its_timing() {
        let (api, dir) = chat_api("c-crash").await;
        let steps = json!([[{"kind": "text_delta", "text": "half"}, {"kind": "error", "error": "boom"}]]);
        pushes_of(&api, "c-crash", steps, &NoTools, false).await;
        let crashes = crate::app_services::agent_crash_log::read_crashes(&api, 10).await;
        let mine: Vec<&Value> = crashes.iter().filter(|c| c["conv_id"] == "c-crash").collect();
        assert_eq!(mine.len(), 1, "{crashes:?}");
        assert_eq!((mine[0]["error"].clone(), mine[0]["provider"].clone()), (json!("boom"), json!("fake")));
        assert!(mine[0]["first_token_s"].is_number(), "{}", mine[0]);
        // The same failure is a line under Settings → Errors.
        let line = crate::store::events::last_message(api.repos.store().await.unwrap(), "error".into()).await.unwrap().unwrap_or_default();
        assert!(line.starts_with("turn crashed after") && line.ends_with(": boom"), "{line}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_runs_changeset_closes_when_it_stops() {
        use crate::files::journal::{project_id, Ledger};
        let (api, dir) = chat_api("c-cs").await;
        let root = crate::files::paths::real_path(&with_island(&api, &dir).await);
        let store = api.repos.store().await.unwrap().clone();
        let run = json!({"run_id": "run-c-cs", "conv_id": "c-cs", "status": "running", "entries": [], "started": now()});
        crate::store::ledger::run_put(&store, project_id(&root), run).await.unwrap();
        pushes_of(&api, "c-cs", json!([[{"kind": "error", "error": "boom"}]]), &NoTools, false).await;
        let ledger = Ledger::new(store, tokio::runtime::Handle::current());
        let got = tokio::task::spawn_blocking(move || ledger.get_run(&root, "run-c-cs")).await.unwrap().unwrap();
        assert_eq!(got["status"], "error", "{got}");
        assert_eq!((changeset_status("done"), changeset_status("stopped"), changeset_status("timeout")), ("done", "cancelled", "error"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_failure_or_long_work_alerts_never_a_members() {
        assert_eq!(run_alert("error", 1.0, false), Some(("Stopped with an error.", "error")));
        assert_eq!(run_alert("timeout", 1.0, false), Some(("Stopped with an error.", "error")));
        assert_eq!(run_alert("done", 25.0, false), Some(("Finished.", "ok")));
        assert_eq!(run_alert("done", 5.0, false), None, "a quick reply was watched");
        assert_eq!(run_alert("cancelled", 99.0, false), None);
        assert_eq!(run_alert("error", 1.0, true), None, "the hub announces");
    }

    #[tokio::test]
    async fn the_verse_build_is_not_available_without_uefn() {
        // No app in this process and no workflow link: the offline scan stands as proof.
        assert!(!evidence::verse_build_available().await);
    }

    struct Instructed;
    impl Tools for Instructed {
        fn execute<'a>(&'a self, _name: &'a str, _arguments: &'a Value, _cancel: Cancel) -> BoxFuture<'a, ToolResult> {
            Box::pin(async { ToolResult::default() })
        }
        fn instructions(&self) -> BoxFuture<'_, String> {
            Box::pin(async { "USE THE DUCKY TOOLS".to_string() })
        }
    }

    #[tokio::test]
    async fn the_prompt_carries_the_tool_servers_instructions() {
        let (api, dir) = chat_api("c-prompt").await;
        let sink = |_: &AgentEvent, _: Option<&Value>| {};
        let (_stop, cancel) = Cancel::new();
        let model = super::super::ScriptedModel::from_json(&json!([[{"kind": "done", "text": "ok"}]]));
        let defs = [json!({"name": "zz_widget_spin", "description": "Spins the widget", "inputSchema": {"type": "object"}})];
        run_chat_turn(&api, "c-prompt", "r", "agent", "go", &model, &Instructed, &defs, cancel, &sink).await.unwrap();
        let system = model.requests.lock().unwrap()[0].system.clone();
        assert!(system.contains("USE THE DUCKY TOOLS"), "{system}");
        assert!(system.contains("zz_widget_spin"), "the tool index: {system}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_plan_or_ask_turn_refuses_a_write_even_through_ducky_call_tool() {
        let catalog: super::super::toolsets::Catalog =
            serde_json::from_value(json!({"workspace_read_file": {}, "workspace_write_file": {}, "ducky_call_tool": {}, "ducky_plan_update_node": {}})).unwrap();
        let wrapped = json!({"name": "workspace_write_file", "arguments": {"relative_path": "a.verse", "content": "x"}});
        for mode in ["plan", "Plan", "ask"] {
            assert!(turn_block_reason(mode, &catalog, "ducky_call_tool", &wrapped).starts_with("blocked in"), "{mode}");
            assert!(turn_block_reason(mode, &catalog, "workspace_write_file", &json!({})).starts_with("blocked in"), "{mode}");
            assert_eq!(turn_block_reason(mode, &catalog, "workspace_read_file", &json!({"path": "a"})), "", "{mode}");
        }
        assert_eq!(turn_block_reason("plan", &catalog, "ducky_plan_update_node", &json!({})), "", "Plan keeps its bookkeeping");
        for mode in ["agent", ""] {
            assert_eq!(turn_block_reason(mode, &catalog, "ducky_call_tool", &wrapped), "", "{mode:?}");
        }
    }

    /// The turn asks `blocked` before every call: a refused call never reaches `execute`.
    #[tokio::test]
    async fn a_blocked_call_never_runs() {
        struct PlanTools(std::sync::Mutex<Vec<String>>);
        impl Tools for PlanTools {
            fn execute<'a>(&'a self, name: &'a str, _arguments: &'a Value, _cancel: Cancel) -> BoxFuture<'a, ToolResult> {
                self.0.lock().unwrap().push(name.to_string());
                Box::pin(async { ToolResult { ok: true, ..ToolResult::default() } })
            }
            fn blocked(&self, name: &str, arguments: &Value) -> String {
                let catalog = serde_json::from_value(json!({"workspace_write_file": {}, "ducky_call_tool": {}})).unwrap();
                turn_block_reason("plan", &catalog, name, arguments)
            }
        }
        let (api, dir) = chat_api("c-plan-block").await;
        let sink = |_: &AgentEvent, _: Option<&Value>| {};
        let (_stop, cancel) = Cancel::new();
        let call = json!({"kind": "tool_calls", "tool_calls": [{"id": "t1", "name": "ducky_call_tool", "arguments": {"name": "workspace_write_file", "arguments": {"relative_path": "a", "content": "x"}}}]});
        let model = super::super::ScriptedModel::from_json(&json!([[call], [{"kind": "done", "text": "ok"}]]));
        let tools = PlanTools(std::sync::Mutex::default());
        let defs = [json!({"name": "ducky_call_tool", "inputSchema": {"type": "object"}})];
        let _ = run_chat_turn(&api, "c-plan-block", "r", "plan", "go", &model, &tools, &defs, cancel, &sink).await;
        assert!(tools.0.lock().unwrap().is_empty(), "the write ran in Plan mode");
        let _ = std::fs::remove_dir_all(dir);
    }
}
