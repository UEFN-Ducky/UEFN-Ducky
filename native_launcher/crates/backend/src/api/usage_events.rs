//! The events the app makes itself (`frontend/usage_stats.py`: the app's open, close and
//! heartbeat, turns and tool calls, errors, gateways, Remote View, source control, the
//! graphics card), and the words they are read as (`frontend/usage_events.py`:
//! `provider_of`, `model_family`, `no_kind`, `turn_reason`, `error_word`, `cmd_kind`).
//!
//! Each helper is called where the thing happens and never fails its caller; every event
//! still goes through [`super::validate`], so no free text leaves.
//! ponytail: what a helper can't see here is given by its caller: a gateway plugin's
//! version, whether a UEFN window is open, the boot stage a run got to.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex, OnceLock};
use std::time::{Duration, Instant};

use regex::Regex;
use serde_json::{json, Map, Value};

use super::words::kind_of;
use super::{enabled, flush, install_id, is_slug, now, track, KIND, LIST, META_INSTALL, META_INSTALL_AT};
use crate::api::reports::boot::Before;
use crate::api::site::{app_version, text};
use crate::api::Api;
use crate::store::pyjson::{dumps, truthy};
use crate::store::{events, kv, Store};

type Fields = Map<String, Value>;

const META_LAST_VERSION: &str = "usage.last_version";
const META_FIRST_MESSAGE: &str = "usage.first_message_done";
const META_PERF_AT: &str = "usage.perf_sampled_at";
/// "1" while the app runs; still "1" at the next start means the last run never closed.
const META_RUNNING: &str = "usage.running";
/// This run's `{stage, uptime_s, memory_mb, webview_mb}`, rewritten every heartbeat.
const META_LAST_SEEN: &str = "usage.last_seen";
pub const HEARTBEAT: Duration = Duration::from_secs(90);
const CLOSE_FLUSH_WAIT: Duration = Duration::from_secs(1);
const PERF_SAMPLE_EVERY_S: f64 = 86400.0;
/// The day's perf sample waits for steady state: start-up threads are no idle.
const PERF_SETTLE: Duration = Duration::from_secs(300);
/// The WebView2 tree scan walks the whole process table: not every heartbeat.
const WEBVIEW_SCAN: Duration = Duration::from_secs(900);
const BOOT_STAGES: [&str; 15] = [
    "launch", "handoff", "handoff_exit", "reclaim_claim", "webview_import_patches", "import_panel_api", "db_backup", "panel_api_init", "http_server", "hello", "create_window",
    "ready_for_webview_start", "window_shown", "page_started", "other",
];
const COMMAND_TOOLS: [&str; 2] = ["ducky_terminal_run", "sandbox_run"];
const SKILL_TOOLS: [&str; 3] = ["skill_read_subskill", "uefn_skill", "skill_search"];
const GATEWAY_RESULTS: [&str; 7] = ["ok", "bad_key", "no_access", "network", "rate_limit", "plan", "other"];
const LIMIT_WORDS: [&str; 8] = ["session limit", "usage limit", "rate limit", "rate_limit", "hit your limit", "quota", "credit balance", "overloaded"];
const NORMAL_STOPS: [&str; 7] = ["", "end_turn", "stop", "tool_use", "tool_calls", "stop_sequence", "function_call"];

/// Set when this process made the install id: a first message then is "first_session".
pub static INSTALL_FRESH: AtomicBool = AtomicBool::new(false);
static OPENED: OnceLock<Instant> = OnceLock::new();
static BOOT_MS: Mutex<Option<f64>> = Mutex::new(None);
static UEFN_MODE: Mutex<String> = Mutex::new(String::new());
static WEBVIEW: Mutex<Option<(Instant, u64)>> = Mutex::new(None);

/// A turn in flight (`_run_meta`).
struct Run {
    provider: &'static str,
    model_family: &'static str,
    started: Instant,
    tools: i64,
    fails: i64,
    waits: Value,
}

#[derive(Default)]
struct Turns {
    /// In the order they began.
    runs: Vec<(String, Run)>,
    conv_run: HashMap<String, String>,
    /// (chat, tool): whether that chat's last call of the tool failed.
    last_failed: HashMap<(String, String), bool>,
}

static TURNS: LazyLock<Mutex<Turns>> = LazyLock::new(Mutex::default);

fn turns() -> std::sync::MutexGuard<'static, Turns> {
    TURNS.lock().unwrap_or_else(|e| e.into_inner())
}

fn fields(value: Value) -> Fields {
    match value {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

async fn queue(api: &Api, name: &str, props: Value) {
    track(api, name, &fields(props)).await;
}

/// `float(value or 0)`.
fn num(value: &Value) -> f64 {
    match value {
        Value::Number(n) => n.as_f64().unwrap_or(0.0),
        Value::String(text) => text.trim().parse().unwrap_or(0.0),
        Value::Bool(on) => f64::from(u8::from(*on)),
        _ => 0.0,
    }
}

fn rules(list: &[(&'static str, &str)]) -> Vec<(&'static str, Regex)> {
    list.iter().map(|(word, pattern)| (*word, Regex::new(pattern).expect("a fixed pattern"))).collect()
}

fn first_match(rules: &[(&'static str, Regex)], text: &str) -> Option<&'static str> {
    rules.iter().find(|(_, rule)| rule.is_match(text)).map(|(word, _)| *word)
}

// ----------------------------------------------------------------------------- words

/// `provider_of`: one of `PROVIDERS` for a chat's coding agent / model provider.
pub fn provider_of(coding_agent: &str, provider: &str) -> &'static str {
    let agent = coding_agent.trim().to_lowercase();
    let p = provider.trim().to_lowercase();
    match () {
        _ if agent == "claude_code" || agent == "claude" => "claude",
        _ if agent == "codex" => "codex",
        _ if agent == "cursor" => "cursor",
        _ if p == "ollama" => "ollama",
        _ if ["ducky_ai", "duckyai", "ducky-ai", "ducky"].contains(&p.as_str()) => "ducky_ai",
        _ if !agent.is_empty() && agent != "ducky" => "other",
        _ if p == "anthropic" => "claude",
        _ if p == "openai" => "codex",
        _ if !p.is_empty() => "other",
        _ => "ducky_ai",
    }
}

/// `model_family`.
pub fn model_family(model: &str, provider: &str) -> &'static str {
    let m = model.trim().to_lowercase();
    match () {
        _ if m.starts_with("claude") || provider == "anthropic" => "claude",
        _ if ["gpt", "o1", "o3", "o4"].iter().any(|start| m.starts_with(start)) || provider == "openai" => "gpt",
        _ if m.starts_with("gemini") || provider == "google" => "gemini",
        _ if provider == "ollama" => "ollama",
        _ if provider == "ducky_ai" || provider == "ducky" => "ducky_ai",
        _ => "other",
    }
}

static NO_RULES: LazyLock<Vec<(&str, Regex)>> = LazyLock::new(|| {
    rules(&[
        // The plan tools' own refusals first: they quote step and plan titles, which read as anything.
        ("busy", r"another seat is saving|database is locked"),
        ("offline", r"plugin checks on your files could not run"),
        ("rule", r"team works in one plan|team's plan “|open steps in \d+ plans|already has an open plan|can't rewrite chat|sub plan itself takes notes|within your own sub plan|nested subplans are unfinished|its own sub-steps|under itself or|waits for `|has no steps\. add|the person said no|can't tick: plugin checks|kept in files here"),
        ("big", r"exceeds maximum allowed tokens|too (large|big|long)"),
        ("folder", r"outside (the )?(allowed|open)|read-only here"),
        ("lane", r"belongs to|another ducky|locked by|is locked"),
        ("offline", r"listener is not running|not (running|connected|reachable)|unreachable|unavailable|connection (failed|refused)|is (closed|not open)"),
        ("args", r"missing required|required parameter|field required|validation error|invalid|parameter error|old_(text|string)|appears \d+ times|must (be|identify)|\b(\w*ids?|content|title|name|path|query|message|nodes) (is |are )?required|not an integer|pass one id|already on that chat"),
        ("busy", r"editor busy|is busy|still (running|building)|wait for the current|popup|dialog"),
        ("timeout", r"timed out|timeout"),
        ("missing", r"not found|no such|unknown tool|does not exist|no step|no section|has no plan\b"),
        ("rule", r"\brefused\b|\bnever\b|not allowed|not an allowed|was not in the last|stop: this exact call|denied for this ducky"),
    ])
});

/// `no_kind`: what a tool's refusal or error text was about, as one word.
pub fn no_kind(answer: &str) -> &'static str {
    let head: String = answer.chars().take(500).collect();
    first_match(&NO_RULES, &head.to_lowercase()).unwrap_or("other")
}

static TURN_REASONS: LazyLock<Vec<(&str, Regex)>> = LazyLock::new(|| {
    rules(&[
        ("fc_mismatch", r"function response parts"),
        ("tool_restart", r"tool server restarted while this call"),
        ("mcp_connect", r"mcp server .{0,40}fail|mcp (server )?(failed|error)|tools didn.t connect|could not connect to (ducky|mcp)"),
        ("session_resume", r"no conversation found|resum(e|ing) (the )?session|session .{0,20}resume|--resume"),
        ("context_full", r"context.?(window|length)|prompt is too long|too many tokens|maximum context"),
        ("cli_exit", r"exit(ed)? (unsuccessfully )?\(?(with )?code:? ?-?(?P<code>\d+)"),
        ("network", r"not reachable|offline|network|connection (refused|reset|aborted)|econnreset|getaddrinfo|winerror 100(54|61)|incompleteread"),
        ("auth", r"\b40[13]\b|unauthori[sz]ed|not logged in|authentication|invalid api key"),
        ("empty", r"no captured reply|empty (reply|response)|no output"),
        ("no_model", r"no \w* ?model selected"),
        ("sdk_setup", r"sdk was not found|could not be set up|node\.js .{0,40}not found"),
        ("plan", r"payment required|plan does not include|no usage left|used your ducky ai"),
        ("rate_limit", r"\b429\b|rate.?limit|usage limit"),
        ("model_not_found", r"model was not found|model .{0,40}not (found|available)"),
        ("http", r"\b(?:http|api error:?|status(?: code)?:?) ?(?P<code>[1-5]\d\d)\b"),
        ("sdk_request", r"sdk request failed"),
        ("stuck_start", r"stuck on .{0,80}before the agent started"),
        ("no_detail", r"agent (errored|timed out) before finishing"),
        // The runner's fallback when the CLI ended without a word: `<agent_id> <reason>`.
        ("no_text", r"^\s*[a-z0-9_-]+ (error|timeout|failed)\s*$"),
    ])
});

/// `turn_reason`: a failed turn's end detail as one word; `cli_exit_<code>` and
/// `http_<status>` keep their number. No rule: the error's kind.
pub fn turn_reason(detail: &str) -> String {
    let text = detail.to_lowercase();
    if text.trim().is_empty() {
        return "no_text".into();
    }
    for (reason, rule) in TURN_REASONS.iter() {
        if let Some(found) = rule.captures(&text) {
            return match found.name("code") {
                Some(code) if ["cli_exit", "http"].contains(reason) => format!("{reason}_{}", code.as_str().chars().take(12).collect::<String>()),
                _ => reason.to_string(),
            };
        }
    }
    kind_of(&text).to_string()
}

/// `error_word`: an exception's class name as `exc_<name>`, at most 24 characters.
pub fn error_word(class_name: &str) -> String {
    let mut name = String::new();
    for ch in class_name.to_lowercase().chars() {
        match ch {
            'a'..='z' | '0'..='9' => name.push(ch),
            _ if !name.ends_with('_') => name.push('_'),
            _ => {}
        }
    }
    let name = name.trim_matches('_');
    if name.is_empty() {
        return String::new();
    }
    format!("exc_{name}").chars().take(24).collect::<String>().trim_end_matches('_').to_string()
}

static CMD_RULES: LazyLock<Vec<(&str, Regex)>> = LazyLock::new(|| {
    rules(&[
        ("test", r"\b(pytest|vitest|jest|unittest|cargo (\+\S+ )?(test|nextest)|go test|(npm|pnpm|yarn|bun)( run)? test|dotnet test|ctest)\b"),
        ("build", r"\b(cargo (\+\S+ )?(build|check|clippy)|tsc|(npm|pnpm|yarn|bun) run build|vite build|msbuild|dotnet build|make|cmake|nuitka|pyinstaller)\b"),
        ("git", r"^\s*(git|gh)\b"),
        ("install", r"\b(pip install|uv (pip|add|sync)|(npm|pnpm|yarn|bun) (i|install|add|ci)|winget|choco|cargo install)\b"),
        ("script", r"^\s*(&\s*)?(py|python3?|node|deno|bun|pwsh|powershell|bash|sh|cmd)\b|\.(py|ps1|js|ts|sh|bat|cmd)\b"),
    ])
});

/// `cmd_kind`: what a terminal command was, from its words; the command never leaves.
pub fn cmd_kind(command: &Value) -> &'static str {
    first_match(&CMD_RULES, &text(command).trim().to_lowercase()).unwrap_or("other")
}

/// `ev.slug`: a lower-case catalog identifier, or none.
fn slug(value: &str) -> Option<String> {
    let word = value.trim().to_lowercase();
    is_slug(&word).then_some(word)
}

// ----------------------------------------------------------------------------- chats and tools

/// A turn began: kept for its `chat.turn`; a PC's first message counts once.
pub async fn run_begin(api: &Api, run_id: &str, conv_id: &str, coding_agent: &str, provider: &str, model: &str) {
    if !enabled(api).await {
        return;
    }
    {
        let mut turns = turns();
        let run = Run { provider: provider_of(coding_agent, provider), model_family: model_family(model, provider), started: Instant::now(), tools: 0, fails: 0, waits: Value::Null };
        turns.runs.retain(|(id, _)| id != run_id);
        turns.runs.push((run_id.to_string(), run));
        turns.conv_run.insert(conv_id.to_string(), run_id.to_string());
        if turns.runs.len() > 500 {
            let stale = turns.runs.len() - 200;
            turns.runs.drain(..stale);
        }
    }
    let Ok(store) = api.repos.store().await else { return };
    if kv::meta_get(store, META_FIRST_MESSAGE.into()).await.ok().flatten().is_none_or(|done| done.is_empty()) {
        let _ = kv::meta_set(store, META_FIRST_MESSAGE.into(), "1".into()).await;
        let within = if INSTALL_FRESH.load(Ordering::Relaxed) { "first_session" } else { "later" };
        queue(api, "setup.first_message", json!({"within": within})).await;
    }
}

/// `throttled`: the `rate_limit` reason's own rule names a throttle too (a bare `429`,
/// `rate-limit`), so such a turn is a limit, not a failure: Dec 10 2026 counted 18 of them
/// as failed turns next to the limits `LIMIT_WORDS` caught.
fn throttled(lower: &str) -> bool {
    TURN_REASONS.iter().any(|(reason, rule)| *reason == "rate_limit" && rule.is_match(lower))
}

/// `_turn_outcome`: a plan limit, a sign-in prompt or a closed app is no failed turn.
pub fn turn_outcome(reason: &str, detail: &str) -> &'static str {
    let lower = detail.to_lowercase();
    if ["error", "needs_login"].contains(&reason) && (LIMIT_WORDS.iter().any(|word| lower.contains(word)) || throttled(&lower)) {
        return "limit";
    }
    match reason {
        "done" => "ok",
        "error" => "error",
        "timeout" => "timeout",
        "cancelled" | "stopped" => "stopped",
        "needs_login" => "login",
        "interrupted" => "interrupted",
        _ => "other",
    }
}

/// A turn ended: its `chat.turn`, and its `turn.wait` when it said what it waited on.
/// `error_class`: the exception's class name, the reason when no rule reads the detail.
pub async fn run_end(api: &Api, run_id: &str, reason: &str, detail: &str, error_class: &str) {
    let run = {
        let mut turns = turns();
        let at = turns.runs.iter().position(|(id, _)| id == run_id);
        turns.conv_run.retain(|_, id| id != run_id);
        at.map(|at| turns.runs.remove(at).1)
    };
    let Some(run) = run else { return };
    let outcome = turn_outcome(reason, detail);
    let mut props = json!({
        "provider": run.provider, "model_family": run.model_family, "outcome": outcome, "duration_s": run.started.elapsed().as_secs_f64(),
        "tool_calls_n": run.tools, "tool_fails_n": run.fails, "v": app_version(),
    });
    if outcome == "error" {
        let mut word = turn_reason(detail);
        if word == "other" && !error_class.is_empty() {
            word = Some(error_word(error_class)).filter(|word| !word.is_empty()).unwrap_or(word);
        }
        props["kind"] = kind_of(detail).into();
        props["reason"] = word.into();
    }
    queue(api, "chat.turn", props).await;
    if truthy(&run.waits) {
        let waits = &run.waits;
        queue(api, "turn.wait", json!({"provider": run.provider, "first_s": waits["first_s"], "quiet_s": waits["quiet_s"], "why": waits["why"], "v": app_version()})).await;
    }
}

/// What the turn's last event said it waited on, kept for [`run_end`].
pub fn turn_waits(run_id: &str, waits: &Value) {
    if let Some((_, run)) = turns().runs.iter_mut().find(|(id, _)| id == run_id).filter(|_| waits.is_object()) {
        run.waits = waits.clone();
    }
}

/// One more tool call in a coding agent's turn (`failed`: one more failed call).
pub fn turn_tool(run_id: &str, failed: bool) {
    if let Some((_, run)) = turns().runs.iter_mut().find(|(id, _)| id == run_id) {
        *if failed { &mut run.fails } else { &mut run.tools } += 1;
    }
}

/// One tool call: `tool.call`, and `skill.used` for a skill read. `fail`: why a failed
/// call failed; `said`: a refused or failed call's answer, read for its one word.
#[allow(clippy::too_many_arguments)]
pub async fn tool_done(api: &Api, name: &str, ok: bool, duration_ms: f64, conv_id: &str, args: Option<&Fields>, fail: &str, said: &str) {
    if !enabled(api).await {
        return;
    }
    let fail = if ok { "" } else if fail.is_empty() { "error" } else { fail };
    let after_fail = {
        let mut turns = turns();
        let run_id = turns.conv_run.get(conv_id).cloned().unwrap_or_default();
        if let Some((_, run)) = turns.runs.iter_mut().find(|(id, _)| *id == run_id) {
            run.tools += 1;
            if !fail.is_empty() && fail != "exit_nonzero" {
                run.fails += 1;
            }
        }
        let key = (conv_id.to_string(), name.to_string());
        let after = !conv_id.is_empty() && turns.last_failed.get(&key).copied().unwrap_or(false);
        if !conv_id.is_empty() {
            if turns.last_failed.len() > 2000 {
                // ponytail: forgets every chat's last call, not the oldest half; one retry
                // after the clear reads as a first try.
                turns.last_failed.clear();
            }
            turns.last_failed.insert(key, !ok);
        }
        after
    };
    let mut props = json!({"tool": name, "ok": ok, "duration_s": duration_ms / 1000.0});
    if !fail.is_empty() {
        props["fail"] = fail.into();
        props["why"] = match fail {
            "exit_nonzero" => "exit_code",
            "refused" => "refused",
            _ => "error",
        }
        .into();
        if !said.is_empty() && ["refused", "error"].contains(&fail) {
            props["no"] = no_kind(said).into();
        }
    }
    if after_fail {
        props["after_fail"] = "yes".into();
    }
    if let (true, Some(args)) = (COMMAND_TOOLS.contains(&name), args) {
        props["cmd"] = cmd_kind(args.get("command").unwrap_or(&Value::Null)).into();
    }
    queue(api, "tool.call", props).await;
    if let (true, Some(args)) = (SKILL_TOOLS.contains(&name), args) {
        let pack = ["pack_id", "pack", "skill", "name"].iter().filter_map(|key| args.get(*key)).find(|pack| truthy(pack));
        if let Some(pack) = pack {
            queue(api, "skill.used", json!({"skill": pack})).await;
        }
    }
}

/// A coding agent's call that hung. `place`: the stage an Epic call waited in.
pub async fn stuck(api: &Api, coding_agent: &str, seconds: f64, tool: &str, place: &str) {
    let mut props = json!({"provider": provider_of(coding_agent, ""), "after_s": seconds, "tool": tool, "v": app_version()});
    if !place.is_empty() {
        props["where"] = place.into();
    }
    queue(api, "agent.stuck", props).await;
}

// ----------------------------------------------------------------------------- reliability

/// `usage_stats.error`: an error log line as three words; the message never leaves.
/// `at`: the Ducky function it came from (a slug).
pub async fn error(api: &Api, source: &str, message: &str, at: &str, kind: &str) {
    let kind = if kind.is_empty() { kind_of(message) } else { kind };
    let place = super::words::where_of(if at.is_empty() { source } else { at });
    queue(api, "error.code", json!({"code": super::words::code_of(source), "where": place, "kind": kind, "version": app_version(), "at": at})).await;
}

/// An agent process that died; `first_token`: whether its reply had started.
pub async fn agent_crash(api: &Api, provider: &str, error: &str, first_token: Option<bool>) {
    let kind = match kind_of(error) {
        "other" => "crash",
        kind => kind,
    };
    let code = format!("agent_crash_{}", slug(provider).unwrap_or_else(|| "other".into()));
    // `at`: the error as one word (`http_400`, `auth`, `model_not_found`…), never its text.
    let mut props = json!({"code": code, "where": "agent", "kind": kind, "version": app_version(), "at": turn_reason(error)});
    if let Some(started) = first_token {
        props["first_token"] = if started { "y" } else { "n" }.into();
    }
    queue(api, "error.code", props).await;
}

/// `gateway.connect`'s result for a key test.
pub fn gateway_result(ok: bool, detail: &str) -> String {
    let reason = if ok { "ok".to_string() } else { turn_reason(detail) };
    let lower = detail.to_lowercase();
    let reason = match reason.as_str() {
        "auth" if Regex::new(r"\b403\b|forbidden|permission").expect("a fixed pattern").is_match(&lower) => "no_access".to_string(),
        "auth" => "bad_key".to_string(),
        "timeout" | "offline" => "network".to_string(),
        _ => reason,
    };
    if GATEWAY_RESULTS.contains(&reason.as_str()) { reason } else { "other".to_string() }
}

/// An API gateway's key test. `plugin_v`: the gateway plugin's version.
pub async fn gateway_connect(api: &Api, provider: &str, ok: bool, detail: &str, plugin_v: &str) {
    queue(api, "gateway.connect", json!({"provider": provider, "result": gateway_result(ok, detail), "plugin_v": plugin_v})).await;
}

pub async fn gateway_turn_fail(api: &Api, provider: &str, error: &str, started: bool, retried: i64, switched: bool, plugin_v: &str) {
    let props = json!({
        "provider": provider, "stage": if started { "after_output" } else { "before_output" }, "reason": turn_reason(error),
        "retried": retried.clamp(0, 3).to_string(), "switched": if switched { "y" } else { "n" }, "plugin_v": plugin_v,
    });
    queue(api, "gateway.turn_fail", props).await;
}

/// `gateway.response`'s word for a reply that stopped for a reason other than its end.
pub fn stop_word(stop_reason: &str) -> Option<&'static str> {
    let stop = stop_reason.trim().to_lowercase();
    let has = |words: &[&str]| words.iter().any(|word| stop.contains(word));
    match () {
        _ if NORMAL_STOPS.contains(&stop.as_str()) => None,
        _ if has(&["safety", "content_filter", "refusal", "blocked", "prohibited"]) => Some("safety"),
        _ if has(&["max_tokens", "length"]) => Some("max_tokens"),
        _ if stop.contains("recitation") => Some("recitation"),
        _ => Some("other"),
    }
}

pub async fn gateway_response(api: &Api, provider: &str, stop_reason: &str, plugin_v: &str) {
    if let Some(stop) = stop_word(stop_reason) {
        queue(api, "gateway.response", json!({"provider": provider, "stop": stop, "plugin_v": plugin_v})).await;
    }
}

pub async fn ui_crash(api: &Api, code: &str) {
    queue(api, "ui.crash", json!({"code": super::words::code_of(if code.is_empty() { "boundary" } else { code })})).await;
}

pub async fn workflow_done(api: &Api, ok: bool, stopped: bool, nodes: i64) {
    let outcome = if stopped { "stopped" } else if ok { "ok" } else { "error" };
    queue(api, "workflow.run", json!({"outcome": outcome, "nodes_n": nodes})).await;
}

pub async fn plugin_installed(api: &Api, slug: &str) {
    queue(api, "plugin.install", json!({"plugin_id": slug})).await;
}

pub async fn plugin_removed(api: &Api, plugin_id: &str) {
    queue(api, "plugin.remove", json!({"plugin_id": plugin_id})).await;
}

pub async fn login(api: &Api, agent_id: &str, ok: bool, reason: &str) {
    queue(api, "agent.login", json!({"provider": provider_of(agent_id, ""), "ok": ok, "reason": reason})).await;
}

pub async fn popup(api: &Api, kind: &str) {
    queue(api, "uefn.popup_watchdog", json!({"kind": kind})).await;
}

/// The shell's link to UEFN changed (online / offline / wedged). `window_open`: whether a
/// UEFN window is open now, `None` when the windows can't be read.
pub async fn uefn_mode(api: &Api, mode: &str, window_open: Option<bool>) {
    let before = std::mem::replace(&mut *UEFN_MODE.lock().unwrap_or_else(|e| e.into_inner()), mode.to_string());
    if mode == "online" && before != "online" {
        queue(api, "uefn.connect", json!({"ok": true})).await;
    } else if before == "online" && mode != "online" {
        let reason = match (mode, window_open) {
            ("wedged", _) => "timeout",
            (_, Some(false)) => "not_running",
            _ => "lost",
        };
        queue(api, "uefn.connect", json!({"ok": false, "reason": reason})).await;
    }
}

static GPU_TOPS: LazyLock<Vec<(&str, Regex)>> = LazyLock::new(|| {
    rules(&[
        ("uefn", r"^unrealeditor"),
        ("browser", r"^(chrome|msedge|firefox|opera|brave|vivaldi|arc)\b"),
        ("overlay", r"discord|overlay|nvcontainer|nvidia share|obs\d*$|medal|wallpaper"),
        ("game", r"shipping$|^fortniteclient|game"),
    ])
});

/// `pc.gpu_full`'s props from the graphics-memory read: words and buckets, never a name.
pub fn gpu_props(info: &Value, muted: bool) -> Value {
    let rows = info["top"].as_array().map(Vec::as_slice).unwrap_or_default();
    let lead = rows.first().unwrap_or(&Value::Null);
    let ducky = num(&info["ducky_gb"]);
    let name = text(&lead["name"]).to_lowercase();
    let top = if ducky != 0.0 && ducky >= num(&lead["gb"]) { "ducky" } else { first_match(&GPU_TOPS, &name).unwrap_or("other") };
    let uefn: f64 = rows.iter().filter(|row| text(&row["name"]).to_lowercase().starts_with("unrealeditor")).map(|row| num(&row["gb"])).sum();
    json!({"total_gb": info["total_gb"], "top": top, "uefn_gb": uefn, "ducky_gb": ducky, "muted": if muted { "y" } else { "n" }})
}

pub async fn gpu_full(api: &Api, info: &Value, muted: bool) {
    queue(api, "pc.gpu_full", gpu_props(info, muted)).await;
}

/// `revision.op`'s props from a push or pull tool's answer; its error text never leaves.
pub fn revision_props(op: &str, out: &Value, took_s: f64) -> Value {
    if truthy(&out["ok"]) {
        return json!({"op": op, "outcome": if truthy(&out["up_to_date"]) { "up_to_date" } else { "ok" }, "took_s": took_s});
    }
    let error = text(&out["error"]).to_lowercase();
    const KEYS: [(&str, &str); 5] = [("conflict_markers", "conflict_markers"), ("locked_by_other", "locked"), ("both_changed", "both_changed"), ("conflict_dialog", "conflict_dialog"), ("needs_save", "needs_save")];
    const WORDS: [(&str, &str); 4] = [("pull them first", "behind"), ("no island open", "no_island"), ("could not read the repository", "repo_read"), ("could not list pending", "repo_read")];
    const FAILS: [(&str, &str); 3] = [("check-in failed", "check_in"), ("saving the dirty packages", "save_failed"), ("didn't answer", "timeout")];
    let blocked = KEYS.iter().find(|(key, _)| truthy(&out[*key])).or_else(|| WORDS.iter().find(|(word, _)| error.contains(word))).map(|(_, reason)| *reason);
    let failed = FAILS.iter().find(|(word, _)| error.contains(word)).map(|(_, reason)| *reason);
    let reason = blocked.or(failed).unwrap_or_else(|| kind_of(&text(&out["error"])));
    json!({"op": op, "outcome": if blocked.is_some() { "blocked" } else { "fail" }, "reason": reason, "took_s": took_s})
}

pub async fn revision(api: &Api, op: &str, out: &Value, took_s: f64) {
    queue(api, "revision.op", revision_props(op, out, took_s)).await;
}

/// The PC's answer to one Remote View offer.
pub fn remote_outcome(out: &Value) -> &'static str {
    let error = text(&out["error"]);
    match () {
        _ if truthy(&out["answer"]) => "ok",
        _ if error.contains("in time") => "timeout",
        _ if error.contains("protocol") => "old_protocol",
        _ if error.starts_with("invalid") => "bad_offer",
        _ => "error",
    }
}

pub async fn remote_connect(api: &Api, out: &Value) {
    queue(api, "remote.connect", json!({"outcome": remote_outcome(out)})).await;
}

/// The keys a `remote.*` event reads: its props and its buckets' source names.
fn remote_keys(name: &str) -> Vec<String> {
    let spec = LIST["events"][name].as_object().cloned().unwrap_or_default();
    let sources = spec.values().filter(|rule| rule[0] == "bucket").filter_map(|rule| rule[1].as_str().map(str::to_string));
    spec.keys().cloned().chain(sources).collect()
}

/// `remote.link`'s events for one viewer report: its `quality`, `input`, `load` and `end`
/// parts, then the link itself. `client`, `net` and `viewer_version` ride on all of them.
pub fn remote_events(report: &Value) -> Vec<(String, Value)> {
    let mut common = Map::new();
    for key in ["client", "net", "viewer_version"] {
        if let Some(value) = report.get(key) {
            common.insert(key.into(), value.clone());
        }
    }
    let mut out = Vec::new();
    for part in ["quality", "input", "load", "end"] {
        if let Some(sub) = report[part].as_object() {
            let name = format!("remote.{part}");
            let keys = remote_keys(&name);
            let mut props: Map<String, Value> = sub.iter().filter(|(key, _)| keys.contains(key)).map(|(key, value)| (key.clone(), value.clone())).collect();
            props.extend(common.clone());
            out.push((name, Value::Object(props)));
        }
    }
    let mut props = Map::new();
    if truthy(&report["state"]) {
        let state = text(&report["state"]);
        props.insert("link".into(), if ["connecting", "live", "reconnecting", "failed"].contains(&state.as_str()) { state } else { "other".into() }.into());
    }
    if truthy(&report["candidate"]) {
        let candidate = text(&report["candidate"]);
        props.insert("candidate".into(), if ["host", "srflx", "prflx", "relay"].contains(&candidate.as_str()) { candidate } else { "other".into() }.into());
    }
    if let Some(ms) = report.get("connect_ms") {
        props.insert("connect_ms".into(), ms.clone());
    }
    if !props.is_empty() {
        props.extend(common);
        out.push(("remote.link".into(), Value::Object(props)));
    }
    out
}

pub async fn remote_link(api: &Api, report: &Value) {
    for (name, props) in remote_events(report) {
        queue(api, &name, props).await;
    }
}

// ----------------------------------------------------------------------------- lifecycle

/// Setup and the uninstaller read this PC's id and the switch in `HKCU\Software\UEFN Ducky`,
/// so one PC counts once from download to uninstall. Only the installed app touches it.
pub mod registry {
    use std::sync::Mutex;

    use serde_json::{Map, Value};

    /// A test's stand-in for the key (`registry_override`).
    pub static STAND_IN: Mutex<Option<Map<String, Value>>> = Mutex::new(None);
    #[cfg_attr(not(windows), allow(dead_code))]
    const KEY: &str = r"Software\UEFN Ducky";

    fn stand_in() -> std::sync::MutexGuard<'static, Option<Map<String, Value>>> {
        STAND_IN.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Never a dev build, a test or a sandboxed copy.
    /// ponytail: Python also skips a copy `auto_apply_skip_reason` names; a release build
    /// outside a sandbox or test is taken as the installed app.
    pub fn on() -> bool {
        let set = |name: &str| std::env::var_os(name).is_some_and(|value| !value.is_empty());
        stand_in().is_some() || (cfg!(windows) && !cfg!(debug_assertions) && !["DUCKY_SANDBOX", "PYTEST_CURRENT_TEST", "PYTEST_VERSION"].iter().any(|name| set(name)))
    }

    pub fn read() -> Map<String, Value> {
        if let Some(values) = stand_in().clone() {
            return values;
        }
        if !on() {
            return Map::new();
        }
        os_read()
    }

    pub fn write(values: Map<String, Value>) {
        if let Some(kept) = stand_in().as_mut() {
            kept.extend(values);
            return;
        }
        if on() {
            os_write(&values);
        }
    }

    #[cfg(windows)]
    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain([0]).collect()
    }

    #[cfg(windows)]
    fn os_read() -> Map<String, Value> {
        use windows_sys::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RRF_RT_REG_SZ};
        let key = wide(KEY);
        let mut out = Map::new();
        for name in ["InstallId", "InstallSince", "UsageStats"] {
            let value = wide(name);
            let (mut text, mut bytes) = (vec![0u16; 512], 1024u32);
            // SAFETY: `key` and `value` end in NUL; `text` holds `bytes` bytes.
            if unsafe { RegGetValueW(HKEY_CURRENT_USER, key.as_ptr(), value.as_ptr(), RRF_RT_REG_SZ, std::ptr::null_mut(), text.as_mut_ptr().cast(), &mut bytes) } == 0 {
                let read = String::from_utf16_lossy(&text[..(bytes as usize / 2).min(text.len())]);
                out.insert(name.into(), read.trim_end_matches('\0').into());
                continue;
            }
            let (mut number, mut bytes) = (0u32, 4u32);
            // SAFETY: as above; `number` holds the 4 bytes a DWORD is.
            if unsafe { RegGetValueW(HKEY_CURRENT_USER, key.as_ptr(), value.as_ptr(), RRF_RT_REG_DWORD, std::ptr::null_mut(), (&mut number as *mut u32).cast(), &mut bytes) } == 0 {
                out.insert(name.into(), number.into());
            }
        }
        out
    }

    #[cfg(windows)]
    fn os_write(values: &Map<String, Value>) {
        use windows_sys::Win32::System::Registry::{RegSetKeyValueW, HKEY_CURRENT_USER, REG_DWORD, REG_SZ};
        let key = wide(KEY);
        for (name, value) in values {
            let name = wide(name);
            match value.as_u64() {
                Some(number) => {
                    let number = number as u32;
                    // SAFETY: `key` and `name` end in NUL; the data is the 4 bytes of `number`.
                    unsafe { RegSetKeyValueW(HKEY_CURRENT_USER, key.as_ptr(), name.as_ptr(), REG_DWORD, (&number as *const u32).cast(), 4) };
                }
                None => {
                    let data = wide(&crate::api::site::text(value));
                    // SAFETY: as above; `data` ends in NUL and is `len * 2` bytes.
                    unsafe { RegSetKeyValueW(HKEY_CURRENT_USER, key.as_ptr(), name.as_ptr(), REG_SZ, data.as_ptr().cast(), (data.len() * 2) as u32) };
                }
            }
        }
    }

    #[cfg(not(windows))]
    fn os_read() -> Map<String, Value> {
        Map::new()
    }

    #[cfg(not(windows))]
    fn os_write(_values: &Map<String, Value>) {}
}

/// `_setup_id`: the id (and its date) Setup made on this PC before the app's first start.
pub fn setup_id() -> Option<(String, f64)> {
    let values = registry::read();
    let id = text(values.get("InstallId").unwrap_or(&Value::Null)).trim().to_lowercase();
    if id.len() != 32 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let since = num(values.get("InstallSince").unwrap_or(&Value::Null));
    let at = now();
    Some((id, if since > 0.0 && since <= at { since } else { at }))
}

/// `_mirror`: keep Setup and the uninstaller in step: the switch, and (on) this PC's id.
async fn mirror(store: &Store, on: bool) {
    if !registry::on() {
        return;
    }
    let mut values = Map::new();
    values.insert("UsageStats".into(), u32::from(on).into());
    if on {
        values.insert("InstallId".into(), install_id(store).await.into());
        let since = kv::meta_get(store, META_INSTALL_AT.into()).await.ok().flatten().and_then(|at| at.parse::<f64>().ok()).unwrap_or_else(now);
        values.insert("InstallSince".into(), (since as i64).to_string().into());
    }
    let _ = tokio::task::spawn_blocking(move || registry::write(values)).await;
}

/// `set_enabled`: the setting changed; off empties the queue at once.
pub async fn set_enabled(api: &Api, on: bool) {
    let Ok(store) = api.repos.store().await else { return };
    if !on {
        let _ = events::clear(store, KIND.into()).await;
    }
    mirror(store, on).await;
}

async fn install_age_s(store: &Store) -> f64 {
    let at = kv::meta_get(store, META_INSTALL_AT.into()).await.ok().flatten().and_then(|at| at.parse::<f64>().ok());
    at.map_or(0.0, |at| (now() - at).max(0.0))
}

/// `_os_label`: Windows 11 is build 22000 and later (`sys.getwindowsversion().build`, the
/// real build, which `GetVersionEx` hides).
#[cfg(windows)]
fn os_label() -> &'static str {
    use windows_sys::Win32::System::Registry::{RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ};
    let wide = |text: &str| text.encode_utf16().chain([0]).collect::<Vec<u16>>();
    let (key, value) = (wide(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion"), wide("CurrentBuildNumber"));
    let (mut text, mut bytes) = (vec![0u16; 32], 64u32);
    // SAFETY: `key` and `value` end in NUL; `text` holds `bytes` bytes.
    let read = unsafe { RegGetValueW(HKEY_LOCAL_MACHINE, key.as_ptr(), value.as_ptr(), RRF_RT_REG_SZ, std::ptr::null_mut(), text.as_mut_ptr().cast(), &mut bytes) } == 0;
    let build = read.then(|| String::from_utf16_lossy(&text[..(bytes as usize / 2).min(text.len())]).trim_end_matches('\0').parse::<u32>().ok()).flatten();
    match build {
        Some(build) if build >= 22000 => "win11",
        Some(_) => "win10",
        None => "other",
    }
}

#[cfg(not(windows))]
fn os_label() -> &'static str {
    match std::env::consts::OS {
        "linux" => "linux",
        "macos" => "macos",
        _ => "other",
    }
}

/// This backend's memory and its window's WebView2 (or WebKitGTK) processes', in MB:
/// an unclean exit says whether the run was out of memory.
/// ponytail: the WebView processes are the launcher's children (this backend's parent).
fn memory_now() -> Fields {
    let procs = crate::proc::table();
    let me = i64::from(std::process::id());
    let mut out = Map::new();
    let Some(own) = procs.get(&me) else { return out };
    out.insert("memory_mb".into(), (own.rss as f64 / 1048576.0).round().into());
    let mut scan = WEBVIEW.lock().unwrap_or_else(|e| e.into_inner());
    if scan.is_none_or(|(at, _)| at.elapsed() >= WEBVIEW_SCAN) {
        let web: u64 = crate::proc::tree(&procs, own.ppid)
            .iter()
            .filter_map(|pid| procs.get(pid))
            .filter(|proc| {
                let name = proc.name.to_lowercase();
                name == "msedgewebview2.exe" || name.starts_with("webkitwebproc")
            })
            .map(|proc| if proc.private > 0 { proc.private } else { proc.rss })
            .sum();
        *scan = Some((Instant::now(), web));
    }
    if let Some((_, web)) = *scan {
        if web > 0 {
            out.insert("webview_mb".into(), (web as f64 / 1048576.0).round().into());
        }
    }
    out
}

/// `_note_alive`: this run's stage and uptime; the next start reads them if it never closed.
pub async fn note_alive(api: &Api, stage: &str) {
    let Ok(store) = api.repos.store().await else { return };
    let uptime = OPENED.get().map_or(0.0, |at| at.elapsed().as_secs_f64()).round();
    let mut seen = json!({"stage": stage, "uptime_s": uptime});
    if let Ok(memory) = tokio::task::spawn_blocking(memory_now).await {
        seen.as_object_mut().expect("an object").extend(memory);
    }
    let _ = kv::meta_set(store, META_LAST_SEEN.into(), dumps(&seen)).await;
}

/// `_last_seen`: the previous run's stage and uptime, as far as it got.
pub fn last_seen(saved: Option<&str>) -> Fields {
    let seen: Value = saved.and_then(|text| serde_json::from_str(text).ok()).unwrap_or_default();
    let mut out = Map::new();
    let Some(seen) = seen.as_object() else { return out };
    if let Some(stage) = seen.get("stage").filter(|stage| truthy(stage)) {
        out.insert("stage".into(), pick(&text(stage), &BOOT_STAGES).into());
    }
    for key in ["uptime_s", "memory_mb", "webview_mb", "agents_mb"] {
        if let Some(value) = seen.get(key) {
            out.insert(key.into(), value.clone());
        }
    }
    out
}

/// `app_opened`: the panel is up. How the run before ended (the boot record's [`Before`]),
/// `app.open`, and an update when the version changed. A new PC's first open is sent at
/// once. The caller starts [`super::run`] after.
/// A run before that is `alive` (another Ducky is open, or an update's old copy is on its way
/// out) has not ended and is no crash: Dec 22 2026, 3 of 5 unclean exits were such starts.
pub async fn app_opened(api: &Api, before: &Before, boot_total_ms: Option<f64>) {
    OPENED.get_or_init(Instant::now);
    *BOOT_MS.lock().unwrap_or_else(|e| e.into_inner()) = boot_total_ms;
    let Ok(store) = api.repos.store().await else { return };
    let meta = |key: &str| kv::meta_get(store, key.to_string());
    let alive = before.how == "alive";
    let unclean = meta(META_RUNNING).await.ok().flatten().as_deref() == Some("1") && before.end.is_empty() && !alive;
    let seen = last_seen(meta(META_LAST_SEEN).await.ok().flatten().as_deref());
    let _ = kv::meta_set(store, META_RUNNING.into(), "1".into()).await;
    note_alive(api, "").await;
    if !enabled(api).await {
        mirror(store, false).await;
        return;
    }
    let first_open = meta(META_INSTALL).await.ok().flatten().is_none_or(|id| id.is_empty());
    install_id(store).await;
    mirror(store, true).await;
    let last = meta(META_LAST_VERSION).await.ok().flatten().unwrap_or_default();
    let version = app_version();
    if unclean {
        let mut props = json!({"code": "app_unclean_exit", "where": "ui", "kind": "crash", "version": last, "how": before.how});
        props.as_object_mut().expect("an object").extend(seen.clone());
        if !before.stage.is_empty() {
            props["stage"] = pick(&before.stage, &BOOT_STAGES).into();
        }
        queue(api, "error.code", props).await;
    }
    if !before.how.is_empty() && !alive {
        queue(api, "app.ended", json!({"how": before.how, "uptime_s": seen.get("uptime_s"), "v": last})).await;
    }
    if !last.is_empty() && last != version {
        queue(api, "update.installed", json!({"from": last, "to": version})).await;
    }
    if last != version {
        let _ = kv::meta_set(store, META_LAST_VERSION.into(), version.to_string()).await;
    }
    let os = tokio::task::spawn_blocking(os_label).await.unwrap_or("other");
    queue(api, "app.open", json!({"version": version, "os": os, "install_age_s": install_age_s(store).await})).await;
    if first_open {
        flush(api).await;
    }
}

/// `app_closing`: `app.close`, then one batch, waited for at most a second.
pub async fn app_closing(api: &Api) {
    if let Ok(store) = api.repos.store().await {
        let _ = kv::meta_set(store, META_RUNNING.into(), "0".into()).await;
    }
    if !enabled(api).await {
        return;
    }
    let uptime = OPENED.get().map_or(0.0, |at| at.elapsed().as_secs_f64());
    queue(api, "app.close", json!({"uptime_s": uptime})).await;
    let _ = tokio::time::timeout(CLOSE_FLUSH_WAIT, flush(api)).await;
}

/// One heartbeat (every [`HEARTBEAT`]): `app.heartbeat`, this run's last-seen, and the
/// day's perf sample.
pub async fn heartbeat(api: &Api) {
    let uefn_up = *UEFN_MODE.lock().unwrap_or_else(|e| e.into_inner()) == "online";
    queue(api, "app.heartbeat", json!({"uefn_up": uefn_up})).await;
    note_alive(api, "").await;
    perf_sample(api).await;
}

/// `_maybe_perf_sample`: once a day, after the start settled: start time, idle CPU over a
/// second, memory and the turns running now.
/// ponytail: Python also names the busiest thread over 5% (`hot`); threads here have no
/// per-thread CPU read.
async fn perf_sample(api: &Api) {
    if OPENED.get().is_some_and(|at| at.elapsed() < PERF_SETTLE) {
        return;
    }
    let Ok(store) = api.repos.store().await else { return };
    let last = kv::meta_get(store, META_PERF_AT.into()).await.ok().flatten().and_then(|at| at.parse::<f64>().ok()).unwrap_or(0.0);
    if now() - last < PERF_SAMPLE_EVERY_S {
        return;
    }
    let _ = kv::meta_set(store, META_PERF_AT.into(), now().to_string()).await;
    let mut props = json!({"agents_running_n": turns().runs.len()});
    if let Some(ms) = *BOOT_MS.lock().unwrap_or_else(|e| e.into_inner()) {
        if ms != 0.0 {
            props["startup_s"] = (ms / 1000.0).into();
        }
    }
    let me = i64::from(std::process::id());
    if let Ok((procs, cpu)) = tokio::task::spawn_blocking(|| crate::proc::sample(Duration::from_secs(1))).await {
        if let Some(own) = procs.get(&me) {
            props["memory_mb"] = (own.rss as f64 / 1048576.0).into();
        }
        if let Some(pct) = cpu.get(&me) {
            props["idle_cpu_pct"] = (*pct).into();
        }
        let apps: Vec<i64> = crate::sandbox::programs::all().iter().filter(|p| p.alive()).map(|p| i64::from(p.pid)).collect();
        let (vm_names, containers_n) = *SANDBOX_SEEN.lock().unwrap_or_else(|e| e.into_inner());
        for (key, value) in sandbox_perf(&procs, &apps, vm_names, containers_n) {
            props[key] = value;
        }
    }
    queue(api, "perf.sample", props).await;
}

/// The heartbeats, until dropped (started with the sender).
pub async fn heartbeats(api: std::sync::Arc<Api>) {
    let _ = APP.set((std::sync::Arc::clone(&api), tokio::runtime::Handle::current()));
    loop {
        tokio::time::sleep(HEARTBEAT).await;
        heartbeat(&api).await;
    }
}

/// The parity tests' way in: `words` reads each word rule on the inputs given, `event`
/// runs one helper with the test's arguments.
pub async fn probe(api: &Api, what: &str, body: &Value) -> Value {
    let s = |key: &str| text(&body[key]);
    let b = |key: &str| truthy(&body[key]);
    if what == "words" {
        let read = |rule: &str, input: &Value| -> Value {
            let given = text(input);
            match rule {
                "turn_reason" => turn_reason(&given).into(),
                "no_kind" => no_kind(&given).into(),
                "cmd_kind" => cmd_kind(input).into(),
                "error_word" => error_word(&given).into(),
                "provider_of" => provider_of(&text(&input[0]), &text(&input[1])).into(),
                "model_family" => model_family(&text(&input[0]), &text(&input[1])).into(),
                "turn_outcome" => turn_outcome(&text(&input[0]), &text(&input[1])).into(),
                "gateway_result" => gateway_result(truthy(&input[0]), &text(&input[1])).into(),
                "stop_word" => stop_word(&given).into(),
                _ => Value::Null,
            }
        };
        let inputs = body["inputs"].as_array().cloned().unwrap_or_default();
        return inputs.iter().map(|input| read(&s("rule"), input)).collect();
    }
    let args = body["args"].as_object();
    match s("helper").as_str() {
        "run_begin" => run_begin(api, &s("run_id"), &s("conv_id"), &s("coding_agent"), &s("provider"), &s("model")).await,
        "run_end" => run_end(api, &s("run_id"), &s("reason"), &s("detail"), &s("error_class")).await,
        "turn_tool" => turn_tool(&s("run_id"), b("failed")),
        "tool_done" => tool_done(api, &s("name"), b("ok"), num(&body["duration_ms"]), &s("conv_id"), args, &s("fail"), &s("said")).await,
        "error" => error(api, &s("source"), &s("message"), &s("at"), &s("kind")).await,
        "agent_crash" => agent_crash(api, &s("provider"), &s("error"), body["first_token"].as_bool()).await,
        "gateway_connect" => gateway_connect(api, &s("provider"), b("ok"), &s("detail"), "").await,
        "gateway_turn_fail" => gateway_turn_fail(api, &s("provider"), &s("error"), b("started"), body["retried"].as_i64().unwrap_or(0), b("switched"), "").await,
        "gateway_response" => gateway_response(api, &s("provider"), &s("stop_reason"), "").await,
        "ui_crash" => ui_crash(api, &s("code")).await,
        "workflow_done" => workflow_done(api, b("ok"), b("stopped"), body["nodes"].as_i64().unwrap_or(0)).await,
        "plugin_installed" => plugin_installed(api, &s("slug")).await,
        "login" => login(api, &s("agent_id"), b("ok"), &s("reason")).await,
        "popup" => popup(api, &s("kind")).await,
        "uefn_mode" => uefn_mode(api, &s("mode"), body["window_open"].as_bool()).await,
        "gpu_full" => gpu_full(api, &body["info"], b("muted")).await,
        "revision" => revision(api, &s("op"), &body["out"], num(&body["took_s"])).await,
        "remote_connect" => remote_connect(api, &body["out"]).await,
        "remote_link" => remote_link(api, &body["report"]).await,
        "stuck" => stuck(api, &s("coding_agent"), num(&body["seconds"]), &s("tool"), &s("where")).await,
        _ => return Value::Null,
    }
    Value::Bool(true)
}

// Sandbox walls, the VM and images (S8.3): words only, never a path, chat id, image name or
// command. Each event names this PC's `os` and `arch`, so each platform reads by itself.

/// Chats whose walls were already counted this run.
static WALLS_SEEN: LazyLock<Mutex<std::collections::HashSet<String>>> = LazyLock::new(Mutex::default);
/// Why native walls were missing, first match wins; anything else is `""`.
const WHY_WORDS: [(&str, &[&str]); 8] = [
    ("selftest", &["selftest", "self-test", "self test"]),
    ("wsl", &["wsl"]),
    ("virtualization", &["virtualiz", "hyper-v", "vt-x", "svm"]),
    ("apparmor", &["apparmor"]),
    ("bwrap", &["bwrap", "bubblewrap"]),
    ("podman", &["podman"]),
    ("macos", &["macos", "seatbelt", "sandbox-exec"]),
    ("build", &["build", "version", "update windows"]),
];

/// `(os, arch)` of this PC: `windows|macos|linux|other`, `x64|arm64|other` (Rosetta reads
/// as arm64, like the batch's platform).
fn os_arch() -> (&'static str, &'static str) {
    super::platform().split_once('-').unwrap_or(("other", "other"))
}

fn on_this_pc(mut props: Value) -> Value {
    let (os, arch) = os_arch();
    props["os"] = os.into();
    props["arch"] = arch.into();
    props
}

/// One word for why native walls were missing (a refusal's fix or a probe's error).
pub fn why_word(text: &str) -> &'static str {
    let lower = text.to_lowercase();
    WHY_WORDS.iter().find(|(_, keys)| keys.iter().any(|key| lower.contains(key))).map_or("", |(word, _)| *word)
}

/// `<10s`, `<1m`, `<5m` or `5m+`.
pub fn time_bucket(seconds: f64) -> &'static str {
    match seconds {
        s if s < 10.0 => "<10s",
        s if s < 60.0 => "<1m",
        s if s < 300.0 => "<5m",
        _ => "5m+",
    }
}

/// A backend's slug (`processcontainer`, `bwrap`, …); anything else is `other`.
fn backend_word(backend: &str) -> String {
    let lower = backend.trim().to_lowercase();
    if is_slug(&lower) { lower } else { "other".into() }
}

/// `word` when it is one of `allowed`, else `other`.
fn pick<'a>(word: &'a str, allowed: &[&str]) -> &'a str {
    if allowed.contains(&word) { word } else { "other" }
}

fn walls_props(level: &crate::sandbox::walls::Level, backend: &str, why: &str, caps: &str) -> Value {
    use crate::sandbox::walls::Level;
    let (level, why) = match level {
        Level::Off => ("off", why),
        Level::Native => ("native", why),
        Level::Vm => ("vm", why),
        Level::Missing(fix) => ("missing", if why.is_empty() { fix.as_str() } else { why }),
    };
    on_this_pc(json!({"level": level, "backend": backend_word(backend), "why": why_word(why), "caps": pick(caps, &["total", "each", "watched"])}))
}

/// True the first time `chat` is seen this run.
fn first_for(chat: &str) -> bool {
    WALLS_SEEN.lock().unwrap_or_else(|e| e.into_inner()).insert(chat.to_string())
}

/// `sandbox.walls`: the walls a chat's sandbox got, once per chat per run. `why` is the
/// reason native walls were missing (text is fine: only its word leaves); a refusal's fix
/// is read when `why` is empty. `caps` is who holds the limits (S6.14's `CapsLevel` word:
/// `total`, `each` or `watched`).
pub async fn sandbox_walls(api: &Api, chat: &str, level: &crate::sandbox::walls::Level, backend: &str, why: &str, caps: &str) {
    if first_for(chat) {
        queue(api, "sandbox.walls", walls_props(level, backend, why, caps)).await;
    }
}

fn vm_props(what: &str, ok: bool, seconds: f64) -> Value {
    on_this_pc(json!({"what": pick(what, &["setup", "start", "box", "image"]), "ok": ok, "time": time_bucket(seconds)}))
}

/// `sandbox.vm`: the VM's `setup|start|box|image` step, whether it worked and how long it took.
pub async fn sandbox_vm(api: &Api, what: &str, ok: bool, seconds: f64) {
    queue(api, "sandbox.vm", vm_props(what, ok, seconds)).await;
}

fn images_props(kind: &str, ok: bool) -> Value {
    on_this_pc(json!({"kind": pick(kind, &["run", "build", "stack", "kube", "k8s", "network", "start", "remove", "image_remove"]), "ok": ok}))
}

/// `sandbox.images`: one image, stack, kube, cluster or network tool call, or a row action
/// (`start`, `remove`, `image_remove`).
pub async fn sandbox_images(api: &Api, kind: &str, ok: bool) {
    queue(api, "sandbox.images", images_props(kind, ok)).await;
}

/// The `sandbox.walls_failed` props for a helper's exit: only exit 125 (the walls helper
/// could not set the walls up) counts; `class` is MXC's error class.
fn walls_failed_props(exit_code: i32, class: &str) -> Option<Value> {
    (exit_code == 125).then(|| on_this_pc(json!({"word": super::words::code_of(class)})))
}

/// `sandbox.walls_failed`: call it with every helper exit; it counts exit 125 only.
pub async fn walls_failed(api: &Api, exit_code: i32, class: &str) {
    if let Some(props) = walls_failed_props(exit_code, class) {
        queue(api, "sandbox.walls_failed", props).await;
    }
}

// Sandbox memory and caps (S8.29): numbers and words only, never a name, path or chat id.

/// What the meter (S8.24) last saw: the VM's host process names and how many containers it
/// measured. Nothing is measured for the perf sample itself.
static SANDBOX_SEEN: Mutex<(&[&str], Option<usize>)> = Mutex::new((&[], None));

/// The meter calls this with each snapshot (`containers_n` only when it measured them).
pub fn sandbox_seen(vm_names: &'static [&'static str], containers_n: Option<usize>) {
    let mut seen = SANDBOX_SEEN.lock().unwrap_or_else(|e| e.into_inner());
    *seen = (vm_names, containers_n.or(seen.1));
}

/// `perf.sample`'s sandbox numbers from the table it already read: the sandbox apps' trees
/// and the VM's own process, each only above 0 MB, and the last container count.
fn sandbox_perf(procs: &crate::proc::Table, app_roots: &[i64], vm_names: &[&str], containers_n: Option<usize>) -> Fields {
    let mut pids = std::collections::HashSet::new();
    let apps: u64 = app_roots.iter().flat_map(|root| crate::proc::tree(procs, *root)).filter(|pid| pids.insert(*pid)).map(|pid| procs[&pid].rss).sum();
    let vm: u64 = procs.values().filter(|p| vm_names.iter().any(|n| p.name.trim_end_matches(".exe").eq_ignore_ascii_case(n))).map(|p| p.rss).sum();
    let mut out = Map::new();
    for (key, bytes) in [("sandbox_apps_mb", apps), ("sandbox_vm_mb", vm)] {
        if bytes / 1048576 > 0 {
            out.insert(key.into(), (bytes / 1048576).into());
        }
    }
    if let Some(n) = containers_n {
        out.insert("sandbox_containers_n".into(), n.into());
    }
    out
}

/// The app's `Api` and runtime for sync callers ([`queue_check`]); set when the heartbeats
/// start, so a CLI run (no app) has none.
static APP: OnceLock<(std::sync::Arc<Api>, tokio::runtime::Handle)> = OnceLock::new();
/// The PC check's lines (`sandbox::check` ids).
const CHECK_LINES: [&str; 10] = ["walls", "files", "local", "limits", "engine", "image", "cap", "stack", "kube", "cluster"];

fn check_props(props: &Value) -> Value {
    let word = |key: &str| props[key].as_str().unwrap_or_default();
    let (line, level) = (pick(word("line"), &CHECK_LINES), pick(word("level"), &["native", "vm", "missing", "off", "unknown"]));
    on_this_pc(json!({"line": line, "ok": props["ok"].as_bool().unwrap_or(false), "level": level}))
}

/// `sandbox.check`: one line of the PC check (`check::connect_count(queue_check)`). Sync and
/// never blocking: the queueing runs on the app's runtime; without the app it is dropped.
/// `os` and `arch` are this PC's words, whatever the caller sent.
pub fn queue_check(props: Value) {
    let Some((api, rt)) = APP.get() else { return };
    let (api, props) = (std::sync::Arc::clone(api), check_props(&props));
    rt.spawn(async move { queue(&api, "sandbox.check", props).await });
}

fn cap_hit_props(kind: &str, by: &str) -> Value {
    json!({"kind": pick(kind, &["container", "app", "budget", "sockets"]), "by": pick(by, &["os", "watchdog"])})
}

/// `sandbox.cap_hit`: a `container`, `app`, `budget` or `sockets` (S8.53) cap stopped
/// something, held `by` the `os` or Ducky's `watchdog` (S7.13, S8.31, S8.53).
pub async fn sandbox_cap_hit(api: &Api, kind: &str, by: &str) {
    queue(api, "sandbox.cap_hit", cap_hit_props(kind, by)).await;
}

fn limits_props(what: &str, by: &str) -> Value {
    json!({"what": pick(what, &["row", "budget"]), "by": pick(by, &["agent", "person"])})
}

/// `sandbox.limits`: a `row` cap or a `budget` was changed by an `agent` or the `person`.
pub async fn sandbox_limits_set(api: &Api, what: &str, by: &str) {
    queue(api, "sandbox.limits", limits_props(what, by)).await;
}

#[cfg(test)]
mod sandbox_event_tests {
    use super::*;
    use crate::sandbox::walls::Level;

    fn words_only(props: &Value) -> bool {
        props.as_object().unwrap().values().all(|value| match value {
            Value::String(word) => word.is_empty() || is_slug(word) || ["<10s", "<1m", "<5m", "5m+"].contains(&word.as_str()),
            Value::Bool(_) => true,
            _ => false,
        })
    }

    #[test]
    fn walls_events_carry_only_words() {
        let fix = Level::Missing("Install bubblewrap: sudo apt install bubblewrap (C:/Users/me/x)".into());
        let all = [
            walls_props(&fix, "C:/Users/me/helper.exe", "", "watched"),
            walls_props(&Level::Native, "ProcessContainer", "chat-1234 C:/secret", "C:/x"),
            vm_props("/home/me/vm.img", false, 12.0),
            images_props("node:22", true),
            walls_failed_props(125, "Mxc.SpawnFailed").unwrap(),
        ];
        assert!(all.iter().all(words_only), "{all:?}");
        assert_eq!((&all[0]["backend"], &all[0]["why"], &all[1]["backend"]), (&json!("other"), &json!("bwrap"), &json!("processcontainer")));
        assert_eq!((&all[1]["why"], &all[2]["what"], &all[3]["kind"], &all[4]["word"]), (&json!(""), &json!("other"), &json!("other"), &json!("mxc.spawnfailed")));
    }

    #[test]
    fn a_chat_is_counted_once_per_run() {
        let chat = "chat-once-per-run-test";
        assert!(first_for(chat));
        assert!(!first_for(chat) && !first_for(chat));
        assert!(first_for("chat-once-per-run-other"));
    }

    #[test]
    fn each_missing_reason_maps_to_one_word() {
        let cases = [
            ("Windows build 22000 is too old: update Windows", "build"),
            ("Install WSL 2 with: wsl --install", "wsl"),
            ("Turn on virtualization (VT-x/SVM) in the BIOS", "virtualization"),
            ("macOS 12 has no usable Seatbelt profile", "macos"),
            ("Install bubblewrap", "bwrap"),
            ("AppArmor blocks unprivileged user namespaces", "apparmor"),
            ("Podman is not installed in the VM", "podman"),
            ("The walls self-test failed", "selftest"),
            ("something new", ""),
        ];
        for (text, word) in cases {
            assert_eq!(why_word(text), word, "{text}");
            assert_eq!(why_word(word), word);
        }
        assert_eq!(walls_props(&Level::Missing("Install WSL".into()), "", "", "total")["why"], "wsl");
        assert_eq!(walls_props(&Level::Off, "", "", "total")["level"], "off");
    }

    #[test]
    fn times_fall_into_four_buckets() {
        let got: Vec<_> = [0.0, 9.9, 10.0, 59.0, 60.0, 299.0, 300.0, 9e9].map(time_bucket).into();
        assert_eq!(got, ["<10s", "<10s", "<1m", "<1m", "<5m", "<5m", "5m+", "5m+"]);
        assert_eq!(vm_props("setup", true, 400.0)["time"], "5m+");
    }

    #[test]
    fn each_event_names_its_os_and_arch() {
        let (os, arch) = os_arch();
        assert!(["windows", "macos", "linux", "other"].contains(&os) && ["x64", "arm64", "other"].contains(&arch));
        for props in [walls_props(&Level::Vm, "vm", "", "each"), vm_props("start", true, 1.0), images_props("run", true), walls_failed_props(125, "X").unwrap()] {
            assert_eq!((&props["os"], &props["arch"]), (&json!(os), &json!(arch)));
        }
        assert!(walls_failed_props(1, "X").is_none() && walls_failed_props(137, "X").is_none());
    }

    fn proc(pid: i64, ppid: i64, name: &str, mb: u64) -> crate::proc::Proc {
        crate::proc::Proc { pid, ppid, name: name.into(), rss: mb * 1048576, started: 1.0, ..Default::default() }
    }

    #[test]
    fn perf_sample_adds_sandbox_numbers_only_when_in_use() {
        let table: crate::proc::Table =
            [proc(1, 0, "ducky", 300), proc(10, 1, "node", 200), proc(11, 10, "esbuild", 50), proc(20, 1, "vmmemWSL", 900)].into_iter().map(|p| (p.pid, p)).collect();
        let none = sandbox_perf(&table, &[], &[], None);
        assert!(none.is_empty(), "{none:?}");
        let used = sandbox_perf(&table, &[10, 11, 99], &["vmmemWSL", "vmmem"], Some(3));
        assert_eq!(Value::Object(used), json!({"sandbox_apps_mb": 250, "sandbox_vm_mb": 900, "sandbox_containers_n": 3}));
        // A container count of 0 is a measured 0; a VM name that isn't running adds nothing.
        let idle = sandbox_perf(&table, &[], &["qemu-system-aarch64"], Some(0));
        assert_eq!(Value::Object(idle), json!({"sandbox_containers_n": 0}));
    }

    #[test]
    fn a_cap_hit_says_what_and_who_held_it() {
        assert_eq!(cap_hit_props("container", "os"), json!({"kind": "container", "by": "os"}));
        assert_eq!(cap_hit_props("sockets", "watchdog"), json!({"kind": "sockets", "by": "watchdog"}));
        assert_eq!(cap_hit_props("shop/db", "C:/x"), json!({"kind": "other", "by": "other"}));
        assert_eq!(walls_props(&Level::Vm, "vm", "", "watched")["caps"], "watched");
    }

    #[test]
    fn queue_check_has_the_shape_the_check_takes() {
        let _: fn(Value) = queue_check;
        let props = check_props(&json!({"line": "walls", "ok": true, "os": "windows", "arch": "x86_64", "level": "native"}));
        let (os, arch) = os_arch();
        assert_eq!(props, json!({"line": "walls", "ok": true, "level": "native", "os": os, "arch": arch}));
        assert_eq!(check_props(&json!({"line": "C:/x", "level": "odd"}))["line"], "other");
    }

    #[test]
    fn a_check_event_without_a_runtime_is_dropped_not_a_panic() {
        // No app in a test: nothing set the Api and runtime.
        assert!(APP.get().is_none());
        queue_check(json!({"line": "walls", "ok": false, "level": "missing"}));
    }

    #[test]
    fn row_actions_keep_their_own_word() {
        for word in ["start", "remove", "image_remove"] {
            assert_eq!(images_props(word, true)["kind"], word);
        }
        assert_eq!(images_props("restart", true)["kind"], "other");
    }

    #[test]
    fn a_limits_change_says_who_and_what() {
        assert_eq!(limits_props("row", "agent"), json!({"what": "row", "by": "agent"}));
        assert_eq!(limits_props("budget", "person"), json!({"what": "budget", "by": "person"}));
        assert_eq!(limits_props("shop/api", "chat-1"), json!({"what": "other", "by": "other"}));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_turn_reads_as_one_word() {
        assert_eq!(turn_reason("Claude exited with code 137"), "cli_exit_137");
        assert_eq!(turn_reason("HTTP 502 from the gateway"), "http_502");
        assert_eq!(turn_reason("No Claude model selected"), "no_model");
        assert_eq!(turn_reason("Ducky AI is busy"), "busy");
        assert_eq!(turn_reason("all fine"), "other");
        // A turn whose CLI said nothing, and the API's own status words (Dec 16: 77 of 79 were 'other').
        assert_eq!((turn_reason("claude_code error"), turn_reason(""), turn_reason("codex timeout")), ("no_text".into(), "no_text".into(), "no_text".into()));
        assert_eq!((turn_reason("API Error: 529 {\"type\":\"overloaded_error\"}"), turn_reason("request failed with status code 500")), ("http_529".into(), "http_500".into()));
        assert_eq!(turn_reason("claude_code failed to read the stream: boom"), "other");
        assert_eq!((error_word("httpx.ReadTimeout"), error_word("__"), error_word("AVeryLongExceptionClassNameError")), ("exc_httpx_readtimeout".into(), String::new(), "exc_averylongexceptionclas".chars().take(24).collect::<String>()));
        assert_eq!((turn_outcome("error", "You hit your limit"), turn_outcome("cancelled", ""), turn_outcome("weird", "")), ("limit", "stopped", "other"));
        // A throttle the rate_limit reason reads is a limit too, not a failed turn.
        assert_eq!((turn_outcome("error", "HTTP 429 Too Many Requests"), turn_outcome("error", "rate-limit exceeded"), turn_outcome("error", "boom")), ("limit", "limit", "error"));
    }

    #[test]
    fn a_tool_answer_and_a_command_are_one_word_each() {
        assert_eq!((no_kind("Path is outside the allowed folders"), no_kind("Editor busy, try later"), no_kind("")), ("folder", "busy", "other"));
        // skill_read_subskill's own answers (skills/skill_index.rs).
        assert_eq!((no_kind("ERROR: no section 'Make a swarm' in ducky/groups. Sections:\n- A"), no_kind("ERROR: pack denied for this ducky: verse")), ("missing", "rule"));
        assert_eq!((cmd_kind(&json!("cargo test -p backend")), cmd_kind(&json!("  git status")), cmd_kind(&json!("py -3 x.py")), cmd_kind(&Value::Null)), ("test", "git", "script", "other"));
        assert_eq!((provider_of("claude_code", ""), provider_of("", "openai"), provider_of("", ""), provider_of("ducky", "x")), ("claude", "codex", "ducky_ai", "other"));
        assert_eq!((model_family("gpt-5", ""), model_family("", "google"), model_family("llama", "")), ("gpt", "gemini", "other"));
    }

    /// Every refusal of the plan tools has its word (20 a day read 'other', a team rule and a
    /// bug alike). Read from their own code, so a new refusal without a word fails here.
    #[test]
    fn every_plan_refusal_says_what_it_was_about() {
        let sources = [
            include_str!("../agent/plans/rules.rs"),
            include_str!("../agent/plans/store.rs"),
            include_str!("../agent/plans/team.rs"),
            include_str!("../tools/panel/plans.rs"),
        ];
        let refusal = Regex::new(r#"(?s)(?:Err\(|ok_or\(|"error": |BUSY: &str = |NO_CHAT: &str = |Some\()(?:format!\()?\s*"((?:[^"\\]|\\.)+)""#).unwrap();
        let joined = Regex::new(r"\\\n\s*").unwrap();
        let mut read = 0;
        for code in sources.map(|source| source.split("#[cfg(test)]").next().unwrap().replace('\r', "")) {
            for found in refusal.captures_iter(&code) {
                let said = joined.replace_all(&found[1], "").replace("\\\"", "\"").replace("{}", "`x`");
                // A crash of ours, and a move that worked but for its last step.
                if said.ends_with("panicked") || said.starts_with("Copied to") || !said.contains(' ') {
                    continue;
                }
                read += 1;
                assert_ne!(no_kind(&json!({"ok": false, "error": said}).to_string()), "other", "{said}");
            }
        }
        assert!(read > 25, "only {read} refusals read: did their code change shape?");
        // A title in the refusal never decides the word.
        let waits = "step `b` waits for `a` Editor busy: timed out, not found (pending). Nothing to do or report until they finish";
        assert_eq!((no_kind(waits), no_kind("This chat has no plan of its own: it works in its team's plan “Fix timeouts” (coordinator chat c)")), ("rule", "rule"));
        assert_eq!((no_kind("Chat c has open steps in 2 plans: “A”; “B”"), no_kind("another seat is saving this plan right now: send the same edit again")), ("rule", "busy"));
        assert_eq!((no_kind("Step 2.1 belongs to Ann's sub plan: ask your lead"), no_kind("index: not an integer"), no_kind("Chat c has no plan.")), ("lane", "args", "missing"));
    }

    #[test]
    fn gateway_revision_gpu_and_remote_props() {
        assert_eq!((gateway_result(false, "HTTP 403 forbidden"), gateway_result(false, "401 unauthorized"), gateway_result(false, "timed out"), gateway_result(true, "")), ("no_access".into(), "bad_key".into(), "network".into(), "ok".into()));
        assert_eq!((stop_word("end_turn"), stop_word("SAFETY"), stop_word("length"), stop_word("odd")), (None, Some("safety"), Some("max_tokens"), Some("other")));
        assert_eq!(revision_props("push", &json!({"ok": false, "locked_by_other": ["x"]}), 2.0)["reason"], "locked");
        assert_eq!(revision_props("pull", &json!({"ok": false, "error": "Check-in failed: C:/x"}), 2.0)["outcome"], "fail");
        let gpu = gpu_props(&json!({"total_gb": 8, "ducky_gb": 0, "top": [{"name": "UnrealEditor.exe", "gb": 5}, {"name": "unrealeditor-2", "gb": 1}]}), true);
        assert_eq!((&gpu["top"], &gpu["uefn_gb"], &gpu["muted"]), (&json!("uefn"), &json!(6.0), &json!("y")));
        assert_eq!((remote_outcome(&json!({"answer": "sdp"})), remote_outcome(&json!({"error": "invalid offer"}))), ("ok", "bad_offer"));
        let events = remote_events(&json!({"state": "weird", "client": "phone_web", "end": {"why": "user", "reason": "free text"}}));
        assert_eq!(events.iter().map(|(name, _)| name.as_str()).collect::<Vec<_>>(), ["remote.end", "remote.link"]);
        assert!(events[0].1.get("reason").is_none() && events[1].1["link"] == "other" && events[1].1["client"] == "phone_web");
    }

    #[test]
    fn the_last_run_is_read_back_with_known_stages_only() {
        let seen = last_seen(Some(r#"{"stage": "made_up", "uptime_s": 12, "memory_mb": 300, "junk": 1}"#));
        assert_eq!(Value::Object(seen), json!({"stage": "other", "uptime_s": 12, "memory_mb": 300}));
        assert!(last_seen(Some("[]")).is_empty() && last_seen(None).is_empty());
    }

    /// The `(name, props)` one start queues, with the run before marked as still running.
    async fn opened_after(before: Before) -> Vec<(String, Value)> {
        let dir = std::env::temp_dir().join(format!("ducky-opened-{}", crate::api::uuid4()));
        std::fs::create_dir_all(&dir).unwrap();
        let api = Api::new(std::sync::Arc::new(crate::store::http::Repos::new(dir.clone())), HashMap::new());
        let store = api.repos.store().await.unwrap();
        // An id is there already: a fresh one's first open is sent to the Store at once.
        for (key, value) in [(META_INSTALL, "0123456789abcdef0123456789abcdef"), (META_RUNNING, "1"), (META_LAST_VERSION, "1.2.551"), (META_LAST_SEEN, r#"{"stage": "", "uptime_s": 40}"#)] {
            kv::meta_set(store, key.into(), value.into()).await.unwrap();
        }
        app_opened(&api, &before, None).await;
        let rows = events::oldest(store, KIND.into(), 50).await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        rows.iter().map(|row| (text(&row["payload"]["name"]), row["payload"]["props"].clone())).collect()
    }

    #[tokio::test]
    async fn starting_beside_an_open_ducky_is_no_crash() {
        let sent = opened_after(Before { how: "alive".into(), ..Before::default() }).await;
        assert!(!sent.iter().any(|(name, _)| name == "error.code" || name == "app.ended"), "{sent:?}");
        assert!(sent.iter().any(|(name, _)| name == "app.open"), "{sent:?}");
    }

    #[tokio::test]
    async fn a_crash_says_how_far_the_run_got_and_how_it_ended() {
        let sent = opened_after(Before { how: "running".into(), stage: "hello".into(), ..Before::default() }).await;
        let crash = &sent.iter().find(|(name, _)| name == "error.code").expect("one crash").1;
        assert_eq!(crash, &json!({"code": "app_unclean_exit", "where": "ui", "kind": "crash", "version": "1.2.551", "how": "running", "stage": "hello", "uptime": "1m"}));
        assert_eq!(sent.iter().find(|(name, _)| name == "app.ended").expect("its end").1, json!({"how": "running", "uptime": "1m", "v": "1.2.551"}));
        // A stage no list holds still reads as a stage; a run that closed is no crash.
        let odd = opened_after(Before { how: "native".into(), stage: "made_up".into(), ..Before::default() }).await;
        assert_eq!(odd.iter().find(|(name, _)| name == "error.code").unwrap().1["stage"], "other");
        let closed = opened_after(Before { end: "closed".into(), how: "closed".into(), stage: "page_started".into(), ..Before::default() }).await;
        assert!(!closed.iter().any(|(name, _)| name == "error.code"), "{closed:?}");
    }

    #[test]
    fn setup_id_is_taken_only_when_it_is_an_id() {
        *registry::STAND_IN.lock().unwrap() = Some(fields(json!({"InstallId": " ABCDEF0123456789abcdef0123456789 ", "InstallSince": "1000"})));
        assert_eq!(setup_id(), Some(("abcdef0123456789abcdef0123456789".to_string(), 1000.0)));
        *registry::STAND_IN.lock().unwrap() = Some(fields(json!({"InstallId": "nope"})));
        assert_eq!(setup_id(), None);
        *registry::STAND_IN.lock().unwrap() = None;
    }
}
