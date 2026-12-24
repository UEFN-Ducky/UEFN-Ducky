//! What every coding-agent CLI turn shares (`coding_agents/cli_shared.py`, `core_tools.py`,
//! `readiness.py`): the turn's result, how a failed run reads, how a tool result is trimmed
//! for its card, the tools a CLI loads up front, and the wait for Ducky's tool server
//! before the CLI starts.

use std::future::Future;
use std::sync::LazyLock;
use std::time::Duration;

use regex::Regex;
use serde::Serialize;
use serde_json::{json, Map, Value};
use tokio::sync::watch;
use tokio::time::Instant;

use super::exec::Outcome;

/// Substrings of a lowercased error that make a failed turn `needs_login`.
pub const LOGIN_MARKERS: &[&str] = &["sign in", "log in", "login", "oauth", "not logged", "authenticate", "/login"];
const JSON_RESULT_CAP: usize = 32_000;
/// A home folder in a CLI's stderr (C:\Users\name, /home/name, /Users/name) reads as ~.
static HOME_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"(?i)\b[a-z]:[\\/]+users[\\/]+[^\\/\s"']+|/(?:home|users)/[^/\s"']+"#).expect("home pattern"));

/// `CodingAgentLaunchResult`.
#[derive(Clone, Debug, Default, Serialize, PartialEq)]
pub struct LaunchResult {
    pub ok: bool,
    pub terminal_session_id: String,
    pub upstream_session_id: String,
    pub output_tail: String,
    pub reply_text: String,
    pub error: String,
    pub status: String,
    /// The adapter already pushed the text deltas live.
    pub streamed: bool,
    pub usage: Map<String, Value>,
    pub blocks: Vec<Value>,
    pub requested_mode: String,
    pub effective_mode: String,
}

impl LaunchResult {
    pub fn failed(status: &str, session: &str, error: &str) -> LaunchResult {
        LaunchResult { status: status.into(), upstream_session_id: session.into(), error: error.into(), ..Default::default() }
    }
}

/// An exit code as people search for it: 1 stays 1, 3221225477 reads 0xC0000005.
pub fn exit_code_text(code: i64) -> String {
    if (0..=255).contains(&code) {
        code.to_string()
    } else {
        format!("0x{:08X}", code & 0xFFFF_FFFF)
    }
}

/// Why a program ended at once, for an answer: its exit code as people search for it and the
/// last two lines it (or the walls helper) wrote, home folders as `~`, at most 300 characters.
pub fn ended_why(what: &str, code: Option<i64>, said: &str) -> String {
    let lines: Vec<&str> = said.lines().map(str::trim).filter(|line| !line.is_empty()).collect();
    let tail: String = HOME_RE.replace_all(&lines[lines.len().saturating_sub(2)..].join(" | "), "~").chars().take(300).collect();
    let code = code.map_or_else(|| "ended with no exit code".to_string(), |code| format!("exited {}", exit_code_text(code)));
    if tail.is_empty() { format!("{what} {code} and wrote nothing") } else { format!("{what} {code}; it wrote: {tail}") }
}

/// `exit_detail`: '<label> exited with code N: <last 3 stderr lines>', home paths as ~.
pub fn exit_detail(proc: &Outcome, agent_label: &str) -> String {
    let lines: Vec<&str> = proc.stderr_tail.lines().map(str::trim).filter(|line| !line.is_empty()).collect();
    let tail = HOME_RE.replace_all(&lines[lines.len().saturating_sub(3)..].join(" | "), "~").into_owned();
    let mut text = format!("{agent_label} exited with code {}", exit_code_text(proc.returncode));
    if !tail.is_empty() {
        text.push_str(": ");
        text.push_str(&tail);
    }
    eprintln!("coding agent exit: {text}");
    text
}

/// `truncate_tool_result`: a JSON object up to 32k characters stays whole (its picture list
/// with it); other text is cut at `max_chars` and says so.
pub fn truncate_tool_result(text: &str, max_chars: usize) -> String {
    let text = text.trim();
    let count = text.chars().count();
    if text.starts_with('{') && text.ends_with('}') && count <= JSON_RESULT_CAP {
        return text.to_string();
    }
    if count > max_chars {
        return text.chars().take(max_chars).collect::<String>() + "…(truncated)";
    }
    text.to_string()
}

/// What one CLI run left, for [`finalize_cli_turn`].
pub struct Finished<'a> {
    pub proc: &'a Outcome,
    pub reply: String,
    pub streamed: bool,
    pub blocks: Vec<Value>,
    pub session_id: &'a str,
    pub new_session: String,
    pub usage: Map<String, Value>,
    pub agent_label: &'a str,
    pub timeout_s: f64,
    pub error_text: String,
    pub stale_session_markers: &'a [&'a str],
}

/// `finalize_cli_turn`: cancelled, then timed out, then failed (login and stale-session
/// markers), else done.
pub fn finalize_cli_turn(run: Finished) -> LaunchResult {
    let base = LaunchResult { upstream_session_id: run.new_session, reply_text: run.reply, streamed: run.streamed, blocks: run.blocks, ..Default::default() };
    if run.proc.cancelled {
        return LaunchResult { error: "Cancelled".into(), status: "cancelled".into(), ..base };
    }
    if run.proc.timed_out {
        return LaunchResult { error: format!("{} timed out after {}s", run.agent_label, run.timeout_s.trunc() as i64), status: "timeout".into(), ..base };
    }
    if !run.error_text.is_empty() || (run.proc.returncode != 0 && base.reply_text.is_empty()) {
        // Never the raw stdout tail: for a JSON-stream CLI that is transport, not a reason.
        let error = if run.error_text.is_empty() { exit_detail(run.proc, run.agent_label) } else { run.error_text };
        let low = error.to_lowercase();
        let status = if LOGIN_MARKERS.iter().any(|m| low.contains(m)) { "needs_login" } else { "error" };
        let mut upstream_session_id = base.upstream_session_id.clone();
        if !run.session_id.is_empty() && run.stale_session_markers.iter().any(|m| low.contains(m)) {
            // A dead resume id would wedge every next turn: start fresh instead.
            upstream_session_id.clear();
        }
        return LaunchResult { upstream_session_id, output_tail: run.proc.raw_tail.clone(), error, status: status.into(), ..base };
    }
    // JSON events are diagnostics, never an assistant reply.
    LaunchResult { ok: true, status: "done".into(), usage: run.usage, ..base }
}

/// `core_tools.ALWAYS_LOAD_META_KEY`: Claude Code loads such a tool up front, not behind
/// tool search; clients without tool search ignore it.
pub const ALWAYS_LOAD_META_KEY: &str = "anthropic/alwaysLoad";
/// `core_tools.CORE_TOOLS`.
pub const CORE_TOOLS: &[&str] = &[
    "workspace_read_file", "workspace_read_files", "workspace_edit_file", "workspace_multi_edit", "workspace_replace_lines",
    "workspace_write_file", "workspace_find", "workspace_search", "workspace_git", "ducky_terminal_open", "ducky_terminal_run",
    "ducky_ask_user", "ducky_plan_update_node", "ducky_rename_self", "view_image", "ducky_call_tool", "ducky_get_tools",
];

/// `mark_always_load`: the always-load flag in each `tools/list` row named in `names`;
/// returns those marked, in `names` order. A server-level flag would load all of them.
pub fn mark_always_load(tools: &mut [Value], names: &[&str]) -> Vec<String> {
    let mut marked = Vec::new();
    for name in names {
        let Some(tool) = tools.iter_mut().find(|tool| tool["name"] == *name) else { continue };
        let Some(row) = tool.as_object_mut() else { continue };
        let meta = row.entry("_meta").or_insert_with(|| json!({}));
        if !meta.is_object() {
            *meta = json!({});
        }
        meta[ALWAYS_LOAD_META_KEY] = json!(true);
        marked.push(name.to_string());
    }
    marked
}

/// `readiness`: the deadline for Ducky's tool server before a turn gives up.
pub const TOOLS_READY_S: f64 = 20.0;

/// The shared tool server `launch_with_ready_tools` waits on (`shared_mcp`).
pub trait ToolServer: Send + Sync {
    /// `shared_mcp.enabled`.
    fn enabled(&self) -> bool;
    /// `start_daemon_from_app`: Ok(false) when it said no, Err when starting threw.
    fn start(&self) -> impl Future<Output = Result<bool, String>> + Send;
    /// `_daemon_answers(timeout_s)`.
    fn answers(&self, timeout: Duration) -> impl Future<Output = bool> + Send;
}

/// `SLOT_ENV` holds digits: an agent host, where the shared server is only a speed-up.
pub fn in_agent_host() -> bool {
    std::env::var(crate::mcp::passthrough::SLOT_ENV).is_ok_and(|slot| !slot.trim().is_empty() && slot.trim().chars().all(|c| c.is_ascii_digit()))
}

/// `launch_with_ready_tools`: start the shared tool server in the app and wait up to 20 s
/// for it before the CLI starts. In an agent host a server that never came up still runs
/// the turn (the adapter starts a tool process of its own); a cancel never launches.
pub async fn launch_with_ready_tools<F, Fut>(server: &impl ToolServer, session_id: &str, cancel: Option<watch::Receiver<bool>>, launch: F) -> LaunchResult
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = LaunchResult>,
{
    gate(server, session_id, cancel, in_agent_host(), Duration::from_secs_f64(TOOLS_READY_S), launch).await
}

async fn gate<F, Fut>(server: &impl ToolServer, session_id: &str, cancel: Option<watch::Receiver<bool>>, in_host: bool, limit: Duration, launch: F) -> LaunchResult
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = LaunchResult>,
{
    let deadline = Instant::now() + limit;
    let cancelled = || cancel.as_ref().is_some_and(|rx| *rx.borrow());
    let failed = |status: &str| LaunchResult::failed(status, session_id, if status == "cancelled" { "Cancelled" } else { "Ducky's tools didn't start" });
    if cancelled() {
        return failed("cancelled");
    }
    if !server.enabled() {
        // Shared tools off: the agent's MCP config starts its own Ducky tool process.
        return launch().await;
    }
    let ready = async {
        if !matches!(server.start().await, Ok(true)) {
            return false;
        }
        while !cancelled() {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return false;
            }
            if server.answers(remaining.min(Duration::from_secs(3))).await {
                return true;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if !remaining.is_zero() {
                let nap = tokio::time::sleep(remaining.min(Duration::from_millis(250)));
                match cancel.clone() {
                    Some(mut rx) => {
                        tokio::select! {
                            () = nap => {}
                            _ = rx.changed() => {}
                        }
                    }
                    None => nap.await,
                }
            }
        }
        true
    };
    let up = ready.await;
    if cancelled() {
        return failed("cancelled");
    }
    if !up {
        return if in_host { launch().await } else { failed("error") };
    }
    launch().await
}

/// The parity probe's fake server: `start` ok | refused | error, answering from `answers_at`.
pub struct FakeServer {
    pub enabled: bool,
    pub start: String,
    pub answers_at: Option<Duration>,
    pub began: Instant,
    pub cancel_on_probe: Option<watch::Sender<bool>>,
}

impl ToolServer for FakeServer {
    fn enabled(&self) -> bool {
        self.enabled
    }

    async fn start(&self) -> Result<bool, String> {
        match self.start.as_str() {
            "ok" => Ok(true),
            "error" => Err("boom".into()),
            _ => Ok(false),
        }
    }

    async fn answers(&self, timeout: Duration) -> bool {
        if let Some(stop) = &self.cancel_on_probe {
            let _ = stop.send(true);
        }
        match self.answers_at {
            Some(at) if self.began.elapsed() >= at => true,
            _ => {
                tokio::time::sleep(timeout.min(Duration::from_millis(50))).await;
                false
            }
        }
    }
}

/// `/__rs/cli/shared`: `{exit_codes, details, truncate, finalize, tools, ready}`, each
/// answered as the Python functions do; see `test_agent_cli_shared.py`.
pub async fn probe(body: &Value) -> Value {
    let outcome = |v: &Value| Outcome {
        returncode: v["returncode"].as_i64().unwrap_or(0),
        timed_out: v["timed_out"].as_bool().unwrap_or(false),
        cancelled: v["cancelled"].as_bool().unwrap_or(false),
        stderr_tail: v["stderr_tail"].as_str().unwrap_or_default().into(),
        stdout_lines: 0,
        raw_tail: v["raw_tail"].as_str().unwrap_or_default().into(),
    };
    let text = |v: &Value, k: &str| v[k].as_str().unwrap_or_default().to_string();
    let list = |v: &Value| v.as_array().cloned().unwrap_or_default();
    let exit_codes: Vec<String> = list(&body["exit_codes"]).iter().map(|c| exit_code_text(c.as_i64().unwrap_or(0))).collect();
    let details: Vec<String> = list(&body["details"]).iter().map(|d| exit_detail(&outcome(&d["proc"]), d["label"].as_str().unwrap_or_default())).collect();
    let truncate: Vec<String> = list(&body["truncate"]).iter().map(|t| truncate_tool_result(t["text"].as_str().unwrap_or_default(), t["max"].as_u64().unwrap_or(4000) as usize)).collect();
    let finalize: Vec<LaunchResult> = list(&body["finalize"])
        .iter()
        .map(|f| {
            let proc = outcome(&f["proc"]);
            let markers: Vec<String> = list(&f["stale"]).iter().filter_map(|m| m.as_str().map(str::to_string)).collect();
            let markers: Vec<&str> = markers.iter().map(String::as_str).collect();
            let (session, label) = (text(f, "session_id"), text(f, "label"));
            finalize_cli_turn(Finished {
                proc: &proc,
                reply: text(f, "reply"),
                streamed: f["streamed"].as_bool().unwrap_or(false),
                blocks: list(&f["blocks"]),
                session_id: &session,
                new_session: text(f, "new_session"),
                usage: f["usage"].as_object().cloned().unwrap_or_default(),
                agent_label: &label,
                timeout_s: f["timeout_s"].as_f64().unwrap_or(0.0),
                error_text: text(f, "error_text"),
                stale_session_markers: &markers,
            })
        })
        .collect();
    let mut tools = list(&body["tools"]);
    let marked = mark_always_load(&mut tools, CORE_TOOLS);
    let mut ready = Vec::new();
    for case in list(&body["ready"]) {
        let (stop, rx) = watch::channel(case["cancel"] == "before");
        let limit = case["deadline_s"].as_f64().unwrap_or(1.0);
        let server = FakeServer {
            enabled: case["enabled"].as_bool().unwrap_or(true),
            start: text(&case, "start"),
            answers_at: case["answers_at_s"].as_f64().map(Duration::from_secs_f64),
            began: Instant::now(),
            cancel_on_probe: (case["cancel"] == "during").then(|| stop.clone()),
        };
        let cancel = case["cancel"].is_string().then_some(rx);
        let session = text(&case, "session_id");
        let launched = std::sync::atomic::AtomicBool::new(false);
        let (flag, sid) = (&launched, session.clone());
        let result = gate(&server, &session, cancel, case["in_host"].as_bool().unwrap_or(false), Duration::from_secs_f64(limit), move || async move {
            flag.store(true, std::sync::atomic::Ordering::SeqCst);
            LaunchResult { ok: true, status: "launched".into(), upstream_session_id: sid, ..Default::default() }
        })
        .await;
        drop((stop, server));
        ready.push(json!({"launched": launched.into_inner(), "result": result}));
    }
    json!({
        "ok": true, "exit_codes": exit_codes, "details": details, "truncate": truncate, "finalize": finalize,
        "tools": tools, "marked": marked, "core_tools": CORE_TOOLS, "ready": ready,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exit_codes_and_details_read_as_people_search_them() {
        assert_eq!(exit_code_text(1), "1");
        assert_eq!(exit_code_text(3_221_225_477), "0xC0000005");
        assert_eq!(exit_code_text(-1), "0xFFFFFFFF");
        let proc = Outcome { returncode: 2, stderr_tail: "a\n\n b \nC:\\Users\\kim\\x.txt failed\nlast".into(), ..Default::default() };
        assert_eq!(exit_detail(&proc, "Codex"), "Codex exited with code 2: b | ~\\x.txt failed | last");
        // A program that ended at once: an NTSTATUS in hex, the last two lines, no user name.
        assert_eq!(ended_why("cmd", Some(-1_073_741_502), "first\nC:\\Users\\RUNNER~1\\AppData\\x: denied\n\nlast\n"), "cmd exited 0xC0000142; it wrote: ~\\AppData\\x: denied | last");
        assert_eq!(ended_why("powershell", Some(1), " \n"), "powershell exited 1 and wrote nothing");
        assert_eq!(ended_why("sh", None, ""), "sh ended with no exit code and wrote nothing");
        assert!(ended_why("x", Some(0), &"y".repeat(900)).chars().count() < 340);
    }

    #[test]
    fn json_stays_whole_and_text_is_cut() {
        let payload = format!("{{\"images\":[{}]}}", vec!["1"; 3000].join(","));
        assert_eq!(truncate_tool_result(&payload, 4000), payload);
        assert!(truncate_tool_result(&"é".repeat(5000), 4000).ends_with("…(truncated)"));
    }

    #[test]
    fn a_stale_resume_id_is_dropped() {
        let proc = Outcome { returncode: 1, ..Default::default() };
        let got = finalize_cli_turn(Finished {
            proc: &proc, reply: String::new(), streamed: false, blocks: vec![], session_id: "old", new_session: "old".into(),
            usage: Map::new(), agent_label: "Claude Code", timeout_s: 0.0, error_text: "No conversation found".into(),
            stale_session_markers: &["no conversation found"],
        });
        assert_eq!((got.status.as_str(), got.upstream_session_id.as_str()), ("error", ""));
    }

    #[tokio::test]
    async fn a_dead_server_never_launches_outside_a_host() {
        let server = FakeServer { enabled: true, start: "ok".into(), answers_at: None, began: Instant::now(), cancel_on_probe: None };
        let got = gate(&server, "s", None, false, Duration::from_millis(300), || async { panic!("launched") }).await;
        assert_eq!((got.error.as_str(), got.upstream_session_id.as_str()), ("Ducky's tools didn't start", "s"));
    }
}
