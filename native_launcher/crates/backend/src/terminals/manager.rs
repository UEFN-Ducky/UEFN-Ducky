//! Every terminal and every command card (`frontend/ui_web/terminal/manager.py`): open,
//! reuse, list, read, close, the Allow/Deny card for an agent's command and its run.
//!
//! One manager per backend, as Python's `get_terminal_manager()`. Locks are std mutexes
//! held for a lookup only, never across an await.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};
use std::time::Duration;

use serde_json::{json, Map, Value};
use tokio::sync::watch;

use super::session::{hex_id, now, Session};
use super::{approval, commit_guard, path_env, run_durations, shells};
use crate::api::Api;
use crate::panel_misc::ws::Bridge;

/// Terminals one chat may keep open.
const MAX_CHAT_SHELLS: usize = 6;
/// An agent's terminal quiet this long with nothing running closes.
/// ponytail: Python closes at 60 s once its chat stops; whether a chat runs is Python's
/// to say, so here only its stale limit applies.
const AGENT_STALE_CLOSE_S: f64 = 600.0;
/// A chat's terminal whose command printed this recently stays when its team is closed.
const AGENT_IDLE_CLOSE_S: f64 = 60.0;
const REAP_EVERY: Duration = Duration::from_secs(5);

/// `terminal_approval.remember`: the card's answer kept on the chat; what was saved.
async fn remember_choice(conv: &str, command: &str, scope: &str) -> &'static str {
    use crate::tools::panel::permission::{remember, set_allow_everything, Kv};
    let rule = approval::rule_for(command);
    if conv.is_empty() || !(scope == "all" || (scope == "always" && !rule.is_empty())) {
        return "once";
    }
    let (kv, conv, all) = (Kv::open().await, conv.to_string(), scope == "all");
    let saved = tokio::task::spawn_blocking(move || {
        if all {
            set_allow_everything(&kv, &conv, true);
            "all"
        } else {
            remember(&kv, &conv, &rule);
            "always"
        }
    });
    saved.await.unwrap_or("once")
}

/// An approve or a reject: (approved, why not).
type Decision = Option<(bool, String)>;

pub struct Pending {
    pub request_id: String,
    pub session_id: String,
    pub command: String,
    pub source: String,
    pub conv_id: String,
    pub background: bool,
    pub created_at: f64,
    /// The agent that asked runs it itself and waits for the exit code.
    pub runner_waits: bool,
    pub timeout_s: f64,
    /// An Allow card was shown for it.
    pub asked: bool,
    pub rule_label: String,
    pub shell: String,
    pub cwd: String,
    decided: watch::Sender<Decision>,
}

impl Pending {
    fn card(&self, source: &str) -> Value {
        json!({
            "request_id": self.request_id, "session_id": self.session_id, "command": self.command, "shell": self.shell,
            "cwd": self.cwd, "conv_id": self.conv_id, "source": source, "rule_label": self.rule_label,
            "created_at": self.created_at, "lead_conv_id": "", "asked_by": "",
        })
    }
}

struct Entry {
    session: Arc<Session>,
    /// The chat whose agent opened it; '' for the person's own.
    chat: String,
    reuse_key: Option<(String, String, String)>,
    /// A workflow run holds it: closed like an agent's once let go.
    run_owned: bool,
    /// Its tab's WebSocket; dropped (and so stopped) with the entry.
    bridge: Option<Arc<Bridge>>,
}

#[derive(Default)]
pub struct Manager {
    sessions: Mutex<Vec<Entry>>,
    pending: Mutex<Vec<Arc<Pending>>>,
    held: Mutex<HashSet<String>>,
    reaping: Mutex<bool>,
    /// The terminals each window shows (`set_visible_terminals`), by window id.
    visible: Mutex<HashMap<String, HashSet<String>>>,
}

/// `_is_shown`: until a window reports what it shows, every terminal is shown.
fn is_shown(visible: &HashMap<String, HashSet<String>>, session_id: &str) -> bool {
    visible.is_empty() || visible.values().any(|shown| shown.contains(session_id))
}

/// The session's tab bridge (`TerminalBridge`), listening, its URL on the session.
/// None when no loopback port could be had: the tab then gets no live output.
async fn bridged(session: &Arc<Session>, shown: bool) -> Option<Arc<Bridge>> {
    let bridge = Bridge::start(Arc::clone(session), shown).await.ok()?;
    session.set_ws_url(bridge.ws_url());
    Some(Arc::new(bridge))
}

fn locked<T>(lock: &Mutex<T>) -> MutexGuard<'_, T> {
    lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub static MANAGER: LazyLock<Manager> = LazyLock::new(Manager::default);

fn publish(api: &Api, event: Value) {
    api.publish(vec![event]);
}

/// Whether a command the person typed runs: a process under the shell that is not its
/// console host. Blocking (a process table): call inside `spawn_blocking`.
fn running_under(procs: &crate::proc::Table, pid: u32) -> bool {
    crate::proc::tree(procs, i64::from(pid))
        .into_iter()
        .skip(1)
        .any(|kid| procs.get(&kid).is_some_and(|proc| !["conhost.exe", "openconsole.exe"].contains(&proc.name.to_lowercase().as_str())))
}

async fn table() -> crate::proc::Table {
    tokio::task::spawn_blocking(crate::proc::table).await.unwrap_or_default()
}

/// Whether `close_chat_terminals` closes a terminal (Python's rule): one waiting on an Allow
/// card stays; `force` closes the rest; otherwise one whose background command still runs
/// stays (`background`, `Session::background_alive`; `None`, it could not be told, stays
/// too), and so does one running a command that printed in the last minute.
pub fn closes_for_team(asked: bool, force: bool, background: Option<bool>, children: bool, busy: bool, quiet: f64) -> bool {
    if asked {
        return false;
    }
    force || (background == Some(false) && !(quiet < AGENT_IDLE_CLOSE_S && (busy || children)))
}

impl Manager {
    pub fn get(&self, session_id: &str) -> Option<Arc<Session>> {
        locked(&self.sessions).iter().find(|entry| entry.session.id == session_id).map(|entry| Arc::clone(&entry.session))
    }

    pub fn list(&self) -> Vec<Value> {
        locked(&self.sessions).iter().filter(|entry| !entry.session.hidden).map(|entry| entry.session.to_dict()).collect()
    }

    fn asked_sessions(&self) -> HashSet<String> {
        locked(&self.pending).iter().map(|pending| pending.session_id.clone()).collect()
    }

    fn emit_open(api: &Api, session: &Session, conv_id: &str, activate: bool) {
        publish(api, json!({
            "type": "terminal_open", "session_id": session.id, "shell": session.shell, "title": session.title, "cwd": session.cwd,
            "ws_url": session.ws_url(), "conv_id": conv_id, "owner": session.owner, "activate": activate,
        }));
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn spawn(
        &'static self,
        api: &Arc<Api>,
        shell: &str,
        cwd: &str,
        title: &str,
        push_open: bool,
        conv_id: &str,
        reuse_idle: bool,
        activate: bool,
        from_agent: bool,
        env: &[(String, String)],
    ) -> Value {
        let agent = !conv_id.is_empty() || from_agent;
        let (asked, cwd_given) = (shell.to_string(), cwd.trim().to_string());
        let picked = tokio::task::spawn_blocking(move || {
            let label = shells::shell_label(&asked);
            let picked = if agent { shells::agent_shell(&asked) } else { label.clone() };
            let workdir = if cwd_given.is_empty() { ".".to_string() } else { cwd_given };
            let workdir = if Path::new(&workdir).is_dir() {
                workdir
            } else {
                std::env::current_dir().map(|dir| dir.to_string_lossy().into_owned()).unwrap_or_else(|_| ".".into())
            };
            (picked.clone(), picked != label, workdir)
        })
        .await;
        let Ok((mut shell_norm, mut fallback, workdir)) = picked else { return json!({"ok": false, "error": "could not pick a shell"}) };
        let reuse_key = (!conv_id.is_empty()).then(|| (conv_id.to_string(), shell_norm.clone(), workdir.clone()));
        if reuse_idle {
            if let Some(idle) = self.idle(reuse_key.as_ref()).await {
                if push_open {
                    Self::emit_open(api, &idle, conv_id, activate);
                }
                return self.opened(&idle, false, json!({"reused": true}));
            }
        }
        let closed = if conv_id.is_empty() { Vec::new() } else { self.make_room(api, conv_id).await };
        // Today's PATH (a program installed after Ducky started is found), the caller's env on top.
        let start = |label: String| {
            let extra = env.to_vec();
            async move {
                let started = tokio::task::spawn_blocking(move || {
                    let argv = shells::resolve_shell(&label, agent)?;
                    let mut env = path_env::env_with_fresh_path(None);
                    env.extend(extra);
                    Ok::<_, String>((argv, env))
                });
                started.await.map_err(|error| error.to_string())?
            }
        };
        let session = match start(shell_norm.clone()).await.and_then(|(argv, env)| Session::spawn(&argv, &shell_norm, &workdir, title, agent, false, &env)) {
            Ok(session) => session,
            Err(first) if shell_norm == "bash" => {
                shell_norm = "powershell".into();
                fallback = true;
                match start(shell_norm.clone()).await.and_then(|(argv, env)| Session::spawn(&argv, &shell_norm, &workdir, title, agent, false, &env)) {
                    Ok(session) => session,
                    Err(second) => return json!({"ok": false, "error": second, "hint": format!("bash failed ({first}); powershell also failed")}),
                }
            }
            Err(error) => return json!({"ok": false, "error": error}),
        };
        let shown = is_shown(&locked(&self.visible), &session.id);
        let bridge = bridged(&session, shown).await;
        locked(&self.sessions).push(Entry { session: Arc::clone(&session), chat: conv_id.to_string(), reuse_key, run_owned: from_agent && conv_id.is_empty(), bridge });
        let extra = if closed.is_empty() { json!({}) } else { json!({"closed": closed}) };
        if push_open {
            Self::emit_open(api, &session, conv_id, activate);
        }
        if agent {
            self.ensure_reaper(api);
        }
        self.opened(&session, fallback, extra)
    }

    fn opened(&self, session: &Session, fallback: bool, extra: Value) -> Value {
        let mut out = Map::from_iter([("ok".to_string(), json!(true))]);
        if let Value::Object(fields) = session.to_dict() {
            out.extend(fields);
        }
        out.insert("tab_id".into(), json!(format!("terminal:{}", session.id)));
        out.insert("shell_fallback".into(), json!(fallback));
        if let Value::Object(fields) = extra {
            out.extend(fields);
        }
        Value::Object(out)
    }

    /// This chat's idle live terminal with the same shell and folder.
    async fn idle(&self, key: Option<&(String, String, String)>) -> Option<Arc<Session>> {
        let key = key?;
        let candidates: Vec<Arc<Session>> = locked(&self.sessions).iter().filter(|entry| entry.reuse_key.as_ref() == Some(key)).map(|entry| Arc::clone(&entry.session)).collect();
        let procs = table().await;
        candidates.into_iter().find(|session| session.is_alive() && !session.is_busy() && !running_under(&procs, session.pid))
    }

    /// Close the chat's oldest idle terminals so a new one keeps it within the cap.
    async fn make_room(&self, api: &Api, conv_id: &str) -> Vec<String> {
        let mine: Vec<Arc<Session>> = locked(&self.sessions).iter().filter(|entry| entry.chat == conv_id).map(|entry| Arc::clone(&entry.session)).collect();
        let excess = (mine.len() + 1).saturating_sub(MAX_CHAT_SHELLS);
        if excess == 0 {
            return Vec::new();
        }
        let (asked, procs) = (self.asked_sessions(), table().await);
        let mut idle: Vec<Arc<Session>> = mine.into_iter().filter(|s| !asked.contains(&s.id) && !s.is_busy() && !running_under(&procs, s.pid)).collect();
        idle.sort_by_key(|session| session.is_alive()); // ended shells first, then open order
        let closed: Vec<String> = idle.iter().take(excess).map(|session| session.id.clone()).collect();
        for id in &closed {
            self.kill(api, id, true);
        }
        closed
    }

    pub fn kill(&self, api: &Api, session_id: &str, push_close: bool) -> Value {
        let entry = {
            let mut sessions = locked(&self.sessions);
            let at = sessions.iter().position(|entry| entry.session.id == session_id);
            at.map(|at| sessions.remove(at))
        };
        let Some(entry) = entry else { return json!({"ok": false, "error": "session not found"}) };
        let theirs: Vec<String> = locked(&self.pending).iter().filter(|p| p.session_id == session_id).map(|p| p.request_id.clone()).collect();
        for request_id in theirs {
            self.reject(api, &request_id, "terminal closed");
        }
        entry.session.kill();
        locked(&self.held).remove(session_id);
        if push_close {
            publish(api, json!({"type": "terminal_close", "session_id": session_id}));
        }
        json!({"ok": true, "session_id": session_id})
    }

    /// `set_visible_terminals`: the terminals window `viewer_id` shows now; output to the
    /// others is held (one status frame a second) and replayed when one is shown.
    pub async fn set_visible_terminals(&self, session_ids: &[String], viewer_id: &str) {
        let viewer = if viewer_id.is_empty() { "main" } else { viewer_id };
        let shown: Vec<(Arc<Bridge>, bool)> = {
            let mut visible = locked(&self.visible);
            visible.insert(viewer.to_string(), session_ids.iter().filter(|id| !id.is_empty()).cloned().collect());
            let sessions = locked(&self.sessions);
            sessions.iter().filter_map(|entry| entry.bridge.clone().map(|bridge| (bridge, is_shown(&visible, &entry.session.id)))).collect()
        };
        for (bridge, on) in shown {
            bridge.set_visible(on).await;
        }
    }

    pub fn hold(&self, session_id: &str) {
        locked(&self.held).insert(session_id.to_string());
        if let Some(entry) = locked(&self.sessions).iter_mut().find(|entry| entry.session.id == session_id) {
            entry.run_owned = true;
        }
    }

    pub fn let_go(&self, session_id: &str) {
        locked(&self.held).remove(session_id);
    }

    pub fn busy_state(&self, session_id: &str, procs: &crate::proc::Table) -> Value {
        match self.get(session_id) {
            None => json!({"ok": false, "error": "session not found"}),
            Some(session) => json!({"ok": true, "session_id": session_id, "busy": session.is_busy(), "running": running_under(procs, session.pid)}),
        }
    }

    pub async fn busy_one(&self, session_id: &str) -> Value {
        self.busy_state(session_id, &table().await)
    }

    /// busy_state for several at once, from one look at the processes.
    pub async fn busy_many(&self, session_ids: &[String]) -> Value {
        let procs = table().await;
        let mut states = Map::new();
        for id in session_ids.iter().map(|id| id.trim()).filter(|id| !id.is_empty()) {
            if !states.contains_key(id) {
                states.insert(id.to_string(), self.busy_state(id, &procs));
            }
        }
        json!({"ok": true, "states": states})
    }

    pub fn read_output(&self, session_id: &str, max_chars: i64) -> Value {
        let Some(session) = self.get(session_id) else { return json!({"ok": false, "error": "session not found"}) };
        let output = session.tail(usize::try_from(max_chars).unwrap_or(0));
        json!({"ok": true, "session_id": session_id, "output": output, "busy": session.is_busy(), "alive": session.is_alive()})
    }

    /// A card for the command (or none, `push_pending` false), waiting for an answer.
    #[allow(clippy::too_many_arguments)]
    pub fn request(&self, api: &Api, session_id: &str, command: &str, source: &str, conv_id: &str, background: bool, push_pending: bool, runner_waits: bool, timeout_s: f64) -> Result<Arc<Pending>, Value> {
        let cmd = command.trim();
        if cmd.is_empty() {
            return Err(json!({"ok": false, "fail": "error", "error": "command must not be empty"}));
        }
        let Some(session) = self.get(session_id) else { return Err(json!({"ok": false, "fail": "not_found", "error": "session not found"})) };
        if session.is_busy() && !background {
            return Err(json!({
                "ok": false, "fail": "busy", "error": "session busy",
                "hint": "Wait for the current command or open another terminal with ducky_terminal_open.",
            }));
        }
        let pending = Arc::new(Pending {
            request_id: hex_id(12),
            session_id: session_id.to_string(),
            command: cmd.to_string(),
            source: if source.is_empty() { "agent".into() } else { source.to_string() },
            conv_id: conv_id.to_string(),
            background,
            created_at: now(),
            runner_waits: runner_waits && !background,
            timeout_s,
            asked: push_pending,
            rule_label: if push_pending { approval::rule_label(cmd) } else { String::new() },
            shell: session.shell.clone(),
            cwd: session.cwd.clone(),
            decided: watch::channel(None).0,
        });
        locked(&self.pending).push(Arc::clone(&pending));
        if push_pending {
            let source = if source.is_empty() { "ducky_terminal_run" } else { source };
            let mut event = pending.card(source);
            event["type"] = json!("terminal_command_pending");
            publish(api, event);
        }
        Ok(pending)
    }

    fn take(&self, api: &Api, request_id: &str) -> Option<Arc<Pending>> {
        let pending = {
            let mut all = locked(&self.pending);
            let at = all.iter().position(|pending| pending.request_id == request_id);
            at.map(|at| all.remove(at))
        }?;
        if pending.asked {
            publish(api, json!({"type": "terminal_command_decided", "request_id": pending.request_id, "conv_id": pending.conv_id}));
        }
        Some(pending)
    }

    /// Unanswered cards, oldest first.
    pub fn pending_cards(&self) -> Vec<Value> {
        let mut rows: Vec<Arc<Pending>> = locked(&self.pending).iter().filter(|p| p.asked && p.decided.borrow().is_none()).cloned().collect();
        rows.sort_by(|a, b| a.created_at.total_cmp(&b.created_at));
        rows.iter().map(|p| p.card(&p.source)).collect()
    }

    /// scope: once, always (this command, in its chat) or all (everything, in its chat).
    /// ponytail: saved on the command's own chat; a lead's card answering for a member saves
    /// on the member (Python saved it on the lead).
    pub async fn approve(&'static self, api: &Arc<Api>, request_id: &str, scope: &str) -> Value {
        let Some(pending) = self.take(api, request_id) else { return json!({"ok": false, "error": "request not found or already decided"}) };
        let saved = remember_choice(&pending.conv_id, &pending.command, scope).await;
        let Some(session) = self.get(&pending.session_id) else {
            pending.decided.send_replace(Some((false, "session not found".into())));
            return json!({"ok": false, "error": "session not found"});
        };
        pending.decided.send_replace(Some((true, String::new())));
        let run = if pending.runner_waits {
            json!({"ok": true, "status": "approved"})
        } else if pending.background {
            session.run_command(&pending.command, true, pending.timeout_s).await
        } else {
            let (command, timeout) = (pending.command.clone(), pending.timeout_s);
            tokio::spawn(async move { session.run_command(&command, false, timeout).await });
            json!({"ok": true, "status": "running"})
        };
        json!({"ok": true, "request_id": request_id, "saved": saved, "run": run})
    }

    pub fn reject(&self, api: &Api, request_id: &str, reason: &str) -> Value {
        let Some(pending) = self.take(api, request_id) else { return json!({"ok": false, "error": "request not found or already decided"}) };
        pending.decided.send_replace(Some((false, reason.to_string())));
        json!({"ok": true, "request_id": request_id, "approved": false, "reason": reason})
    }

    async fn wait_for_approval(&self, api: &Api, pending: &Pending, timeout_s: f64) -> Value {
        let mut decided = pending.decided.subscribe();
        let answered = tokio::time::timeout(Duration::from_secs_f64(timeout_s.max(1.0)), decided.wait_for(Option::is_some)).await;
        let decision = match answered {
            Ok(Ok(decision)) => decision.clone(),
            _ => {
                self.reject(api, &pending.request_id, "command not approved (timed out)");
                return json!({"ok": false, "fail": "timeout", "error": "command not approved (timed out)"});
            }
        };
        match decision {
            Some((true, _)) => json!({"ok": true, "approved": true}),
            Some((false, why)) => json!({"ok": false, "fail": "not_approved", "error": if why.is_empty() { "command rejected by user".to_string() } else { why }}),
            None => json!({"ok": false, "fail": "not_approved", "error": "command rejected by user"}),
        }
    }

    /// An agent's command: the commit guard, the card (or auto-approve), then the run.
    /// ponytail: no early return when the person writes (the steer inbox is Python's); the
    /// "Always allow" lookup is the caller's `auto_approve` (`tools::auto_approved`); the commit guard knows no file's writer until the change
    /// journal's index is read here, so it refuses nothing yet and only warns.
    #[allow(clippy::too_many_arguments)]
    pub async fn run_agent_command(
        &'static self,
        api: &Arc<Api>,
        session_id: &str,
        command: &str,
        source: &str,
        conv_id: &str,
        background: bool,
        wait: bool,
        approval_timeout_s: f64,
        command_timeout_s: f64,
        auto_approve: bool,
        expect_minutes: f64,
    ) -> Value {
        let runs_here = wait && !background;
        let known = self.get(session_id);
        let cwd = known.as_ref().map(|session| session.cwd.clone()).unwrap_or_default();
        if known.is_some() {
            let refused = commit_guard::check(command, Path::new(&cwd), conv_id, |_| (String::new(), String::new()), |_| false).await;
            if !refused.is_empty() {
                return json!({"ok": false, "fail": "foreign_files", "error": refused});
            }
        }
        let warning = if known.is_some() { commit_guard::warn(command, Path::new(&cwd), conv_id).await } else { String::new() };
        let mut out = self.approve_and_run(api, session_id, command, source, conv_id, background, runs_here, auto_approve, approval_timeout_s, command_timeout_s, expect_minutes).await;
        if !warning.is_empty() {
            out["commit_warning"] = json!(warning);
        }
        out
    }

    #[allow(clippy::too_many_arguments)]
    async fn approve_and_run(
        &'static self,
        api: &Arc<Api>,
        session_id: &str,
        command: &str,
        source: &str,
        conv_id: &str,
        background: bool,
        runs_here: bool,
        auto_approve: bool,
        approval_timeout_s: f64,
        command_timeout_s: f64,
        expect_minutes: f64,
    ) -> Value {
        let pending = match self.request(api, session_id, command, source, conv_id, background, !auto_approve, runs_here, command_timeout_s) {
            Ok(pending) => pending,
            Err(refused) => return refused,
        };
        let request_id = pending.request_id.clone();
        let approval = if auto_approve { self.approve(api, &request_id, "once").await } else { self.wait_for_approval(api, &pending, approval_timeout_s).await };
        if approval["ok"] != true {
            return approval;
        }
        let Some(session) = self.get(session_id) else { return json!({"ok": false, "fail": "not_found", "error": "session not found"}) };
        if !runs_here {
            return json!({"ok": true, "request_id": request_id, "session_id": session_id, "status": "running"});
        }
        // The chat's progress bar: the length the agent named, else the median of past runs.
        let (tool, line) = (source.to_string(), command.to_string());
        let (expected, estimated) = tokio::task::spawn_blocking(move || run_durations::expected_ms(&tool, &line, expect_minutes)).await.unwrap_or_default();
        let shows_bar = expected != 0 && !conv_id.is_empty();
        if shows_bar {
            publish(api, json!({"type": "run_expect", "conv_id": conv_id, "source": source, "expected_ms": expected, "estimated": estimated}));
        }
        let started = std::time::Instant::now();
        let ran = session.run_command(command.trim(), false, command_timeout_s).await;
        if ran.get("exit_code").is_some() {
            let (tool, line, seconds) = (source.to_string(), command.to_string(), started.elapsed().as_secs_f64());
            let _ = tokio::task::spawn_blocking(move || run_durations::record(&tool, &line, seconds)).await;
        }
        if shows_bar {
            publish(api, json!({"type": "run_expect", "conv_id": conv_id, "source": source, "expected_ms": 0, "estimated": false}));
        }
        let mut out = json!({"ok": ran["ok"] == true, "request_id": request_id, "session_id": session_id, "output_tail": ran["output_tail"].as_str().unwrap_or_default()});
        if ran["ok"] != true {
            let error = ran["error"].as_str().filter(|error| !error.is_empty()).unwrap_or("command failed").to_string();
            let fail = match error.as_str() {
                "command timed out" => "timeout",
                "session busy" => "busy",
                _ => "error",
            };
            out["fail"] = json!(fail);
            out["error"] = json!(error);
            if ran["hint"].is_string() {
                out["hint"] = ran["hint"].clone();
            }
            return out;
        }
        out["exit_code"] = ran["exit_code"].clone();
        if let Some(code) = ran["exit_code"].as_i64().filter(|code| *code != 0) {
            out["ok"] = json!(false);
            out["fail"] = json!("exit_nonzero");
            out["error"] = json!(format!("Command failed (exit code {code})."));
        }
        out
    }

    /// Agents' terminals close once quiet with nothing running; a person's never do.
    fn ensure_reaper(&'static self, api: &Arc<Api>) {
        {
            let mut reaping = locked(&self.reaping);
            if *reaping {
                return;
            }
            *reaping = true;
        }
        let api = Arc::downgrade(api);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(REAP_EVERY).await;
                let Some(api) = api.upgrade() else { break };
                self.close_idle(&api, now()).await;
            }
        });
    }

    pub async fn close_idle(&self, api: &Api, at: f64) -> Vec<String> {
        let agents: Vec<Arc<Session>> = locked(&self.sessions).iter().filter(|e| !e.chat.is_empty() || e.run_owned).map(|e| Arc::clone(&e.session)).collect();
        let (asked, held) = (self.asked_sessions(), locked(&self.held).clone());
        let procs = table().await;
        let mut closed = Vec::new();
        for session in agents {
            let quiet = at - session.last_activity();
            let stays = asked.contains(&session.id) || held.contains(&session.id) || quiet < AGENT_STALE_CLOSE_S || session.is_busy() || running_under(&procs, session.pid);
            if !stays && self.kill(api, &session.id, true)["ok"] == true {
                closed.push(session.id.clone());
            }
        }
        closed
    }

    /// Close every terminal these chats opened (team stop, archive, plan done), what runs in
    /// it and all, as Python's `close_chat_terminals`; each close sends terminal_close. The
    /// person's own terminals (no chat) are never touched. The ids closed.
    pub async fn close_chat_terminals(&self, api: &Api, chat_ids: &[String], at: f64, force: bool) -> Vec<String> {
        let ids: HashSet<&str> = chat_ids.iter().map(String::as_str).filter(|id| !id.is_empty()).collect();
        if ids.is_empty() {
            return Vec::new();
        }
        let mine: Vec<Arc<Session>> = locked(&self.sessions).iter().filter(|e| ids.contains(e.chat.as_str())).map(|e| Arc::clone(&e.session)).collect();
        if mine.is_empty() {
            return Vec::new();
        }
        let asked = self.asked_sessions();
        let procs = table().await;
        let mut closed = Vec::new();
        for session in mine {
            let children = session.is_alive() && running_under(&procs, session.pid);
            let closes = closes_for_team(asked.contains(&session.id), force, session.background_alive(&procs), children, session.is_busy(), at - session.last_activity());
            if closes && self.kill(api, &session.id, true)["ok"] == true {
                closed.push(session.id.clone());
            }
        }
        closed
    }

    /// Every terminal ends with the backend.
    pub fn shutdown_all(&self, api: &Api) {
        let requests: Vec<String> = locked(&self.pending).iter().map(|p| p.request_id.clone()).collect();
        for id in requests {
            self.reject(api, &id, "panel shutting down");
        }
        let ids: Vec<String> = locked(&self.sessions).iter().map(|entry| entry.session.id.clone()).collect();
        for id in ids {
            self.kill(api, &id, false);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::closes_for_team;

    #[test]
    fn a_team_close_keeps_allow_cards_live_background_jobs_and_printing_commands() {
        // (asked, force, background, children, busy, quiet) -> closes
        let rows = [
            ((false, false, Some(false), false, false, 0.0), true),   // idle, just used: closes
            ((false, false, Some(false), true, false, 300.0), true),  // a hung child, quiet: closes
            ((false, false, Some(false), true, false, 5.0), false),   // still printing
            ((false, false, Some(false), false, true, 5.0), false),   // an agent command printing
            ((false, false, Some(false), false, true, 61.0), true),   // an agent command gone quiet
            ((false, false, Some(true), true, false, 3600.0), false), // its background job still runs
            ((false, false, None, false, false, 3600.0), false),      // the process list failed: stays
            ((true, true, Some(false), false, false, 600.0), false),  // an Allow card waits, even forced
            ((false, true, Some(true), true, true, 0.0), true),       // forced: everything else closes
        ];
        for ((asked, force, ran, kids, busy, quiet), closes) in rows {
            assert_eq!(closes_for_team(asked, force, ran, kids, busy, quiet), closes, "{asked} {force} {ran:?} {kids} {busy} {quiet}");
        }
    }

    #[test]
    fn a_terminal_is_shown_until_a_window_reports() {
        let mut visible = std::collections::HashMap::new();
        assert!(super::is_shown(&visible, "a"));
        visible.insert("main".to_string(), std::collections::HashSet::from(["b".to_string()]));
        assert!(!super::is_shown(&visible, "a") && super::is_shown(&visible, "b"));
    }

    /// One server frame (unmasked): its opcode and text.
    async fn server_frame(from: &mut tokio::net::TcpStream) -> (u8, String) {
        use tokio::io::AsyncReadExt;
        let mut head = [0u8; 2];
        from.read_exact(&mut head).await.unwrap();
        let len = match head[1] & 0x7f {
            126 => from.read_u16().await.unwrap() as usize,
            127 => from.read_u64().await.unwrap() as usize,
            n => n as usize,
        };
        let mut data = vec![0u8; len];
        from.read_exact(&mut data).await.unwrap();
        (head[0] & 0x0f, String::from_utf8_lossy(&data).into_owned())
    }

    #[tokio::test]
    async fn a_session_bridge_shows_its_url_and_carries_the_output() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        // The Unix shell stays up: one that ended at once could close its pty before its line
        // was read (an arm64 CI runner lost it, Dec 2026).
        let argv: Vec<String> = if cfg!(windows) { ["cmd", "/c", "echo bridge-hello"] } else { ["sh", "-c", "echo bridge-hello; sleep 30"] }.map(String::from).to_vec();
        let cwd = std::env::temp_dir().to_string_lossy().to_string();
        let session = super::Session::spawn(&argv, "probe", &cwd, "", false, true, &[]).unwrap();
        let bridge = super::bridged(&session, true).await.expect("a loopback port");
        let url = session.to_dict()["ws_url"].as_str().unwrap_or_default().to_string();
        assert_eq!(url, bridge.ws_url());
        assert!(url.starts_with("ws://127.0.0.1:"));

        let mut tab = tokio::net::TcpStream::connect(url.trim_start_matches("ws://")).await.unwrap();
        tab.write_all(b"GET / HTTP/1.1\r\nHost: x\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n").await.unwrap();
        // The upgrade answer, byte by byte: the frames right behind it stay unread.
        let mut answer = Vec::new();
        while !answer.ends_with(b"\r\n\r\n") {
            answer.push(tab.read_u8().await.unwrap());
        }
        assert!(String::from_utf8_lossy(&answer).starts_with("HTTP/1.1 101"));
        let seen = tokio::time::timeout(std::time::Duration::from_secs(15), async {
            let mut text = String::new();
            while !text.contains("bridge-hello") {
                let (_, frame) = server_frame(&mut tab).await;
                let frame: serde_json::Value = serde_json::from_str(&frame).unwrap_or_default();
                if frame["type"] == "output" {
                    text.push_str(frame["data"].as_str().unwrap_or_default());
                }
            }
            text
        })
        .await;
        assert!(seen.is_ok_and(|text| text.contains("bridge-hello")));
        session.kill();
    }
}
