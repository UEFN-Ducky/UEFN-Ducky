//! `panel_chats/send.py`: the composer's send (its model pick applied first), held
//! messages, continue, edit + resend, restart from a message, Stop, steering and which
//! chats run. Every turn is a run of `agent::turn::state::RUNS`, so a Stop and a steer
//! reach it. A turn runs on the chat's own runner (`agents::chat_turn`, the
//! `agent_runner` switch), and what came in meanwhile runs right after it in the same run.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use serde_json::{json, Map, Value};

use super::conversations::{chats_changed, load, save};
use super::steer::STEER;
use crate::agent::cli::agents::{agent_key, Registration, Registry};
use crate::agent::providers::models::chat_model_choice;
use crate::agent::teams::group_turn::{cancel_group_run, list_group_running_ids, run_group_turn};
use crate::agent::turn::pricing::{Gateways, Models};
use crate::agent::turn::chat::{self as chat, TurnExtras};
use crate::agent::turn::run::{AgentEvent, BoxFuture, Cancel, Tools};
use crate::agent::turn::state::{HELD_FOR_MODEL, RUNS};
use crate::api::{uuid4, Api};
use crate::store::kv;
use crate::store::pyjson::{float, pystr, truthy};

/// `chat_rows.ROW_ID_STEP`: a message's row id is its index times this.
pub const ROW_ID_STEP: i64 = 1 << 32;
/// An edit + resend or a restart from a message waits this long for the chat's stopped turn
/// to end: a coding agent gets `proc_exec.STOP_GRACE_S` (15 s) to, then the kill.
const STOP_WAIT: Duration = Duration::from_secs(20);
const CHANGED: &str = "This chat changed. Reload it and try again.";
const NO_MODEL: &str = "This chat has no model. Pick a model below and your message runs.";
/// `run_group_turn`'s default wait for each member.
const GROUP_TIMEOUT_S: f64 = 180.0;
/// A send that waits as the chat's next turn because the turn that runs is another AI's
/// ([`other_ai`]); "queued" is one the running turn may take.
const QUEUED_NEXT: &str = "queued_next";
/// [`run_message`]'s answer for a send its files or pictures can't go with, then why.
const REFUSED: &str = "refused:";

/// The parity probe's provider: set, every turn streams from it with no tools.
static FAKE_PROVIDER: Mutex<Option<String>> = Mutex::new(None);
/// A person's texts sent into a running turn, by chat: (steer id, text). Each is offered
/// to the turn as a steer; the ones it did not take run as the next turn.
static QUEUED: LazyLock<Mutex<HashMap<String, Vec<(String, String)>>>> = LazyLock::new(Mutex::default);

fn now() -> f64 {
    crate::store::now()
}

fn s(args: &Map<String, Value>, name: &str) -> String {
    args.get(name).filter(|v| truthy(v)).map(pystr).unwrap_or_default()
}

fn list(args: &Map<String, Value>, name: &str) -> Vec<Value> {
    args.get(name).and_then(Value::as_array).cloned().unwrap_or_default()
}

fn field(doc: &Map<String, Value>, name: &str) -> String {
    doc.get(name).filter(|v| truthy(v)).map(pystr).unwrap_or_default()
}

/// `normalize_coding_agent` without the plugin hosts: the key as typed.
fn agent_id(value: &str) -> String {
    let key = crate::agent::cli::agents::agent_key(value).replace(' ', "_");
    if key.is_empty() || key == "embedded" || key == "default" { "ducky".into() } else { key }
}

/// `normalize_coding_agent`: the agent a name or alias ("Claude") means, from the plugin
/// hosts' coding-agent rows (`llm_coding_agents`, each with its `aliases`); an agent no
/// enabled plugin offers is "ducky". With no plugin host, the key as typed.
pub(super) async fn resolve_agent(value: &str) -> String {
    let key = agent_id(value);
    let rows = if key == "ducky" { Vec::new() } else { contributed("llm_coding_agents").await };
    if rows.is_empty() {
        return key;
    }
    registry(rows).normalize(Some(value))
}

/// One list of the plugin hosts' contributions (`get_contributions()[name]`); none with no host.
pub(crate) async fn contributed(name: &str) -> Vec<Value> {
    crate::plugins::panel_methods::contributions().await[name].as_array().cloned().unwrap_or_default()
}

/// `_provider_label`: a gateway's name as Settings -> LLMs shows it (OpenAI, not openai).
async fn provider_label(provider: &str) -> String {
    let pid = provider.trim().to_lowercase();
    let row = contributed("llm_providers").await.into_iter().find(|row| pystr(&row["id"]).trim().to_lowercase() == pid && !row["id"].is_null());
    let label = row.map(|row| if truthy(&row["label"]) { pystr(&row["label"]).trim().to_string() } else { String::new() }).unwrap_or_default();
    match (label.is_empty(), provider.is_empty()) {
        (false, _) => label,
        (true, false) => provider.to_string(),
        (true, true) => "This model's AI service".into(),
    }
}

/// A Ducky-agent turn's gateway, saved on the chat when it changed; false (its refusal
/// pushed) when that gateway is not connected.
async fn gateway_ready(api: &Api, project_id: &str, doc: &mut Map<String, Value>, model: &str) -> Result<bool, String> {
    let recorded = field(doc, "provider").trim().to_string();
    let mut provider = Models::load(api).await.resolve_provider(model, &recorded, &Gateways::default());
    if provider.is_empty() {
        provider = field(&super::conversations::settings(api).await?, "agent_provider");
    }
    if !provider.is_empty() && provider != recorded.to_lowercase() {
        doc.insert("provider".into(), json!(provider));
        save(api, project_id, doc.clone(), None).await?;
    }
    if crate::plugins::gateway_connected(api, &provider).await.unwrap_or(false) {
        return Ok(true);
    }
    let label = provider_label(&provider).await;
    let conv_id = field(doc, "id");
    api.publish(vec![json!({"type": "provider_not_connected", "conv_id": conv_id, "provider": provider, "label": label, "model": model})]);
    error(api, &conv_id, &crate::plugins::not_connected_text(&label, model));
    Ok(false)
}

pub(super) fn registry(rows: Vec<Value>) -> Registry {
    let registrations = rows
        .iter()
        .map(|row| (agent_key(&field(row.as_object().unwrap_or(&Map::new()), "id")), row["aliases"].as_array().cloned().unwrap_or_default()))
        .filter(|(id, _)| !id.is_empty())
        .map(|(id, aliases)| (id, Registration { aliases, ..Registration::default() }))
        .collect();
    Registry { rows, registrations }
}

fn turn_model(model: &str) -> String {
    let model = model.trim();
    if model.eq_ignore_ascii_case("default") { String::new() } else { model.to_string() }
}

/// The pick (the composer's, or the chat's own) names another AI than the one the chat's
/// turn runs on: another agent or another model; an empty pick names none. Such a message
/// stays out of that turn and runs as the next one, on the AI the person picked (Dec 13
/// 2026: sent with Claude Code picked, it went into a running Codex turn and nothing said so).
async fn other_ai(conv_id: &str, model: &str, coding_agent: &str) -> bool {
    let Some(turn) = RUNS.turn_ai(conv_id) else { return false };
    let model = turn_model(model);
    if !model.is_empty() && model != pystr(&turn["model"]).trim() {
        return true;
    }
    !coding_agent.trim().is_empty() && resolve_agent(coding_agent).await != pystr(&turn["coding_agent"])
}

/// `_sync_composer_selection`: the composer's model and agent go on this chat before its
/// turn starts (the picker's own save can lose to a turn saving a stale copy).
async fn sync_composer_selection(api: &Api, conv_id: &str, model: &str, coding_agent: &str) -> Result<(), String> {
    let model = turn_model(model);
    let agent = if coding_agent.trim().is_empty() { String::new() } else { resolve_agent(coding_agent).await };
    if model.is_empty() && agent.is_empty() {
        return Ok(());
    }
    let Some((project_id, mut doc)) = load(api, conv_id, false).await? else { return Ok(()) };
    let mut changed = false;
    let mut current = agent_id(&field(&doc, "coding_agent"));
    if !agent.is_empty() && agent != current {
        doc.insert("coding_agent".into(), json!(agent));
        if agent != "ducky" {
            doc.insert("provider".into(), json!(""));
        }
        current = agent;
        changed = true;
    }
    if !model.is_empty() && field(&doc, "model").trim() != model {
        doc.insert("model".into(), json!(model));
        changed = true;
    }
    if !model.is_empty() && current == "ducky" {
        let recorded = field(&doc, "provider");
        let resolved = Models::load(api).await.resolve_provider(&model, &recorded, &Gateways::default());
        if !resolved.is_empty() && resolved != recorded.trim().to_lowercase() {
            doc.insert("provider".into(), json!(resolved));
            changed = true;
        }
    }
    if changed {
        // A settings edit: a running turn's older copy of the chat can't put the old AI back.
        doc.insert("settings_edited".into(), json!(now()));
        save(api, &project_id, doc, None).await?;
    }
    Ok(())
}

/// `ensure_conversation_file_path`: a chat with no file yet takes the composer's.
async fn ensure_file_path(api: &Api, conv_id: &str, file_path: &str) -> Result<(), String> {
    let path = file_path.trim().replace('\\', "/");
    if path.is_empty() {
        return Ok(());
    }
    let Some((project_id, mut doc)) = load(api, conv_id, false).await? else { return Ok(()) };
    if !field(&doc, "file_path").is_empty() {
        return Ok(());
    }
    doc.insert("file_path".into(), json!(path));
    save(api, &project_id, doc.clone(), None).await?;
    chats_changed(api, &doc);
    Ok(())
}

fn error(api: &Api, conv_id: &str, text: &str) {
    eprintln!("chat {conv_id}: {text}");
    api.publish(vec![json!({"type": "error", "conv_id": conv_id, "text": text})]);
}

/// `_queue_person_send`: a send into a running turn waits for it, never a Stop. Text is
/// offered as a steer too; its files are saved in the chat first and named in that text
/// (Dec 4 2026: a screenshot sent mid-turn waited for the whole turn to end). Files that
/// can't be saved make their own next turn. A stopped turn that is still ending takes no
/// steer, and neither does a turn of another AI than the one picked (`other_ai`): the
/// send, files and all, is the chat's next turn ([`turns`] starts it).
async fn queue_person_send(api: &Api, conv_id: &str, text: &str, mode: &str, attachments: Vec<Value>, other_ai: bool) -> String {
    if other_ai || RUNS.is_stopping(conv_id) {
        if text.trim().is_empty() && attachments.is_empty() {
            return String::new(); // a resume: nothing to go on with until that turn has ended
        }
        RUNS.queue_person_send(conv_id, text, mode, attachments);
        return if other_ai { QUEUED_NEXT } else { "queued" }.into();
    }
    let mut text = text.to_string();
    if !attachments.is_empty() {
        match saved_paths(api, conv_id, &attachments).await {
            Some(paths) => text = with_files(&text, &paths),
            None => {
                RUNS.queue_person_send(conv_id, &text, mode, attachments);
                return "queued".into();
            }
        }
    }
    let text = text.as_str();
    if text.trim().is_empty() {
        return String::new(); // a resume or an empty send: the running turn covers it
    }
    let sid = format!("send-{}", uuid4().replace('-', ""));
    STEER.lock().unwrap_or_else(|e| e.into_inner()).post(conv_id, &sid, text, true, now());
    QUEUED.lock().unwrap_or_else(|e| e.into_inner()).entry(conv_id.into()).or_default().push((sid, text.into()));
    past_the_helpers(conv_id).await;
    "queued".into()
}

/// A chat's agent that waits for its quick helpers makes no tool call to take the person's (or
/// its lead's) message at: it gets it now, and the helpers go on in the background.
pub(crate) async fn past_the_helpers(conv_id: &str) {
    if super::helpers::working(conv_id) > 0 {
        super::steer::offer(conv_id).await;
    }
}

/// [`queue_person_send`] for a send. A turn that ended while the send was being queued left
/// nothing to take it: it runs now.
async fn queued_send(api: &Arc<Api>, conv_id: &str, text: &str, mode: &str, attachments: Vec<Value>, other_ai: bool) -> String {
    let queued = queue_person_send(api, conv_id, text, mode, attachments, other_ai).await;
    if !queued.is_empty() && !RUNS.is_running(conv_id) {
        run_waiting(Arc::clone(api), conv_id.to_string(), if mode.is_empty() { "agent".to_string() } else { mode.to_lowercase() });
    }
    queued
}

/// A send's files saved in the chat's attachments folder: their full paths, or None when
/// the AI-ignore policy or the disk refused one (the send then waits as its own turn).
async fn saved_paths(api: &Api, conv_id: &str, attachments: &[Value]) -> Option<Vec<String>> {
    let fields = match api.repos.settings().await {
        Ok(settings) => settings.load_fields().await.unwrap_or_default(),
        Err(_) => Map::new(),
    };
    let policy = crate::files::ignore::IgnorePolicy::from_settings(&fields, Vec::new()).ok()?;
    let (rows, failed) = crate::files::media::persist_message_attachments(conv_id, now(), attachments, &policy).ok()?;
    if !failed.is_empty() || rows.is_empty() {
        return None;
    }
    let folder = crate::files::media::conversations_dir().join(conv_id);
    Some(rows.iter().map(|row| folder.join(pystr(&row["path"])).to_string_lossy().into_owned()).collect())
}

/// Why this send's files and pictures can't go to the chat's model, checked before anything
/// is saved (`prepare_outgoing_user_message`). None when they fit, or while no model is
/// picked: a send held for a model is checked when it runs.
async fn refused_attachments(api: &Api, doc: &Map<String, Value>, model: &str, attachments: &[Value]) -> Result<Option<String>, String> {
    let own = field(doc, "model");
    let model = turn_model(if model.trim().is_empty() { &own } else { model });
    if model.is_empty() || attachments.is_empty() {
        return Ok(None);
    }
    let fields = super::conversations::settings(api).await?;
    let policy = crate::files::ignore::IgnorePolicy::from_settings(&fields, Vec::new())?;
    let provider = field(doc, "provider");
    let limits = crate::agent_host::attachments::send_limits(&Models::load(api).await, &fields, &provider, &model, &agent_id(&field(doc, "coding_agent")));
    let count = |text: &str| crate::agent::turn::context::count_tokens(text, &model, &provider);
    Ok(crate::agent_host::attachments::refuse_send(attachments, &limits, &policy, &count).err())
}

/// The person's text with the files they sent, for a steer: the agent opens them itself.
fn with_files(text: &str, paths: &[String]) -> String {
    let list: Vec<String> = paths.iter().map(|path| format!("- {path}")).collect();
    let files = format!("The person attached these files (open pictures with view_image, other files with workspace_read_file):\n{}", list.join("\n"));
    if text.trim().is_empty() { files } else { format!("{}\n\n{files}", text.trim()) }
}

/// One turn to run: its text, its mode and what comes with it.
type Turn = (String, String, TurnExtras);

/// What waited for the turn that just ended, as the next turns: the person's own words
/// ([`person_turns`]), and only when there are none the agents' messages. Dec 22 2026: a
/// message sent right after a Stop ran behind ten old background notes, which the agent
/// worked through for 20 minutes without ever seeing it.
fn next_turns(conv_id: &str, mode: &str) -> Vec<Turn> {
    let person = person_turns(conv_id, mode);
    if !person.is_empty() {
        return person; // the agents' messages wait in RUNS for the turn after
    }
    let agents = RUNS.take_agent_messages(conv_id);
    agents.map(|text| (text, mode.to_string(), TurnExtras::default())).into_iter().collect()
}

/// The person's sends that wait: the texts the turn did not take as a steer (one turn),
/// then each send with files.
fn person_turns(conv_id: &str, mode: &str) -> Vec<Turn> {
    let sends = RUNS.take_person_sends(conv_id);
    let queued = QUEUED.lock().unwrap_or_else(|e| e.into_inner()).remove(conv_id).unwrap_or_default();
    let mut steer = STEER.lock().unwrap_or_else(|e| e.into_inner());
    let mut texts = Vec::new();
    for (sid, text) in queued {
        if !steer.was_delivered(conv_id, &sid) {
            // It runs as a turn now: that turn's first tool call must not hand it over again.
            steer.post(conv_id, &sid, "", true, now());
            texts.push(text);
        }
    }
    let mut out = Vec::new();
    if !texts.is_empty() {
        out.push((texts.join("\n\n"), mode.to_string(), TurnExtras::default()));
    }
    out.extend(sends.iter().map(|send| {
        let extras = TurnExtras { attachments: send["attachments"].as_array().cloned().unwrap_or_default(), ..TurnExtras::default() };
        (pystr(&send["text"]), pystr(&send["mode"]), extras)
    }));
    out
}

/// The carry-on turn's text: the agent asked for a smaller session and ended its turn, and
/// that applies at the start of the next one (the runner's `take_agent_request`).
const CARRY_ON: &str = "[Ducky] Your session was made smaller, as you asked. Carry on where you left off; if nothing is left, say so in one line.";

/// The turn that started at `since` asked for a smaller session: `ducky_compact_session` or
/// `ducky_fresh_session` left its request for the next turn. An older one (a runner that
/// never takes it) starts nothing.
async fn asked_smaller_session(api: &Api, conv_id: &str, since: f64) -> bool {
    let Ok(store) = api.repos.store().await else { return false };
    for ask in ["compact_session", "fresh_session"] {
        if let Ok(Some(doc)) = kv::get_doc(store, "workspace_state", format!("{ask}:{conv_id}")).await {
            if float(&doc["at"]).unwrap_or(0.0) >= since {
                return true;
            }
        }
    }
    false
}

/// What runs after a turn: what waited for it ([`next_turns`]), else one carry-on turn when
/// it asked for a smaller session. Nothing else starts that next turn, so the person's
/// request sat until they wrote again (Dec 11 2026).
fn after_turn(conv_id: &str, mode: &str, asked: bool, carried_on: &mut bool) -> Vec<Turn> {
    let waiting = next_turns(conv_id, mode);
    if !waiting.is_empty() || !asked || *carried_on {
        return waiting;
    }
    // ponytail: one carry-on per run, so an agent that asks on every turn can't loop
    *carried_on = true;
    vec![(CARRY_ON.to_string(), mode.to_string(), TurnExtras::default())]
}

fn fake_provider() -> Option<String> {
    FAKE_PROVIDER.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// Chat `doc` as its tools hear who calls (`mcp::passthrough::IDENTITY_ENV`'s fields).
fn identity_of(conv_id: &str, doc: &Map<String, Value>) -> Value {
    json!({"conv_id": conv_id, "profile_id": field(doc, "profile_id"), "ducky_name": field(doc, "ducky_name"), "model": field(doc, "model"),
           "group_id": field(doc, "parent_conv_id"), "coding_agent": agent_id(&field(doc, "coding_agent"))})
}

/// The agent of chat `conv_id`, for a plugin tool that something it started calls (a workflow,
/// an undo). Only its id when the chat can't be read: its model is unknown then. Null, the
/// person, for no chat.
pub(crate) async fn caller(conv_id: &str) -> Value {
    if conv_id.is_empty() {
        return Value::Null;
    }
    let chat = match crate::bridge::island_host::app() {
        Some(api) => load(api, conv_id, false).await.ok().flatten(),
        None => None,
    };
    chat.map_or_else(|| json!({"conv_id": conv_id}), |(_, doc)| identity_of(conv_id, &doc))
}

/// One turn on the chat's runner, or on the probe's provider. Answers its error ("" when
/// none): the seat queue retries a team seat whose start failed.
async fn one_turn(api: &Arc<Api>, conv_id: &str, mode: &str, text: &str, extras: TurnExtras, cancel: Cancel) -> String {
    let run_id = RUNS.run_id(conv_id).unwrap_or_default();
    let mut who = json!({"conv_id": conv_id, "coding_agent": "ducky"});
    // Every turn starts here: kept for its `chat.turn` (the run's end sends it).
    if let Ok(Some((_, doc))) = load(api, conv_id, false).await {
        let (agent, provider, model) = (field(&doc, "coding_agent"), field(&doc, "provider"), field(&doc, "model"));
        // Which AI this turn runs on: the windows show it, and a send for another AI waits for
        // the turn's end ([`other_ai`]).
        RUNS.set_ai(conv_id, json!({"coding_agent": agent_id(&agent), "model": model, "provider": provider}));
        api.publish(RUNS.turn_ai(conv_id).into_iter().collect());
        // A file its own tools change on disk is this ducky's in Changes, not "You" (`files::watch`).
        who = identity_of(conv_id, &doc);
        super::live_runs::set_live_writer(&run_id, Some(&who));
        crate::api::usage_events::run_begin(api, &run_id, conv_id, &agent, &provider, &model).await;
    }
    who["run_id"] = json!(run_id);
    if fake_provider().is_none() {
        match chat::coding_agent_turn(api, conv_id, &run_id, mode, text, &extras, cancel.clone()).await {
            Ok(true) => return String::new(),
            Ok(false) => {}
            Err(e) => {
                crate::api::usage_events::run_end(api, &run_id, "error", &e, "").await;
                error(api, conv_id, &e);
                return e;
            }
        }
    }
    // Live text goes in batches, a hidden chat's as a status line: per word, many agents slow every window.
    let sink = |_: &AgentEvent, push: Option<&Value>| {
        if let Some(push) = push {
            crate::agent_host::batching::send(api, push.clone());
        }
    };
    let ran = match fake_provider() {
        Some(url) => chat::run_chat_turn_with(api, conv_id, &run_id, mode, text, &chat::HttpModel { url }, &chat::NoTools, &[], cancel, &sink, extras).await,
        None => {
            let opened = chat::McpTools::open(Arc::clone(api), who, mode).await;
            let (tools, defs): (&dyn Tools, Vec<Value>) = match &opened {
                Some((tools, defs)) => (tools as &dyn Tools, defs.clone()),
                None => (&chat::NoTools, Vec::new()),
            };
            chat::run_chat_turn_with(api, conv_id, &run_id, mode, text, &chat::GatewayModel, tools, &defs, cancel, &sink, extras).await
        }
    };
    if let Err(e) = ran {
        error(api, conv_id, &e);
        return e;
    }
    String::new()
}

/// The chat's run: the turns in `queue`, then whatever came in meanwhile, until a Stop or
/// nothing waits. Once the chat is idle, its senders and its team hear the run ended.
async fn turns(api: Arc<Api>, conv_id: String, mut mode: String, mut queue: Vec<Turn>, cancel: Cancel) {
    if queue.is_empty() {
        return; // another run took what waited
    }
    let (mut carried_on, mut failed) = (false, String::new());
    while !queue.is_empty() && !cancel.is_set() {
        let (text, turn_mode, extras) = queue.remove(0);
        mode = turn_mode;
        let started = now();
        failed = one_turn(&api, &conv_id, &mode, &text, extras, cancel.clone()).await;
        if failed.is_empty() && !cancel.is_set() {
            // Before the next turn adds its row: the note reads this turn's ask and reply.
            crate::agent::teams::group_turn::after_member_turn(&api, &conv_id).await;
        }
        if queue.is_empty() && !cancel.is_set() {
            let asked = !carried_on && asked_smaller_session(&api, &conv_id, started).await;
            queue = after_turn(&conv_id, &mode, asked, &mut carried_on);
        }
    }
    STEER.lock().unwrap_or_else(|e| e.into_inner()).end_run(&conv_id);
    super::helpers::end_run(&conv_id);
    let reason = if cancel.is_set() { "cancelled" } else { "done" };
    tokio::spawn(async move {
        RUNS.wait_for_idle(&conv_id, std::time::Duration::from_secs(30)).await;
        // A member turn's slot ends with its run: the seat line counts running seats from it.
        crate::api::health::admission::release(&conv_id);
        // A stopped run takes no next turn, and a coding agent's stays busy until its agent
        // has ended. What came for the chat in those seconds starts it again now, as it did
        // while a stopped chat read idle at once (Dec 10 2026).
        if RUNS.take_woken(&conv_id) {
            run_waiting(Arc::clone(&api), conv_id.clone(), mode);
        } else {
            // A team seat's run ended: its place in the seat queue goes to the next seat.
            let ended = if reason == "done" && !failed.is_empty() { "error" } else { reason };
            if let Some(notice) = super::seat_queue::seat_turn_ended(&conv_id, ended, &failed) {
                let alert = crate::notify::Alert { title: "A team seat could not start".into(), status: "start failed".into(), level: "ask".into(), kind: "chat".into(), target_id: conv_id.clone(), detail: notice };
                crate::notify::alert(&api, alert);
            }
        }
        crate::agent::teams::deliver::on_agent_stopped(&api, &conv_id, reason).await;
    });
}

/// A run for what waits for an idle chat ([`next_turns`]). A chat that runs again already
/// (someone started it meanwhile) takes it after its own turn instead.
fn run_waiting(api: Arc<Api>, conv_id: String, mode: String) {
    let (cid, run_id) = (conv_id.clone(), uuid4());
    let _ = RUNS.start(&cid, &run_id, move |cancel| -> BoxFuture<'static, ()> {
        Box::pin(async move {
            let queue = next_turns(&conv_id, &mode);
            turns(api, conv_id, mode, queue, cancel).await;
        })
    });
}

/// An agent's, a workflow's or the keeper's start of a chat (`start_chat`): the same run as a
/// person's send. `first` is the message and the files on it. A team member's turn takes its
/// slot, and starts with the PC's memory when that is short ([`with_memory_note`]).
pub async fn agent_turns(api: Arc<Api>, conv_id: String, mode: String, (first, attachments): (String, Vec<Value>), cancel: Cancel) {
    let first = with_memory_note(&api, &conv_id, first).await;
    let queue = agent_start(&conv_id, &mode, first, attachments);
    turns(api, conv_id, mode, queue, cancel).await;
}

/// The turns of a run an agent's message starts: a send of the person's that waits for the
/// chat goes before it (the notes a stopped chat had waiting start it before its own wake does).
fn agent_start(conv_id: &str, mode: &str, first: String, attachments: Vec<Value>) -> Vec<Turn> {
    let mut queue = person_turns(conv_id, mode);
    if queue.is_empty() || !attachments.is_empty() {
        // Files go only with a turn of their own: what waits in RUNS is text.
        queue.push((first, mode.to_string(), TurnExtras { attachments, ..TurnExtras::default() }));
    } else {
        RUNS.queue_pending(conv_id, &first);
    }
    queue
}

/// A member's agent-started turn under the memory line: its task starts with the free memory
/// and the biggest programs, so it keeps its work light, and the windows hear the warning once
/// per spell. It never waits and is never refused.
async fn with_memory_note(api: &Api, conv_id: &str, first: String) -> String {
    let (task, warning) = crate::api::health::admission::start_note(api, conv_id, "agent").await;
    if let Some(warning) = warning {
        api.publish(vec![warning]);
    }
    match task {
        Some(task) => format!("{task}\n\n{first}"),
        None => first,
    }
}

/// `run_message` for a person's send: the run id, "queued" (the chat runs), HELD_FOR_MODEL
/// or "" (refused, its error pushed).
async fn run_message(api: &Arc<Api>, conv_id: &str, text: &str, mode: &str, model: &str, attachments: Vec<Value>, resume: bool) -> Result<String, String> {
    let Some((project_id, mut doc)) = load(api, conv_id, resume).await? else {
        error(api, conv_id, "Conversation not found");
        return Ok(String::new());
    };
    // Before the send is queued or saved: a refused one keeps nothing of it, so the person
    // can change the model or the files and send it again.
    if !resume {
        if let Some(why) = refused_attachments(api, &doc, model, &attachments).await? {
            error(api, conv_id, &why);
            return Ok(format!("{REFUSED}{why}"));
        }
    }
    RUNS.resume_by_person(conv_id);
    crate::agent::teams::deliver::person_wrote(conv_id);
    // A chat the person writes to never waits in the seat queue: this send starts it.
    super::seat_queue::drop_waiting(conv_id);
    if RUNS.is_running(conv_id) {
        // A turn waiting on a question takes no queued message until it is answered: a send
        // while one is open answers it (the window may have lost its card).
        if let Some(rid) = open_question(api, conv_id).await.filter(|_| !text.trim().is_empty() && attachments.is_empty()) {
            if crate::panel_rest::ui_rpc::respond(api, &rid, &json!({}), text).await? {
                api.publish(vec![json!({"type": "ui_rpc_settled", "request_id": rid})]);
                return Ok("queued".into());
            }
        }
        // The chat's AI is the composer's pick by now (`sync_composer_selection`).
        let other = other_ai(conv_id, &field(&doc, "model"), &field(&doc, "coding_agent")).await;
        return Ok(queued_send(api, conv_id, text, mode, attachments, other).await);
    }
    let saved_model = field(&doc, "model");
    let mut chosen = turn_model(if model.trim().is_empty() { &saved_model } else { model });
    let mut why = String::new();
    if chosen.is_empty() && agent_id(&field(&doc, "coding_agent")) == "ducky" {
        (chosen, why) = take_chat_model(api, &project_id, &mut doc).await?;
    }
    if chosen.is_empty() {
        let why = if why.is_empty() { NO_MODEL.to_string() } else { why };
        if resume || text.trim().is_empty() {
            error(api, conv_id, &why);
            return Ok(String::new());
        }
        let item = json!({"text": text, "mode": if mode.is_empty() { "agent" } else { mode }, "attachments": attachments, "parent": "", "started_by": null});
        let held = RUNS.hold_for_model(conv_id, item);
        api.publish(vec![json!({"type": "model_needed", "conv_id": conv_id, "held": held, "text": why})]);
        return Ok(HELD_FOR_MODEL.into());
    }
    // The probe's provider needs no gateway (Python's tests stub the credential).
    if agent_id(&field(&doc, "coding_agent")) == "ducky" && fake_provider().is_none() && !gateway_ready(api, &project_id, &mut doc, &chosen).await? {
        return Ok(String::new());
    }
    let has_user = doc.get("messages").and_then(Value::as_array).is_some_and(|m| m.iter().any(|m| m["role"] == "user"));
    if resume && !has_user {
        error(api, conv_id, "Nothing to continue");
        return Ok(String::new());
    }
    let text = text.to_string();
    let extras = TurnExtras { resume, attachments: if resume { Vec::new() } else { attachments.clone() } };
    let run_id = uuid4();
    let (api2, cid, mode2, first) = (Arc::clone(api), conv_id.to_string(), if mode.is_empty() { "agent".to_string() } else { mode.to_lowercase() }, text.clone());
    match RUNS.start(conv_id, &run_id, move |cancel| turns(api2, cid, mode2.clone(), vec![(first, mode2, extras)], cancel)) {
        Ok(()) => Ok(run_id),
        Err(_) => {
            let other = other_ai(conv_id, &field(&doc, "model"), &field(&doc, "coding_agent")).await;
            Ok(queued_send(api, conv_id, &text, mode, attachments, other).await)
        }
    }
}

/// `_take_chat_model`: a Ducky chat with no model takes the Default Model, else a gateway's
/// fallback model, saved and told to the window. `(model, why)`; with neither, model is "".
async fn take_chat_model(api: &Api, project_id: &str, doc: &mut Map<String, Value>) -> Result<(String, String), String> {
    let default_model = field(&super::conversations::settings(api).await?, "default_model").trim().to_string();
    let (choice, why) = chat_model_choice(&super::conversations::model_catalog().await, &default_model, false);
    let Some(choice) = choice else { return Ok((String::new(), why)) };
    doc.insert("coding_agent".into(), json!(choice.coding_agent));
    doc.insert("model".into(), json!(choice.model));
    if !choice.provider.is_empty() || choice.coding_agent != "ducky" {
        doc.insert("provider".into(), json!(choice.provider));
    }
    doc.insert("settings_edited".into(), json!(now()));
    save(api, project_id, doc.clone(), None).await?;
    chats_changed(api, doc);
    api.publish(vec![json!({"type": "model_adopted", "conv_id": doc["id"], "model": choice.model, "coding_agent": choice.coding_agent, "provider": choice.provider})]);
    Ok((choice.model, String::new()))
}

/// A group send's files, stored on the group chat's row (`_persist_group_attachments`).
/// Err: why they could not be saved (the send is refused).
async fn group_attachments(api: &Api, group_id: &str, attachments: &[Value]) -> Result<Vec<Value>, String> {
    if attachments.is_empty() {
        return Ok(Vec::new());
    }
    let fields = super::conversations::settings(api).await?;
    let policy = crate::files::ignore::IgnorePolicy::from_settings(&fields, Vec::new())?;
    crate::files::media::persist_message_attachments(group_id, now(), attachments, &policy).map(|(rows, _failed)| rows)
}

/// The chat's oldest open question's request id.
async fn open_question(api: &Api, conv_id: &str) -> Option<String> {
    let question = crate::panel_rest::ui_rpc::pending_question(api, conv_id).await.ok()??;
    question["request_id"].as_str().map(str::to_string)
}

/// Stop this chat's turn and wait a moment for it; false when it is still stopping.
async fn stop_and_wait(api: &Api, conv_id: &str) -> bool {
    if !RUNS.is_running(conv_id) {
        return true;
    }
    stop(api, conv_id).await;
    RUNS.wait_for_idle(conv_id, STOP_WAIT).await
}

async fn stop(api: &Api, conv_id: &str) {
    cancel_group_run(conv_id);
    // Stop ends its open question cards too.
    let settled = crate::panel_rest::ui_rpc::drop_for_conv(api, conv_id).await.unwrap_or_default();
    api.publish(settled.into_iter().map(|rid| json!({"type": "ui_rpc_settled", "request_id": rid})).collect());
    QUEUED.lock().unwrap_or_else(|e| e.into_inner()).remove(conv_id);
    super::seat_queue::drop_waiting(conv_id); // a Stop takes a waiting seat out of line too
    RUNS.cancel(conv_id, true);
}

pub(super) async fn send_message(api: Arc<Api>, args: Map<String, Value>) -> Result<Value, String> {
    let (cid, text, mode, model) = (s(&args, "conv_id"), s(&args, "text"), s(&args, "mode"), s(&args, "model"));
    ensure_file_path(&api, &cid, &s(&args, "file_path")).await?;
    sync_composer_selection(&api, &cid, &model, &s(&args, "coding_agent")).await?;
    let attachments = list(&args, "attachments");
    if load(&api, &cid, false).await?.is_some_and(|(_, doc)| doc.get("is_group").is_some_and(truthy)) {
        let stored = match group_attachments(&api, &cid, &attachments).await {
            Ok(stored) => stored,
            Err(why) => {
                error(&api, &cid, &why);
                return Ok(json!({"run_id": ""}));
            }
        };
        let run_id = run_group_turn(Arc::clone(&api), &cid, &text, &mode, &model, GROUP_TIMEOUT_S, stored).await;
        return Ok(json!({"run_id": run_id}));
    }
    Ok(match run_message(&api, &cid, &text, &mode, &model, attachments, false).await?.as_str() {
        // The window puts the text and its attachments back in the box.
        refused if refused.starts_with(REFUSED) => json!({"run_id": "", "refused": &refused[REFUSED.len()..]}),
        HELD_FOR_MODEL => json!({"run_id": "", "held_for_model": "1"}),
        "queued" => json!({"ok": true, "queued": true, "note": "Sent — the agent takes it at its next step"}),
        QUEUED_NEXT => json!({"ok": true, "queued": true, "note": "Sent — it runs on the AI you picked when this turn ends"}),
        run_id => json!({"run_id": run_id}),
    })
}

/// The composer picked a model for a chat whose messages waited for one: save the pick the
/// way a send does, then run them in order.
pub(super) async fn run_held_messages(api: Arc<Api>, args: Map<String, Value>) -> Result<Value, String> {
    let (cid, model) = (s(&args, "conv_id"), s(&args, "model"));
    if turn_model(&model).is_empty() {
        return Ok(json!({"ok": false, "error": "Pick a model first."}));
    }
    sync_composer_selection(&api, &cid, &model, &s(&args, "coding_agent")).await?;
    let held = RUNS.release_held(&cid);
    let ran = held.len();
    tokio::spawn(async move {
        for item in held {
            let _ = run_message(&api, &cid, &pystr(&item["text"]), &pystr(&item["mode"]), "", item["attachments"].as_array().cloned().unwrap_or_default(), false).await;
        }
    });
    Ok(json!({"ok": true, "ran": ran}))
}

pub(super) async fn held_for_model(_api: Arc<Api>, args: Map<String, Value>) -> Result<Value, String> {
    Ok(json!({"ok": true, "held": RUNS.held_for_model(&s(&args, "conv_id"))}))
}

/// Continue a chat an update switch stopped (`update_swap.continue_chats`): its saved turn
/// resumes in `mode` with the chat's own model.
pub async fn continue_after_update(api: &Arc<Api>, conv_id: &str, mode: &str) -> Result<String, String> {
    run_message(api, conv_id, "", mode, "", Vec::new(), true).await
}

/// Resume the last interrupted turn without a new message.
pub(super) async fn continue_interrupted(api: Arc<Api>, args: Map<String, Value>) -> Result<Value, String> {
    let cid = s(&args, "conv_id");
    ensure_file_path(&api, &cid, &s(&args, "file_path")).await?;
    sync_composer_selection(&api, &cid, &s(&args, "model"), &s(&args, "coding_agent")).await?;
    match load(&api, &cid, false).await? {
        Some((_, doc)) if !doc.get("is_group").is_some_and(truthy) => {}
        _ => return Ok(json!({"run_id": ""})),
    }
    let run_id = run_message(&api, &cid, "", &s(&args, "mode"), &s(&args, "model"), Vec::new(), true).await?;
    Ok(json!({"run_id": if run_id == "queued" || run_id == HELD_FOR_MODEL { String::new() } else { run_id }}))
}

/// Edit + resend: the last user message and everything after it go, then a normal send.
pub(super) async fn resend_last_user_message(api: Arc<Api>, args: Map<String, Value>) -> Result<Value, String> {
    let cid = s(&args, "conv_id");
    if load(&api, &cid, false).await?.is_none() || !stop_and_wait(&api, &cid).await {
        return Ok(json!({"run_id": ""}));
    }
    let Some((project_id, doc)) = load(&api, &cid, true).await? else { return Ok(json!({"run_id": ""})) };
    let mut messages = doc.get("messages").and_then(Value::as_array).cloned().unwrap_or_default();
    if let Some(last) = messages.iter().rposition(|m| m["role"] == "user") {
        messages.truncate(last);
        save(&api, &project_id, doc, Some(messages)).await?;
    }
    send_message(api, args).await
}

/// `rewind_to_message`'s check: the stored index `row_id` names, when it is still the
/// user message with this text.
pub fn rewind_index(messages: &[Value], row_id: &Value, text: &str) -> Result<usize, &'static str> {
    let row = match row_id {
        Value::Number(_) => row_id.as_i64().or_else(|| float(row_id).filter(|f| f.is_finite()).map(|f| f.trunc() as i64)),
        Value::String(raw) => raw.trim().parse::<i64>().ok(),
        Value::Bool(b) => Some(*b as i64),
        _ => None,
    }
    .ok_or("Unknown message.")?;
    if row.rem_euclid(ROW_ID_STEP) != 0 {
        return Err(CHANGED);
    }
    let index = row.div_euclid(ROW_ID_STEP);
    let msg = usize::try_from(index).ok().and_then(|i| messages.get(i)).filter(|m| m.is_object()).ok_or(CHANGED)?;
    let stored = match msg.get("text") {
        Some(v) => v,
        None => msg.get("content").unwrap_or(&Value::Null),
    };
    let stored = if truthy(stored) { pystr(stored) } else { String::new() };
    if msg["role"] != "user" || stored.trim() != text.trim() {
        return Err(CHANGED);
    }
    Ok(index as usize)
}

/// Restart from here: this user message and everything after it go, as if never sent. A
/// coding agent's resumed session still holds the erased turns, so it is dropped.
pub(super) async fn rewind_to_message(api: Arc<Api>, args: Map<String, Value>) -> Result<Value, String> {
    let cid = s(&args, "conv_id");
    if load(&api, &cid, false).await?.is_none() {
        return Ok(json!({"ok": false, "error": "Chat not found."}));
    }
    if !stop_and_wait(&api, &cid).await {
        return Ok(json!({"ok": false, "error": "The agent is still stopping. Try again in a moment."}));
    }
    let Some((project_id, doc)) = load(&api, &cid, true).await? else { return Ok(json!({"ok": false, "error": "Chat not found."})) };
    let mut messages = doc.get("messages").and_then(Value::as_array).cloned().unwrap_or_default();
    let index = match rewind_index(&messages, args.get("row_id").unwrap_or(&Value::Null), &s(&args, "text")) {
        Ok(index) => index,
        Err(why) => return Ok(json!({"ok": false, "error": why})),
    };
    messages.truncate(index);
    let mut conv = Value::Object(doc);
    if !field(conv.as_object().unwrap_or(&Map::new()), "upstream_session_id").trim().is_empty() {
        crate::agent::cli::session_refresh::mark_rewound(&api, &mut conv).await?;
    }
    // ponytail: no prompt cache to invalidate here; the Rust runner builds its prompt fresh.
    save(&api, &project_id, conv.as_object().cloned().unwrap_or_default(), Some(messages)).await?;
    Ok(json!({"ok": true, "kept": index}))
}

pub(super) async fn cancel_agent(api: Arc<Api>, args: Map<String, Value>) -> Result<Value, String> {
    let cid = s(&args, "conv_id");
    if !cid.is_empty() {
        stop(&api, &cid).await;
    } else {
        for gid in list_group_running_ids() {
            cancel_group_run(&gid);
        }
        QUEUED.lock().unwrap_or_else(|e| e.into_inner()).clear();
        for running in RUNS.running() {
            RUNS.cancel(&running, true);
        }
    }
    Ok(json!(true))
}

/// Send now on a queued message: the running turn takes it at its next tool call. ok
/// false: no turn runs, or it was stopped and is still ending (send it as a normal
/// message); delivered: a turn already took it. `coding_agent` and `model` are the AI the
/// message was written for: when the turn runs on another one it is not offered
/// (`other_ai: true`), and it runs as the next turn.
pub(super) async fn steer_message(_api: Arc<Api>, args: Map<String, Value>) -> Result<Value, String> {
    let (cid, sid, text) = (s(&args, "conv_id"), s(&args, "steer_id"), s(&args, "text"));
    let other = !text.trim().is_empty() && other_ai(&cid, &s(&args, "model"), &s(&args, "coding_agent")).await;
    let (ok, delivered) = {
        let mut steer = STEER.lock().unwrap_or_else(|e| e.into_inner());
        let ok = !other && steer.post(&cid, &sid, &text, RUNS.is_running(&cid) && !RUNS.is_stopping(&cid), now());
        (ok, steer.was_delivered(&cid, &sid))
    };
    if ok {
        RUNS.free_cards(&cid); // the person is there: a workflow step's card waits for them now
        past_the_helpers(&cid).await;
    }
    let mut out = json!({"ok": ok, "delivered": delivered});
    if other {
        out["other_ai"] = json!(true);
    }
    Ok(out)
}

pub(super) async fn list_running_agents(_api: Arc<Api>, _args: Map<String, Value>) -> Result<Value, String> {
    let mut ids = RUNS.running();
    for gid in list_group_running_ids() {
        if !ids.contains(&gid) {
            ids.push(gid);
        }
    }
    Ok(json!(ids))
}

pub(super) async fn wait_for_agent_idle(_api: Arc<Api>, args: Map<String, Value>) -> Result<Value, String> {
    let timeout = args.get("timeout").filter(|v| !v.is_null()).and_then(float).unwrap_or(2.0).clamp(0.0, 3600.0);
    Ok(json!(RUNS.wait_for_idle(&s(&args, "conv_id"), Duration::from_secs_f64(timeout)).await))
}

/// The parity probe: `{url}` sets the fake provider ("" clears it).
pub fn set_fake_provider(url: &str) {
    *FAKE_PROVIDER.lock().unwrap_or_else(|e| e.into_inner()) = (!url.is_empty()).then(|| url.to_string());
}

/// The rewind check over a list of cases, for the parity test.
pub fn probe_rewind(body: &Value) -> Value {
    let messages = body["messages"].as_array().cloned().unwrap_or_default();
    let answers: Vec<Value> = body["cases"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|case| match rewind_index(&messages, &case["row_id"], &pystr(&case["text"])) {
            Ok(index) => json!(index),
            Err(why) => json!(why),
        })
        .collect();
    json!(answers)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_steer_names_the_files_sent_with_it() {
        let paths = vec!["C:/chats/c1/attachments/1_0_shot.png".to_string()];
        assert_eq!(with_files(" look ", &paths), "look\n\nThe person attached these files (open pictures with view_image, other files with workspace_read_file):\n- C:/chats/c1/attachments/1_0_shot.png");
        assert!(with_files("", &paths).starts_with("The person attached"));
    }

    #[tokio::test]
    async fn a_send_into_a_stopping_turn_is_the_chats_next_turn() {
        let dir = std::env::temp_dir().join(format!("ducky-send-stopping-{}", uuid4()));
        let api = Api::new(Arc::new(crate::store::http::Repos::new(dir.clone())), HashMap::new());
        let conv = format!("stopping-{}", uuid4());
        // A stopped run that takes a moment to end, as a coding agent's does.
        RUNS.start(&conv, "r", |cancel| async move {
            cancel.wait().await;
            tokio::time::sleep(Duration::from_millis(100)).await;
        })
        .unwrap();
        RUNS.cancel(&conv, true);
        assert!(RUNS.is_stopping(&conv));
        assert_eq!(queue_person_send(&api, &conv, "after the stop", "plan", Vec::new(), false).await, "queued");
        assert_eq!(queue_person_send(&api, &conv, " ", "agent", Vec::new(), false).await, "", "a resume waits for the stop");
        let steered = STEER.lock().unwrap().has_queued(&conv, now());
        assert!(!steered && !QUEUED.lock().unwrap().contains_key(&conv), "a stopped turn is offered no steer");
        // Its end wakes the chat for the send: the next run's own turn, in the send's mode.
        assert!(RUNS.wait_for_idle(&conv, Duration::from_secs(5)).await);
        assert!(RUNS.take_woken(&conv));
        let waiting: Vec<(String, String)> = next_turns(&conv, "agent").into_iter().map(|(text, mode, _)| (text, mode)).collect();
        assert_eq!(waiting, vec![("after the stop".to_string(), "plan".to_string())]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn the_persons_message_runs_before_what_agents_and_background_runs_left() {
        let dir = std::env::temp_dir().join(format!("ducky-send-first-{}", uuid4()));
        let api = Api::new(Arc::new(crate::store::http::Repos::new(dir.clone())), HashMap::new());
        let conv = format!("first-{}", uuid4());
        let texts = |turns: Vec<Turn>| turns.into_iter().map(|(text, _, _)| text).collect::<Vec<_>>();
        RUNS.start(&conv, "r", |cancel| async move {
            cancel.wait().await;
            tokio::time::sleep(Duration::from_millis(100)).await;
        })
        .unwrap();
        RUNS.cancel(&conv, true);
        // A stopped turn still ending: background notes land, then the person writes.
        RUNS.queue_pending(&conv, "[Background] tests finished");
        assert_eq!(queue_person_send(&api, &conv, "how long until it is done?", "agent", Vec::new(), false).await, "queued");
        assert!(RUNS.wait_for_idle(&conv, Duration::from_secs(5)).await);
        // A note's own start of the chat, faster than the chat's wake, gives way too.
        assert_eq!(texts(agent_start(&conv, "agent", "[Background] build finished".into(), Vec::new())), vec!["how long until it is done?"]);
        assert_eq!(texts(next_turns(&conv, "agent")), vec!["[Background] tests finished\n\n[Background] build finished"]);
        assert_eq!(texts(agent_start(&conv, "agent", "mail".into(), Vec::new())), vec!["mail"], "nobody waits: it runs");
        // A workflow's message keeps its pictures: it runs in the same run, after the person's.
        RUNS.queue_person_send(&conv, "look here first", "agent", Vec::new());
        let queue = agent_start(&conv, "agent", "describe it".into(), vec![json!({"kind": "image", "name": "shot.png"})]);
        assert_eq!((queue[0].2.attachments.len(), queue[1].2.attachments.len()), (0, 1));
        assert_eq!(texts(queue), vec!["look here first", "describe it"]);

        // A text no tool call took runs next, and that turn is not handed it a second time.
        RUNS.start(&conv, "r2", |cancel| async move { cancel.wait().await }).unwrap();
        assert_eq!(queue_person_send(&api, &conv, "use blue", "agent", Vec::new(), false).await, "queued");
        assert!(STEER.lock().unwrap().has_queued(&conv, now()));
        assert_eq!(texts(next_turns(&conv, "agent")), vec!["use blue"]);
        assert!(!STEER.lock().unwrap().has_queued(&conv, now()));
        RUNS.cancel(&conv, true);
        assert!(RUNS.wait_for_idle(&conv, Duration::from_secs(5)).await);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_message_for_another_ai_stays_out_of_the_running_turn() {
        let dir = std::env::temp_dir().join(format!("ducky-send-other-ai-{}", uuid4()));
        let api = Api::new(Arc::new(crate::store::http::Repos::new(dir.clone())), HashMap::new());
        let conv = format!("other-ai-{}", uuid4());
        RUNS.start(&conv, "r", |cancel| async move { cancel.wait().await }).unwrap();
        assert!(!other_ai(&conv, "gpt-mini", "claude_code").await, "a turn that named no AI takes any message");
        RUNS.set_ai(&conv, json!({"coding_agent": "codex", "model": "gpt", "provider": ""}));
        assert!(!other_ai(&conv, "gpt", "codex").await && !other_ai(&conv, "", "").await && !other_ai(&conv, " Default ", "Codex").await);
        assert!(other_ai(&conv, "gpt", "claude-code").await, "another agent");
        assert!(other_ai(&conv, "gpt-mini", "codex").await, "another model");
        // Sent with the composer's pick: kept out of another AI's turn, taken by the turn's own.
        let steer = |sid: &str, agent: &str| {
            let args = json!({"conv_id": conv, "steer_id": sid, "text": "use blue", "coding_agent": agent, "model": "gpt"});
            steer_message(Arc::clone(&api), args.as_object().cloned().unwrap())
        };
        assert_eq!(steer("s1", "claude_code").await.unwrap(), json!({"ok": false, "delivered": false, "other_ai": true}));
        assert!(!STEER.lock().unwrap().has_queued(&conv, now()), "never offered to the Codex turn");
        assert_eq!(steer("s2", "codex").await.unwrap(), json!({"ok": true, "delivered": false}));
        // A send while it runs is the chat's next turn, files and all, never a steer.
        assert_eq!(queue_person_send(&api, &conv, "for claude", "agent", Vec::new(), true).await, QUEUED_NEXT);
        assert_eq!(queue_person_send(&api, &conv, "", "agent", Vec::new(), true).await, "");
        assert!(!QUEUED.lock().unwrap().contains_key(&conv));
        RUNS.cancel(&conv, false);
        assert!(RUNS.wait_for_idle(&conv, Duration::from_secs(5)).await);
        STEER.lock().unwrap().end_run(&conv);
        let waiting: Vec<String> = next_turns(&conv, "agent").into_iter().map(|(text, _, _)| text).collect();
        assert_eq!(waiting, vec!["for claude".to_string()]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_turn_that_asked_for_a_smaller_session_carries_on_once() {
        let dir = std::env::temp_dir().join(format!("ducky-send-carry-{}", uuid4()));
        let api = Api::new(Arc::new(crate::store::http::Repos::new(dir.clone())), HashMap::new());
        let (conv, other) = (format!("carry-{}", uuid4()), format!("carry-{}", uuid4()));
        let started = now();
        assert!(!asked_smaller_session(&api, &conv, started).await, "no ask, no carry-on");
        let store = api.repos.store().await.unwrap();
        kv::set_doc(store, "workspace_state", format!("compact_session:{conv}"), json!({"reason": "", "at": started + 1.0})).await.unwrap();
        kv::set_doc(store, "workspace_state", format!("fresh_session:{other}"), json!({"handoff": "h", "at": started + 1.0})).await.unwrap();
        assert!(asked_smaller_session(&api, &conv, started).await);
        assert!(asked_smaller_session(&api, &other, started).await, "a fresh session counts too");
        assert!(!asked_smaller_session(&api, &conv, started + 2.0).await, "an ask from an earlier turn starts nothing");
        // Nothing waits: one carry-on turn in the turn's mode, then none for the rest of the run.
        let mut carried_on = false;
        let next: Vec<(String, String)> = after_turn(&conv, "plan", true, &mut carried_on).into_iter().map(|(text, mode, _)| (text, mode)).collect();
        assert_eq!(next, vec![(CARRY_ON.to_string(), "plan".to_string())]);
        assert!(after_turn(&conv, "plan", true, &mut carried_on).is_empty(), "one carry-on per run");
        // What waited goes first: its turn applies the ask, so no carry-on is spent.
        QUEUED.lock().unwrap().entry(other.clone()).or_default().push(("s-1".into(), "and also this".into()));
        let mut spent = false;
        let next: Vec<String> = after_turn(&other, "agent", true, &mut spent).into_iter().map(|(text, _, _)| text).collect();
        assert_eq!((next, spent), (vec!["and also this".to_string()], false));
        let mut none = false;
        assert!(after_turn(&conv, "agent", false, &mut none).is_empty() && !none, "no ask, nothing to run");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_member_turn_starts_with_the_memory_words_only_when_memory_is_short() {
        use crate::api::health::admission;
        let dir = std::env::temp_dir().join(format!("ducky-send-memory-{}", uuid4()));
        let api = Api::new(Arc::new(crate::store::http::Repos::new(dir.clone())), HashMap::new());
        let (low, roomy) = (format!("member-low-{}", uuid4()), format!("member-roomy-{}", uuid4()));
        admission::pretend(&low, "member", 0.4, 16.0);
        admission::pretend(&roomy, "member", 50.0, 64.0);
        let said = with_memory_note(&api, &low, "Do your point.".into()).await;
        assert!(said.starts_with("[Ducky] Low RAM: 0.4 GB of 16 GB free."), "{said}");
        assert!(said.ends_with("\n\nDo your point."), "the task itself follows the words");
        assert_eq!(with_memory_note(&api, &roomy, "Do your point.".into()).await, "Do your point.");
        admission::release(&low);
        admission::release(&roomy);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A chat on `model` with the gateways' list and the settings a send reads, in its own store.
    async fn chat_on(model: &str, agent: &str, settings: Value) -> (Arc<Api>, String, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("ducky-send-fit-{}", uuid4()));
        let api = Api::new(Arc::new(crate::store::http::Repos::new(dir.clone())), HashMap::new());
        let store = api.repos.store().await.unwrap();
        let listed = json!({"openai": [
            {"id": "blind", "supports_tools": true},
            {"id": "eyes", "supports_vision": true, "supports_tools": true},
            {"id": "small", "supports_vision": true, "context_limit": 1_000},
        ]});
        kv::set_doc(store, "cache_docs", "models_cache".into(), listed).await.unwrap();
        api.repos.settings().await.unwrap().save_fields(settings.as_object().cloned().unwrap_or_default(), Map::new(), None).await.unwrap();
        let conv = format!("fit-{}", uuid4());
        let doc = json!({"id": conv, "title": "fit", "model": model, "coding_agent": agent, "provider": "openai"});
        save(&api, "p-fit", doc.as_object().cloned().unwrap(), Some(Vec::new())).await.unwrap();
        (api, conv, dir)
    }

    async fn send(api: &Arc<Api>, conv: &str, attachments: Value) -> Value {
        let args = json!({"conv_id": conv, "text": "look at this", "mode": "agent", "attachments": attachments});
        send_message(Arc::clone(api), args.as_object().cloned().unwrap()).await.unwrap()
    }

    /// Refused before it was queued or saved: no turn, no row in the chat.
    async fn nothing_kept(api: &Arc<Api>, conv: &str) {
        assert!(!RUNS.is_running(conv));
        let (_, doc) = load(api, conv, true).await.unwrap().unwrap();
        assert!(doc.get("messages").and_then(Value::as_array).is_none_or(Vec::is_empty));
    }

    const PICTURE: &str = "aGk=";

    #[tokio::test]
    async fn a_picture_sent_to_a_model_that_cannot_see_is_refused_up_front() {
        let (api, conv, dir) = chat_on("blind", "ducky", json!({})).await;
        let picture = json!([{"kind": "image", "name": "shot.png", "data_base64": PICTURE}]);
        let out = send(&api, &conv, picture.clone()).await;
        assert_eq!(out, json!({"run_id": "", "refused": "Model 'blind' does not support images — pick a vision model or remove images."}));
        nothing_kept(&api, &conv).await;
        // Claude Code and Codex open the picture themselves, as they did before.
        let (_, doc) = load(&api, &conv, false).await.unwrap().unwrap();
        let mut codex = doc.clone();
        codex.insert("coding_agent".into(), json!("codex"));
        assert_eq!(refused_attachments(&api, &codex, "", picture.as_array().unwrap()).await.unwrap(), None);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_picture_for_a_model_the_gateways_do_not_list_goes_out() {
        let (api, conv, dir) = chat_on("brand-new", "ducky", json!({})).await;
        let (_, doc) = load(&api, &conv, false).await.unwrap().unwrap();
        let picture = json!([{"kind": "image", "name": "shot.png", "data_base64": PICTURE}]);
        assert_eq!(refused_attachments(&api, &doc, "", picture.as_array().unwrap()).await.unwrap(), None);
        // The same picture to a listed model that can't see is still refused.
        assert!(refused_attachments(&api, &doc, "blind", picture.as_array().unwrap()).await.unwrap().is_some_and(|why| why.contains("does not support images")));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn an_agent_started_member_turn_holds_its_slot_until_its_run_ends() {
        use crate::api::health::admission;
        let dir = std::env::temp_dir().join(format!("ducky-send-slot-{}", uuid4()));
        let api = Api::new(Arc::new(crate::store::http::Repos::new(dir.clone())), HashMap::new());
        let conv = format!("member-slot-{}", uuid4());
        admission::pretend(&conv, "member", 0.4, 16.0);
        // Stopped before it starts: the run takes its slot, runs no turn, and ends.
        let (stop, cancel) = Cancel::new();
        stop.send(true).unwrap();
        agent_turns(Arc::clone(&api), conv.clone(), "agent".into(), ("Do your point.".into(), Vec::new()), cancel).await;
        assert!(admission::holds(&conv), "the seat line counts the member's turn");
        let deadline = std::time::Instant::now() + Duration::from_secs(40);
        while admission::holds(&conv) && std::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(!admission::holds(&conv), "the run's end frees the slot");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn the_max_images_per_message_setting_caps_a_send() {
        let (api, conv, dir) = chat_on("eyes", "ducky", json!({"max_images_per_message": 2})).await;
        let three: Vec<Value> = (0..3).map(|i| json!({"kind": "image", "name": format!("{i}.png"), "data_base64": PICTURE})).collect();
        assert_eq!(send(&api, &conv, json!(three)).await["refused"], "At most 2 images per message");
        nothing_kept(&api, &conv).await;
        let (_, doc) = load(&api, &conv, false).await.unwrap().unwrap();
        assert_eq!(refused_attachments(&api, &doc, "", &three[..2]).await.unwrap(), None, "two fit");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_file_too_big_for_a_model_that_cannot_read_in_parts_is_refused_with_its_size() {
        let (api, conv, dir) = chat_on("small", "ducky", json!({})).await;
        let big = json!([{"kind": "file", "name": "notes.md", "text": "word ".repeat(20_000)}]);
        let why = send(&api, &conv, big.clone()).await["refused"].as_str().unwrap_or_default().to_string();
        assert!(why.starts_with("notes.md is about ") && why.ends_with("small holds 1,000 tokens, so the files in one message can use about 750. Pick a model with a bigger context window, or attach less."), "{why}");
        nothing_kept(&api, &conv).await;
        // A model with Ducky's read tools takes it: the file goes by its saved path.
        let (_, doc) = load(&api, &conv, false).await.unwrap().unwrap();
        let mut reader = doc.clone();
        reader.insert("model".into(), json!("blind"));
        assert_eq!(refused_attachments(&api, &reader, "", big.as_array().unwrap()).await.unwrap(), None);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_rewind_cuts_only_where_the_message_still_is() {
        let messages = vec![json!({"role": "user", "text": "hi"}), json!({"role": "assistant", "content": "yo"}), json!({"role": "user", "content": " again "})];
        assert_eq!(rewind_index(&messages, &json!(0), "hi"), Ok(0));
        assert_eq!(rewind_index(&messages, &json!(2 * ROW_ID_STEP), "again"), Ok(2));
        assert_eq!(rewind_index(&messages, &json!(ROW_ID_STEP + 1), "yo"), Err(CHANGED));
        assert_eq!(rewind_index(&messages, &json!(ROW_ID_STEP), "yo"), Err(CHANGED));
        assert_eq!(rewind_index(&messages, &json!(9 * ROW_ID_STEP), ""), Err(CHANGED));
        assert_eq!(rewind_index(&messages, &json!("x"), "hi"), Err("Unknown message."));
        assert_eq!(rewind_index(&messages, &Value::Null, "hi"), Err("Unknown message."));
    }

    #[tokio::test]
    async fn a_chats_tools_hear_its_ducky_and_its_model() {
        let doc = json!({"id": "c1", "profile_id": "p1", "ducky_name": "Builder", "model": "gpt-mini", "parent_conv_id": "hub", "coding_agent": "Claude-Code"});
        let who = json!({"conv_id": "c1", "profile_id": "p1", "ducky_name": "Builder", "model": "gpt-mini", "group_id": "hub", "coding_agent": "claude_code"});
        assert_eq!(identity_of("c1", doc.as_object().unwrap()), who);
        assert_eq!(caller("").await, Value::Null, "no chat: the person");
        let gone = format!("gone-{}", uuid4());
        assert_eq!(caller(&gone).await, json!({"conv_id": gone}), "a chat that can't be read has no known model");
    }

    #[test]
    fn agent_ids() {
        assert_eq!(agent_id(""), "ducky");
        assert_eq!(agent_id("Default"), "ducky");
        assert_eq!(agent_id("claude-code"), "claude_code");
        assert_eq!(turn_model(" Default "), "");
        let reg = registry(vec![json!({"id": "Claude-Code", "aliases": ["Claude"]}), json!({"id": "codex"}), json!({"label": "no id"})]);
        assert_eq!(reg.normalize(Some("claude")), "claude_code");
        assert_eq!(reg.normalize(Some("Codex")), "codex");
        assert_eq!(reg.normalize(Some("ghost")), "ducky");
    }
}
