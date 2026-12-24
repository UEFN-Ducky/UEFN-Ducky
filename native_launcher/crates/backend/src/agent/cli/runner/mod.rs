//! One coding-agent turn of a chat (`backend/agent/coding_agents/runner.py`
//! `run_coding_agent_message`): `prep` works out what the launch is handed, `checkpoint`
//! saves the reply as it streams and ends the turn, `usage` books what the run used.
//!
//! The agent itself (Claude Code, Codex, Cursor…) is a Store plugin's adapter: an
//! [`Adapter`] here. The pieces other ports build come in as [`Setup`]: the system prompt
//! and skill packs, the skill and memory hints, the `uefn` server block, the run's identity.
//!
//! A chat's real coding turn runs in the plugin host (`agent/turn/chat.rs`
//! `coding_agent_turn`), and the host's `run_coding_agent_message` calls the plugin's own
//! hooks there: `before_launch` (login), `on_needs_login`, `thinking_env` (`_thinking_env`),
//! `normalize_model` (`_normalize_launch_model`) and `request_stop` (`_register_stop`).
//! This runner is the parity copy, so it calls none of them; nor the live-run set, the steer
//! binding, the live writer and `record_external_edits`, which belong to the panel's turn
//! code. Linux/macOS PATH lookup for the CLI is the adapter's.

pub mod checkpoint;
pub mod prep;
pub mod usage;

use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use serde_json::{json, Map, Value};
use tokio::sync::watch;

use self::checkpoint::{Checkpoint, Final, Modes};
use super::agents::normalize_mode;
use super::file_changes::TurnFileChanges;
use super::session_refresh;
use super::shared::{launch_with_ready_tools, LaunchResult, ToolServer};
use super::stall::{Limits, Push, StallNotice};
use crate::api::Api;
use crate::store::pyjson::{pystr, truthy};

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

pub const STRICT_ERROR: &str = "AI_FILE_PROTECTION: Strict protection blocks external coding agents because they have direct filesystem access. To use this agent, use Turn off Strict protection below, or open Settings > General > Permissions and rules > AI ignore list and turn off Strict protection (saved immediately). External agents can bypass file rules with this off. To keep Strict protection, use an embedded Ducky model.";
const SALVAGE_CHARS: usize = 8000;

/// What the adapter's `launch` is called with.
#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct Launch {
    pub prompt: String,
    pub system_prompt: String,
    pub cwd: String,
    pub conv_id: String,
    pub model: String,
    pub mcp_config_path: String,
    pub extra_args: String,
    pub cli_path: String,
    pub env: Map<String, Value>,
    pub session_id: String,
    pub run_id: String,
    pub timeout_s: f64,
    pub image_paths: Vec<String>,
    /// Only for a mode-aware adapter.
    pub mode: Option<String>,
}

/// A launch that threw: its class (as Python names it) and message.
#[derive(Clone, Debug)]
pub struct LaunchError {
    pub class: String,
    pub message: String,
}

/// A plugin's coding agent.
pub trait Adapter: Send + Sync {
    fn label(&self) -> String;
    /// `capabilities.resume`: it resumes an upstream session.
    fn resume(&self) -> bool;
    /// `capabilities.supported_modes`.
    fn supported_modes(&self) -> Vec<String>;
    /// Its `launch` takes a `mode` keyword.
    fn mode_aware(&self) -> bool;
    /// `detect`: (available, status).
    fn detect(&self) -> BoxFuture<'_, (bool, String)>;
    fn launch(&self, launch: Launch, push: Push, cancel: watch::Receiver<bool>) -> BoxFuture<'_, Result<LaunchResult, LaunchError>>;
}

/// What the rest of Ducky works out for the turn.
#[derive(Clone, Default)]
pub struct Setup {
    pub project_root: String,
    /// `coding_agent_cfg`: `enabled`, `cli_path`, `default_args`.
    pub cfg: Value,
    /// AI file protection is Strict.
    pub strict: bool,
    pub app_version: String,
    pub system_prompt: String,
    pub skill_hint: String,
    pub memory_line: String,
    /// The run's MCP servers (`uefn` first) and the agent host's env for it.
    pub servers: Map<String, Value>,
    pub host_env: Map<String, Value>,
    /// The run's identity (`RunContext`), as env.
    pub identity: Map<String, Value>,
    /// The account env (`coding_agent_account_env`).
    pub account_env: Map<String, Value>,
    /// The chat sits in a group (`session_refresh._team_chat`), and that group's plan nodes.
    pub team: bool,
    pub plan_nodes: Option<Value>,
    pub data_dir: PathBuf,
    pub home: PathBuf,
    /// The chat's own folder, where its pictures are.
    pub chat_dir: PathBuf,
    /// The roots whose Changes runs the turn opens.
    pub ledger_roots: Vec<String>,
}

/// The turn's ask.
#[derive(Clone, Default)]
pub struct Request {
    pub agent_id: String,
    pub text: String,
    pub model: String,
    pub run_id: String,
    pub timeout_s: f64,
    pub mode: Value,
}

/// What the turn answers, and its final row when it got that far.
pub struct Turn {
    pub answer: Value,
    pub message: Option<Value>,
}

fn s(value: &Value) -> String {
    if truthy(value) { pystr(value) } else { String::new() }
}

/// `run_coding_agent_message`: the mode checked, Strict protection, the stall notice in
/// front of every push, then the turn.
pub async fn run_coding_agent_message(api: &Arc<Api>, conv: &mut Value, req: &Request, adapter: Option<&dyn Adapter>, setup: &Setup, server: &impl ToolServer, push: Push, cancel: Arc<watch::Sender<bool>>) -> Turn {
    let conv_id = s(&conv["id"]);
    let rid = if req.run_id.is_empty() { crate::api::uuid4() } else { req.run_id.clone() };
    let mode = match normalize_mode(&req.mode) {
        Ok(mode) => mode,
        Err(error) => {
            let meta = json!({"requested_mode": pystr(&req.mode), "effective_mode": "", "run_id": rid});
            let event = |mut ev: Value| {
                for (k, v) in meta.as_object().into_iter().flatten() {
                    ev[k] = v.clone();
                }
                ev
            };
            push(event(json!({"type": "error", "text": error, "conv_id": conv_id})));
            push(event(json!({"type": "agent_stopped", "reason": "error", "detail": error, "conv_id": conv_id})));
            return Turn { answer: event(json!({"ok": false, "error": error})), message: None };
        }
    };
    let outer: Push = {
        let (push, mode) = (push.clone(), mode.clone());
        Arc::new(move |mut ev: Value| {
            if ev.get("effective_mode").is_none() {
                ev["effective_mode"] = json!("");
            }
            ev["requested_mode"] = json!(mode);
            push(ev);
        })
    };
    if setup.strict {
        outer(json!({"type": "error", "text": STRICT_ERROR, "conv_id": conv_id, "run_id": rid}));
        outer(json!({"type": "agent_stopped", "reason": "error", "detail": STRICT_ERROR, "conv_id": conv_id, "run_id": rid}));
        return Turn { answer: json!({"ok": false, "error": STRICT_ERROR, "run_id": rid, "requested_mode": mode, "effective_mode": ""}), message: None };
    }
    // Setup once hung with no event at all: the notice names the step and stops a stuck one.
    let stalled: Arc<OnceLock<Push>> = Arc::new(OnceLock::new());
    let limits = Limits { label: adapter.map(|a| a.label()).unwrap_or_else(|| Limits::default().label), ..Limits::default() };
    let on_stuck = {
        let (stalled, conv_id, rid, cancel, after) = (stalled.clone(), conv_id.clone(), rid.clone(), cancel.clone(), limits.stuck_after_s as i64);
        Arc::new(move |step: &str| {
            let detail = format!("Ducky stopped this turn: it was stuck on \"{step}\" for {after}s before the agent started. Send your message again.");
            if let Some(push) = stalled.get() {
                push(json!({"type": "error", "text": detail, "conv_id": conv_id, "run_id": rid}));
                push(json!({"type": "agent_stopped", "reason": "error", "detail": detail, "conv_id": conv_id, "run_id": rid}));
            }
            cancel.send_replace(true);
        })
    };
    let stall = StallNotice::new(&conv_id, &rid, limits, None, None, Some(on_stuck));
    stall.set_step("getting ready", true);
    let push = stall.wrap(outer);
    let _ = stalled.set(push.clone());
    stall.start();
    let mut turn = run_turn(api, conv, req, &rid, &mode, adapter, setup, server, push, cancel, &stall).await;
    stall.stop();
    if turn.answer.get("effective_mode").is_none() {
        turn.answer["effective_mode"] = json!("");
    }
    turn.answer["requested_mode"] = json!(mode);
    turn
}

/// `coding_mode_launch_kwargs`: `Some(mode)` for a mode-aware launch.
fn mode_kwargs(adapter: &dyn Adapter, mode: &str) -> Result<Option<String>, String> {
    let label = adapter.label();
    if !adapter.supported_modes().iter().any(|m| m == mode) {
        return Err(format!("{label} does not support {mode} mode; run was not started"));
    }
    if adapter.mode_aware() {
        return Ok(Some(mode.to_string()));
    }
    if mode != "agent" {
        return Err(format!("{label} has no mode-aware launch interface; run was not started"));
    }
    Ok(None)
}

/// `_run_coding_agent_message`.
#[allow(clippy::too_many_arguments)]
async fn run_turn(
    api: &Arc<Api>,
    conv: &mut Value,
    req: &Request,
    rid: &str,
    mode: &str,
    adapter: Option<&dyn Adapter>,
    setup: &Setup,
    server: &impl ToolServer,
    push: Push,
    cancel: Arc<watch::Sender<bool>>,
    stall: &Arc<StallNotice>,
) -> Turn {
    let done = |answer: Value| Turn { answer, message: None };
    let turn_started = crate::store::now(); // pictures made for this chat from now on show in the reply
    let conv_id = s(&conv["id"]);
    let agent_id = req.agent_id.clone();
    if agent_id == "ducky" || agent_id.is_empty() {
        return done(json!({"ok": false, "error": "not an external coding agent"}));
    }
    let Some(adapter) = adapter else { return done(json!({"ok": false, "error": format!("unknown coding agent: {agent_id}")})) };
    let label = adapter.label();
    let launch_mode = match mode_kwargs(adapter, mode) {
        Ok(m) => m,
        Err(error) => {
            push(json!({"type": "error", "text": error, "conv_id": conv_id, "run_id": rid}));
            push(json!({"type": "agent_stopped", "reason": "error", "detail": error, "conv_id": conv_id, "run_id": rid}));
            return done(json!({"ok": false, "error": error, "run_id": rid}));
        }
    };
    if setup.cfg.get("enabled").is_some_and(|on| !truthy(on)) {
        let error = format!("{label} is disabled in Settings → LLMs");
        push(json!({"type": "error", "text": error, "conv_id": conv_id, "run_id": rid}));
        push(json!({"type": "agent_stopped", "reason": "error", "detail": error, "conv_id": conv_id, "run_id": rid}));
        return done(json!({"ok": false, "error": "disabled"}));
    }
    stall.set_step(&format!("finding {label}"), true);
    let (available, status) = adapter.detect().await;
    if !available {
        push(json!({"type": "error", "text": status, "conv_id": conv_id, "run_id": rid}));
        push(json!({"type": "agent_stopped", "reason": "error", "detail": status, "conv_id": conv_id, "run_id": rid}));
        return done(json!({"ok": false, "error": status}));
    }

    let root = setup.project_root.trim().to_string();
    let effective = Arc::new(Mutex::new(String::new()));
    let push: Push = {
        let (push, mode, effective) = (push.clone(), mode.to_string(), effective.clone());
        Arc::new(move |mut ev: Value| {
            ev["requested_mode"] = json!(mode);
            ev["effective_mode"] = json!(*effective.lock().unwrap_or_else(PoisonError::into_inner));
            push(ev);
        })
    };
    let ckpt = Checkpoint::new(api.clone(), &conv_id, rid, &agent_id, Modes { requested: mode.into(), effective: String::new() });
    let push: Push = {
        let (push, ckpt) = (push.clone(), ckpt.clone());
        Arc::new(move |ev: Value| {
            ckpt.ingest(&ev);
            push(ev);
        })
    };
    let cwd = if root.is_empty() { ".".to_string() } else { root.clone() };
    let mut cli_path = s(&setup.cfg["cli_path"]);
    let mut prompt = req.text.clone();

    stall.set_step("loading the chat session", true);
    // A team chat whose session re-read millions of tokens per turn starts this one fresh.
    let mut fresh = String::new();
    if adapter.resume() {
        fresh = session_refresh::fresh_session_handoff(conv, setup.team, setup.plan_nodes.as_ref());
        if !fresh.is_empty() {
            session_refresh::start_fresh(conv);
            push(json!({"type": "status", "text": "Starting a fresh session: the last one got too big.", "conv_id": conv_id, "run_id": rid}));
        }
    }
    let session_id = if adapter.resume() {
        let (mut doc, agent, root, home) = (conv.clone(), agent_id.clone(), root.clone(), setup.home.clone());
        let (session, doc) = tokio::task::spawn_blocking(move || (prep::drop_dead_claude_session(&mut doc, &agent, &root, &home), doc)).await.unwrap_or_default();
        if doc.is_object() {
            *conv = doc;
        }
        session
    } else {
        String::new()
    };
    let image_paths = {
        let (doc, dir) = (conv.clone(), setup.chat_dir.clone());
        tokio::task::spawn_blocking(move || prep::collect_image_paths(&doc, &dir)).await.unwrap_or_default()
    };
    // Restart from here dropped the session: the new one starts from the kept messages.
    if !adapter.resume() || (session_id.is_empty() && session_refresh::take_rewound(api, &conv_id).await) {
        prompt = prep::build_history_prefix(conv, prep::HISTORY_PREFIX_MAX_CHARS) + &prompt;
    }
    stall.set_step("building the system prompt", true);
    let system_prompt = setup.system_prompt.clone();
    prompt = prep::inject_bootstrap_if_stale(conv, &prompt, &system_prompt, &setup.app_version, &session_id, &agent_id);
    if !fresh.is_empty() {
        prompt = fresh + &prompt;
    }
    if !setup.skill_hint.is_empty() {
        prompt = format!("[{}]\n\n{prompt}", setup.skill_hint);
    }
    if !setup.memory_line.is_empty() {
        prompt = format!("[{}]\n\n{prompt}", setup.memory_line);
    }
    prompt = prep::permission_note(&conv_id).await.to_string() + &crate::terminals::manager::MANAGER.running_note(&conv_id).await + &prompt;

    let file_changes = match api.repos.store().await {
        Ok(store) => {
            let ledger = crate::files::journal::Ledger::new(store.clone(), tokio::runtime::Handle::current());
            let ctx = crate::files::writer::Ctx { run_id: rid.into(), coding_agent: agent_id.clone(), ..crate::files::writer::Ctx::agent(&conv_id) };
            let model = if req.model.is_empty() { s(&conv["model"]) } else { req.model.clone() };
            let writer = json!({"source": "agent", "run_id": rid, "conv_id": conv_id, "profile_id": s(&conv["profile_id"]), "ducky_name": s(&conv["ducky_name"]), "model": model, "group_id": "", "coding_agent": agent_id});
            let (cwd, roots, writer) = (cwd.clone(), setup.ledger_roots.clone(), writer.as_object().cloned().unwrap_or_default());
            tokio::task::spawn_blocking(move || TurnFileChanges::new(&cwd, ctx, writer, ledger, &roots)).await.ok().map(|t| Arc::new(Mutex::new(t)))
        }
        Err(_) => None,
    };
    let push = match &file_changes {
        Some(changes) => TurnFileChanges::wrap(changes.clone(), push),
        None => push,
    };

    let mcp_payload = super::mcp::config(setup.servers.clone(), &conv_id, Some(&setup.identity), Map::new(), &setup.host_env);
    let mcp_path = super::mcp::write_config(&setup.data_dir, &conv_id, &mcp_payload, !setup.host_env.is_empty()).await.ok();
    let prompt_path = super::mcp::write_prompt(&setup.data_dir, &conv_id, &prompt).await.ok();
    let mut extra = Map::new();
    let effort = crate::agent::turn::extras::normalize_thinking_effort(&s(&conv["thinking_effort"]));
    extra.insert("DUCKY_THINKING_EFFORT".into(), json!(effort));
    extra.insert("DUCKY_REQUESTED_MODE".into(), json!(mode));
    if agent_id == "claude_code" {
        extra.extend(session_refresh::team_cache_env(setup.team).into_iter().map(|(k, v)| (k, json!(v))));
    }
    extra.extend(setup.account_env.clone());
    let mut env = super::mcp::launch_env(prompt_path.as_deref().unwrap_or(std::path::Path::new("")), &conv_id, &root, Some(&setup.identity), &extra);
    if crate::mcp::login_path::IS_POSIX {
        // Python's linux_cli: a desktop-launched app finds claude/codex/gemini on the login PATH (nvm, ~/.local/bin, Homebrew).
        let path = crate::mcp::login_path::login_path(env.get("PATH").and_then(Value::as_str), None);
        if cli_path.is_empty() {
            let name = match agent_id.as_str() { "claude_code" | "claude" => "claude", "gemini_cli" => "gemini", other => other };
            cli_path = crate::mcp::login_path::which(name, Some(&path));
        }
        env.insert("PATH".into(), json!(path));
    }
    // The CLI is next: from here a quiet stream is the model or a tool, never a stuck setup.
    stall.set_step("", true);

    let model = if req.model.trim().is_empty() { s(&conv["model"]) } else { req.model.clone() };
    let launch_model = prep::launch_model(&model);
    if launch_model.is_empty() {
        let err = format!("No model selected for {agent_id}. Pick one on this chat or Ducky profile.");
        push(json!({"type": "error", "text": err, "conv_id": conv_id, "run_id": rid}));
        push(json!({"type": "agent_stopped", "reason": "error", "detail": err, "conv_id": conv_id, "run_id": rid}));
        finish(&ckpt, &file_changes, false, &conv_id, &[&mcp_path, &prompt_path]).await;
        return done(json!({"ok": false, "error": err, "run_id": rid}));
    }
    ckpt.seed();
    let launch = Launch {
        prompt: prompt.clone(),
        system_prompt: system_prompt.clone(),
        cwd: cwd.clone(),
        conv_id: conv_id.clone(),
        model: launch_model,
        mcp_config_path: mcp_path.as_ref().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default(),
        extra_args: s(&setup.cfg["default_args"]),
        cli_path,
        env,
        session_id: session_id.clone(),
        run_id: rid.into(),
        timeout_s: req.timeout_s,
        image_paths,
        mode: launch_mode,
    };
    let failed: Mutex<Option<LaunchError>> = Mutex::new(None);
    let (failed_ref, launch_push, launch_cancel) = (&failed, push.clone(), cancel.subscribe());
    let launched = launch_with_ready_tools(server, &session_id, Some(cancel.subscribe()), move || async move {
        match adapter.launch(launch, launch_push, launch_cancel).await {
            Ok(result) => result,
            Err(error) => {
                *failed_ref.lock().unwrap_or_else(PoisonError::into_inner) = Some(error);
                LaunchResult::default()
            }
        }
    })
    .await;
    let failure = failed.into_inner().unwrap_or_else(PoisonError::into_inner);
    let mut result = None;
    if failure.is_none() {
        let mut launched = launched;
        if let Some(changes) = &file_changes {
            changes.lock().unwrap_or_else(PoisonError::into_inner).enrich_blocks(&mut launched.blocks);
        }
        prep::merge_steered_blocks(&mut launched.blocks, &ckpt.blocks());
        launched.requested_mode = mode.into();
        // Compatibility inference only, not proof of enforced permissions.
        if mode == "agent" && launched.ok && launched.effective_mode.is_empty() {
            launched.effective_mode = "agent".into();
        }
        let eff = launched.effective_mode.clone();
        if eff != mode && (launched.ok || !eff.is_empty()) {
            launched.ok = false;
            launched.status = "error".into();
            launched.error = format!("{label} did not confirm requested {mode} mode (effective mode: {})", if eff.is_empty() { "unknown" } else { &eff });
        }
        *effective.lock().unwrap_or_else(PoisonError::into_inner) = eff;
        result = Some(launched);
    }
    if let Some(error) = failure {
        ckpt.flush(&error.message, true);
        if let Some(ev) = usage::record_coding_agent_usage(api, conv, &agent_id, &req.model, &Value::Null).await {
            push(ev);
        }
        push(json!({"type": "error", "text": error.message, "conv_id": conv_id, "run_id": rid}));
        push(json!({"type": "agent_stopped", "reason": "error", "detail": error.message, "error_class": error.class, "conv_id": conv_id, "run_id": rid}));
        finish(&ckpt, &file_changes, false, &conv_id, &[&mcp_path, &prompt_path]).await;
        return done(json!({"ok": false, "error": error.message, "run_id": rid}));
    }
    let result = result.unwrap_or_default();
    finish(&ckpt, &file_changes, result.ok, &conv_id, &[&mcp_path, &prompt_path]).await;

    // Whatever session id the plugin returned is kept; how it resumes is the plugin's.
    if adapter.resume() {
        let new_sid = result.upstream_session_id.trim().to_string();
        // A run stopped or timed out before it reported a session has none to give: the one
        // this turn started on is still there for the next turn. An error clears it as before
        // (a stale resume id must go).
        let kept = new_sid.is_empty() && matches!(result.status.as_str(), "cancelled" | "timeout");
        if new_sid != session_id && !kept {
            prep::store_session_id(conv, &agent_id, &new_sid);
        }
    }
    let booked = json!({"usage": result.usage, "upstream_session_id": result.upstream_session_id});
    if let Some(ev) = usage::record_coding_agent_usage(api, conv, &agent_id, &req.model, &booked).await {
        push(ev);
    }
    let mut reply = result.reply_text.trim().to_string();
    if reply.is_empty() && result.blocks.is_empty() && !result.output_tail.is_empty() {
        // Raw-tail salvage only when the turn produced nothing structured.
        let tail: Vec<char> = result.output_tail.trim().chars().collect();
        reply = tail[tail.len().saturating_sub(SALVAGE_CHARS)..].iter().collect();
    }
    let effective_mode = effective.lock().unwrap_or_else(PoisonError::into_inner).clone();
    let f = Final {
        conv_id: conv_id.clone(),
        agent_id: agent_id.clone(),
        run_id: rid.into(),
        reply,
        ok: result.ok,
        error: result.error.clone(),
        terminal_session_id: result.terminal_session_id.clone(),
        status: if result.status.is_empty() { (if result.ok { "done" } else { "error" }).into() } else { result.status.clone() },
        streamed: result.streamed,
        blocks: result.blocks.clone(),
        modes: Modes { requested: mode.into(), effective: effective_mode },
    };
    if !result.terminal_session_id.is_empty() {
        conv["terminal_session_id"] = json!(result.terminal_session_id);
    }
    let ended = checkpoint::emit_assistant(api, &f, turn_started, &*push).await;
    Turn { answer: ended.answer, message: Some(ended.message) }
}

/// The turn's `finally`: no polite stop left, the checkpoint closed, the Changes runs ended
/// and the run's config and prompt files gone.
async fn finish(ckpt: &Arc<Checkpoint>, file_changes: &Option<Arc<Mutex<TurnFileChanges>>>, ok: bool, conv_id: &str, files: &[&Option<PathBuf>]) {
    super::exec::set_stop_requester(conv_id, None);
    ckpt.close().await;
    if let Some(changes) = file_changes.clone() {
        let status = if ok { "done" } else { "error" };
        let _ = tokio::task::spawn_blocking(move || changes.lock().unwrap_or_else(PoisonError::into_inner).close(status)).await;
    }
    for path in files.iter().copied().flatten() {
        let _ = tokio::fs::remove_file(path).await;
    }
}

/// The parity tests' adapter: it pushes `events`, then answers `result` or throws `raise`.
pub struct ScriptAdapter {
    pub script: Value,
    pub seen: Mutex<Option<Launch>>,
}

impl Adapter for ScriptAdapter {
    fn label(&self) -> String {
        s(&self.script["label"])
    }
    fn resume(&self) -> bool {
        self.script["resume"] == true
    }
    fn supported_modes(&self) -> Vec<String> {
        self.script["modes"].as_array().map(|m| m.iter().map(pystr).collect()).unwrap_or_else(|| vec!["agent".into()])
    }
    fn mode_aware(&self) -> bool {
        self.script["mode_aware"] == true
    }
    fn detect(&self) -> BoxFuture<'_, (bool, String)> {
        Box::pin(async move { (self.script["available"] != false, s(&self.script["status"])) })
    }
    fn launch(&self, launch: Launch, push: Push, _cancel: watch::Receiver<bool>) -> BoxFuture<'_, Result<LaunchResult, LaunchError>> {
        Box::pin(async move {
            *self.seen.lock().unwrap_or_else(PoisonError::into_inner) = Some(launch);
            for ev in self.script["events"].as_array().into_iter().flatten() {
                push(ev.clone());
            }
            if truthy(&self.script["raise"]) {
                return Err(LaunchError { class: "RuntimeError".into(), message: s(&self.script["raise"]) });
            }
            let r = &self.script["result"];
            let text = |k: &str| s(&r[k]);
            Ok(LaunchResult {
                ok: r["ok"] == true,
                terminal_session_id: text("terminal_session_id"),
                upstream_session_id: text("upstream_session_id"),
                output_tail: text("output_tail"),
                reply_text: text("reply_text"),
                error: text("error"),
                status: text("status"),
                streamed: r["streamed"] == true,
                usage: r["usage"].as_object().cloned().unwrap_or_default(),
                blocks: r["blocks"].as_array().cloned().unwrap_or_default(),
                requested_mode: String::new(),
                effective_mode: text("effective_mode"),
            })
        })
    }
}

/// The parity probe: `{conv, request: {agent, text, model, run_id, mode}, setup: {…}, script}`
/// → `{answer, message, pushes, conv, launch}`; no adapter when `script` is null.
pub async fn probe(api: &Arc<Api>, body: &Value) -> Value {
    let text = |v: &Value, k: &str| s(&v[k]);
    let object = |v: &Value| v.as_object().cloned().unwrap_or_default();
    let b = &body["setup"];
    let setup = Setup {
        project_root: text(b, "project_root"),
        cfg: b["cfg"].clone(),
        strict: b["strict"] == true,
        app_version: text(b, "app_version"),
        system_prompt: text(b, "system_prompt"),
        skill_hint: text(b, "skill_hint"),
        memory_line: text(b, "memory_line"),
        servers: object(&b["servers"]),
        host_env: Map::new(),
        identity: object(&b["identity"]),
        account_env: Map::new(),
        team: false,
        plan_nodes: None,
        data_dir: PathBuf::from(text(b, "data_dir")),
        home: PathBuf::from(text(b, "home")),
        chat_dir: PathBuf::from(text(b, "chat_dir")),
        ledger_roots: Vec::new(),
    };
    let r = &body["request"];
    let req = Request { agent_id: text(r, "agent"), text: text(r, "text"), model: text(r, "model"), run_id: text(r, "run_id"), timeout_s: 0.0, mode: r["mode"].clone() };
    let adapter = (!body["script"].is_null()).then(|| ScriptAdapter { script: body["script"].clone(), seen: Mutex::new(None) });
    let pushes = Arc::new(Mutex::new(Vec::new()));
    let push: Push = {
        let pushes = pushes.clone();
        Arc::new(move |ev| pushes.lock().unwrap_or_else(PoisonError::into_inner).push(ev))
    };
    let server = super::shared::FakeServer { enabled: false, start: "ok".into(), answers_at: None, began: tokio::time::Instant::now(), cancel_on_probe: None };
    let mut conv = body["conv"].clone();
    let (cancel, _) = watch::channel(false);
    let turn = run_coding_agent_message(api, &mut conv, &req, adapter.as_ref().map(|a| a as &dyn Adapter), &setup, &server, push, Arc::new(cancel)).await;
    let launch = adapter.and_then(|a| a.seen.into_inner().unwrap_or_else(PoisonError::into_inner));
    let pushes = pushes.lock().unwrap_or_else(PoisonError::into_inner).clone();
    json!({"ok": true, "answer": turn.answer, "message": turn.message, "pushes": pushes, "conv": conv, "launch": launch})
}

#[cfg(test)]
mod early_return_tests {
    use super::*;

    #[tokio::test]
    async fn every_early_return_says_the_agent_stopped() {
        let dir = std::env::temp_dir().join(format!("ducky-cli-early-{}", crate::api::uuid4()));
        let api = Api::new(Arc::new(crate::store::http::Repos::new(dir.clone())), std::collections::HashMap::new());
        let request = json!({"agent": "claude_code", "text": "hi", "run_id": "r1"});
        for (cfg, script) in [(json!({"enabled": false}), json!({"label": "Claude Code"})), (json!({}), json!({"label": "Claude Code", "available": false, "status": "not found"}))] {
            let body = json!({"conv": {"id": "c1"}, "request": request, "setup": {"cfg": cfg}, "script": script});
            let out = probe(&api, &body).await;
            let kinds: Vec<&str> = out["pushes"].as_array().unwrap().iter().filter_map(|p| p["type"].as_str()).collect();
            assert_eq!(kinds, ["error", "agent_stopped"], "{out}");
            assert_eq!(out["pushes"][1]["run_id"], "r1");
        }
        let _ = std::fs::remove_dir_all(dir);
    }
}
