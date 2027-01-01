//! The events the app makes itself (`frontend/usage_stats.py`: the app's open, close and
//! heartbeat, turns, skills, workflows, crashes, Remote View, source control, the graphics
//! card, the sandbox), and the words they are read as (`frontend/usage_events.py`:
//! `provider_of`, `model_family`, `no_kind`, `turn_reason`, `error_word`, `cmd_kind`).
//!
//! Each helper is called where the thing happens and never fails its caller; every event
//! still goes through [`super::validate`], so no free text leaves.
//! ponytail: what a helper can't see here is given by its caller: whether a UEFN window is
//! open, the boot stage a run got to.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex, OnceLock};
use std::time::{Duration, Instant};

use regex::Regex;
use serde_json::{json, Map, Value};

use super::words::kind_of;
use super::{enabled, flush, install_id, is_slug, now, track, KIND, LIST, META_INSTALL, META_INSTALL_AT};
use crate::api::plugin_store::installed;
use crate::api::reports::boot::Before;
use crate::api::site::{app_version, text};
use crate::api::Api;
use crate::sandbox::vm::caps::CapsLevel;
use crate::sandbox::walls::level::Level;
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
const BOOT_STAGES: [&str; 20] = [
    "launch", "handoff", "handoff_exit", "reclaim_claim", "webview_import_patches", "import_panel_api", "db_backup", "panel_api_init", "http_server", "hello", "create_window",
    "ready_for_webview_start", "window_shown", "page_started", "webview_ready", "page_loaded", "page_error", "page_missing", "in_tray", "other",
];
const COMMAND_TOOLS: [&str; 2] = ["ducky_terminal_run", "sandbox_run"];
const SKILL_TOOLS: [&str; 2] = ["skill_read_subskill", "uefn_skill"];
const LIMIT_WORDS: [&str; 8] = ["session limit", "usage limit", "rate limit", "rate_limit", "hit your limit", "quota", "credit balance", "overloaded"];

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
        ("offline", r"listener is not running|not (running|connected|reachable)|unreachable|unavailable|connection (failed|refused)|is (closed|not open)|dns failed|gaierror|connectionerror"),
        ("args", r"missing required|required parameter|field required|validation error|invalid|parameter error|old_(text|string)|appears \d+ times|must (be|identify)|\b(\w*ids?|content|title|name|path|query|message|nodes) (is |are )?required|not an integer|pass one id|already on that chat"),
        ("busy", r"editor busy|is busy|still (running|building)|wait for the current|popup|dialog"),
        ("timeout", r"timed out|timeout"),
        // web_fetch: a page that is gone, or holds nothing to read. What stays `other` there is a
        // site that lets no program in.
        ("missing", r"http 4(04|10)\b|page had no text|not found|no such|unknown tool|does not exist|no step|no section|has no plan\b"),
        ("rule", r"\brefused\b|\bnever\b|not allowed|not an allowed|was not in (the last|this chat's)|stop: this exact call|denied for this ducky"),
    ])
});

/// `no_kind`: what a tool's refusal or error text was about, as one word.
pub fn no_kind(answer: &str) -> &'static str {
    let head: String = answer.chars().take(500).collect();
    first_match(&NO_RULES, &head.to_lowercase()).unwrap_or("other")
}

static TURN_REASONS: LazyLock<Vec<(&str, Regex)>> = LazyLock::new(|| {
    rules(&[
        // Ducky Auto kept to the person's logins. First: what it quotes reads as anything.
        ("logins_only", r"only use my logins is on"),
        ("fc_mismatch", r"function response parts"),
        ("tool_restart", r"tool server restarted while this call"),
        ("mcp_connect", r"mcp server .{0,40}fail|mcp (server )?(failed|error)|tools didn.t connect|could not connect to (ducky|mcp)"),
        ("session_resume", r"no conversation found|resum(e|ing) (the )?session|session .{0,20}resume|--resume"),
        ("context_full", r"context.?(window|length)|prompt is too long|too many tokens|maximum context|longer than they can read"),
        ("cli_exit", r"exit(ed)? (unsuccessfully )?\(?(with )?code:? ?-?(?P<code>\d+)"),
        ("network", r"not reachable|offline|network|connection (refused|reset|aborted)|econnreset|getaddrinfo|winerror 100(54|61)|incompleteread"),
        ("auth", r"\b40[13]\b|unauthori[sz]ed|not logged in|authentication|invalid api key"),
        ("empty", r"no captured reply|empty (reply|response)|no output"),
        // Ducky Auto with no other AI to pick from (its own words since 1.14.6, and before).
        ("no_model", r"no \w* ?model selected|no ai is connected|no gateway has models"),
        ("no_models", r"sent no list of models"),
        ("not_loaded", r"gateway is not loaded"),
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

/// Read only when neither a reason nor a kind fits: Ducky Auto's own frame around a model's
/// error says at least that much (Jan 1 2027: all its crashes read `other`).
static FRAME_WORDS: LazyLock<Vec<(&str, Regex)>> = LazyLock::new(|| {
    rules(&[
        ("no_answer", r"no model answered|\bempty answer\b"),
        ("model_failed", r"^ducky auto: .{1,200} failed: "),
    ])
});

/// A slip in code that names its class (`KeyError: 'id'`). A fixed list: any other word before
/// a colon could be the person's.
static CLASS_NAMED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b((?:key|index|type|value|attribute|name|unboundlocal|assertion|zerodivision|import|modulenotfound|runtime|os|jsondecode|unicodedecode|unicodeencode|validation|recursion|notimplemented)error): ").expect("a fixed pattern")
});

/// `turn_reason`: a failed turn's end detail as one word; `cli_exit_<code>` and
/// `http_<status>` keep their number. No rule: the error's kind, then the class it names,
/// then Ducky Auto's frame around it.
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
    match kind_of(&text) {
        "other" => match CLASS_NAMED.captures(&text) {
            Some(class) => error_word(&class[1]),
            None => first_match(&FRAME_WORDS, &text).unwrap_or("other").to_string(),
        },
        kind => kind.to_string(),
    }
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

/// A plan limit with its name in the middle, which no fixed word finds: "You've hit your weekly
/// limit · resets Mon 9am", "You've reached your Opus limit", "5-hour limit reached".
static NAMED_LIMIT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b(hit|reached) (your|the) ([\w.-]+ ){0,3}limit\b|\b(hour|hourly|daily|weekly|monthly|opus|sonnet|plan) limit reached\b|\blimit\b.{0,12}\bresets\b").expect("a fixed pattern"));

/// `throttled`: the `rate_limit` reason's own rule names a throttle too (a bare `429`,
/// `rate-limit`), so such a turn is a limit, not a failure: Dec 10 2026 counted 18 of them
/// as failed turns next to the limits `LIMIT_WORDS` caught.
fn throttled(lower: &str) -> bool {
    TURN_REASONS.iter().any(|(reason, rule)| *reason == "rate_limit" && rule.is_match(lower))
}

/// `_turn_outcome`: a plan limit, a sign-in prompt or a closed app is no failed turn.
pub fn turn_outcome(reason: &str, detail: &str) -> &'static str {
    let lower = detail.to_lowercase();
    if ["error", "needs_login"].contains(&reason) && (LIMIT_WORDS.iter().any(|word| lower.contains(word)) || throttled(&lower) || NAMED_LIMIT.is_match(&lower)) {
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

/// A terminal command's `tool.call` word (`cmd`): what kind it was; the command never leaves.
pub fn command_word(tool: &str, args: &Value) -> Option<&'static str> {
    COMMAND_TOOLS.contains(&tool).then(|| cmd_kind(&args["command"]))
}

/// `skill.used`: the pack a skill read asked for.
pub async fn skill_used(api: &Api, tool: &str, args: &Value) {
    let pack = ["pack_id", "pack", "skill", "name"].iter().map(|key| &args[*key]).find(|pack| truthy(pack));
    if let Some(pack) = pack.filter(|_| SKILL_TOOLS.contains(&tool)) {
        queue(api, "skill.used", json!({"skill": pack})).await;
    }
}

fn stuck_props(coding_agent: &str, seconds: f64, tool: &str, place: &str) -> Value {
    let mut props = json!({"provider": provider_of(coding_agent, ""), "after_s": seconds, "tool": tool, "v": app_version()});
    if !place.is_empty() {
        props["where"] = place.into();
    }
    props
}

/// A coding agent's call that hung. `place`: the stage an Epic call waited in.
pub async fn stuck(api: &Api, coding_agent: &str, seconds: f64, tool: &str, place: &str) {
    queue(api, "agent.stuck", stuck_props(coding_agent, seconds, tool, place)).await;
}

/// Ducky's own turn, stopped for going round in circles. Queued beside it: one more `.await`
/// in the turn loop's own future took a debug build's turn past a 2 MB stack.
pub fn went_in_circles(seconds: f64) {
    later("agent.stuck", stuck_props("ducky", seconds, "", ""));
}

// ----------------------------------------------------------------------------- reliability

/// What a failed turn of Ducky's own agent is counted as: its code's start and its kind. None:
/// a plan or rate limit, which its `chat.turn` counts as one already. A provider that was slow,
/// down or out of reach is no crash of Ducky's: Dec 30 2026 counted 27 Gemini "crashes" that
/// were mostly timeouts and limits.
fn failure_words(error: &str) -> Option<(&'static str, &'static str)> {
    if turn_outcome("error", error) == "limit" {
        return None;
    }
    match turn_reason(error).as_str() {
        "no_model" => return Some(("agent_setup", "not_found")), // the person has not connected an AI yet
        "logins_only" => return Some(("agent_setup", "auth")), // they want no paid model, and no login took it
        "no_models" => return Some(("agent_provider", "offline")), // no internet, or a key the provider refuses
        _ => {}
    }
    Some(match kind_of(error) {
        "other" => ("agent_crash", "crash"),
        kind @ ("timeout" | "server_error" | "offline" | "rate_limit") => ("agent_provider", kind),
        kind => ("agent_crash", kind),
    })
}

/// A turn of Ducky's own agent that ended in an error; `first_token`: whether its reply had
/// started.
pub async fn agent_crash(api: &Api, provider: &str, error: &str, first_token: Option<bool>) {
    let Some((start, kind)) = failure_words(error) else { return };
    let code = format!("{start}_{}", slug(provider).unwrap_or_else(|| "other".into()));
    // `at`: the error as one word (`http_400`, `auth`, `model_not_found`…), never its text.
    let mut props = json!({"code": code, "where": "agent", "kind": kind, "version": app_version(), "at": turn_reason(error)});
    if let Some(started) = first_token {
        props["first_token"] = if started { "y" } else { "n" }.into();
    }
    let plugin = gateway_plugin_version(api, provider).await;
    if !plugin.is_empty() {
        props["plugin_v"] = plugin.into();
    }
    queue(api, "error.code", props).await;
}

/// The version of the plugin a provider comes from (`ducky_auto` is `ducky-auto`), so a crash
/// says whether the release that fixes it was there. Empty: no such plugin here.
async fn gateway_plugin_version(api: &Api, provider: &str) -> String {
    let Some(id) = slug(provider) else { return String::new() };
    let root = api.repos.data_dir().join("uefn_plugins");
    tokio::task::spawn_blocking(move || installed::version(&root, &id)).await.unwrap_or_default()
}

// The gateways (`gateway.*`), a coding agent's login and the Store's installs run in the
// plugin host, which counts them itself (`usage_stats.py`).

pub async fn workflow_done(api: &Api, ok: bool, stopped: bool, nodes: i64) {
    let outcome = if stopped { "stopped" } else if ok { "ok" } else { "error" };
    queue(api, "workflow.run", json!({"outcome": outcome, "nodes_n": nodes})).await;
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

/// The low-memory card at start: `retry`, `continue`, `cancel`, or `auto` when it went on by
/// itself. Any other word is dropped by [`super::validate`].
pub async fn low_memory_start(api: &Api, answer: &str) {
    queue(api, "pc.low_memory_start", json!({"answer": answer})).await;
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
/// A start beside an open Ducky that no update or rollback made also installed nothing: two
/// open copies, 1.2.552 and 1.2.556, overwrote each other's version and read as an install at
/// every start (Jan 1 2027).
pub async fn app_opened(api: &Api, before: &Before, boot_total_ms: Option<f64>) {
    OPENED.get_or_init(Instant::now);
    *BOOT_MS.lock().unwrap_or_else(|e| e.into_inner()) = boot_total_ms;
    let Ok(store) = api.repos.store().await else { return };
    let meta = |key: &str| kv::meta_get(store, key.to_string());
    let alive = before.how == "alive";
    // Set by an update's switch, and set empty by a rollback.
    let switched = std::env::var_os(crate::api::update::switch::SWITCHED_FROM_ENV).is_some();
    let beside = alive && !switched;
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
        if !before.code.is_empty() {
            props["at"] = before.code.clone().into(); // the exception code, never where
        }
        queue(api, "error.code", props).await;
    }
    if !before.how.is_empty() && !alive {
        queue(api, "app.ended", json!({"how": before.how, "uptime_s": seen.get("uptime_s"), "v": last})).await;
    }
    if !last.is_empty() && last != version && !beside {
        queue(api, "update.installed", json!({"from": last, "to": version})).await;
    }
    if last != version && !beside {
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
                _ => Value::Null,
            }
        };
        let inputs = body["inputs"].as_array().cloned().unwrap_or_default();
        return inputs.iter().map(|input| read(&s("rule"), input)).collect();
    }
    match s("helper").as_str() {
        "run_begin" => run_begin(api, &s("run_id"), &s("conv_id"), &s("coding_agent"), &s("provider"), &s("model")).await,
        "run_end" => run_end(api, &s("run_id"), &s("reason"), &s("detail"), &s("error_class")).await,
        "turn_tool" => turn_tool(&s("run_id"), b("failed")),
        "turn_waits" => turn_waits(&s("run_id"), &body["waits"]),
        "skill_used" => skill_used(api, &s("name"), &body["args"]).await,
        "agent_crash" => agent_crash(api, &s("provider"), &s("error"), body["first_token"].as_bool()).await,
        "workflow_done" => workflow_done(api, b("ok"), b("stopped"), body["nodes"].as_i64().unwrap_or(0)).await,
        "popup" => popup(api, &s("kind")).await,
        "uefn_mode" => uefn_mode(api, &s("mode"), body["window_open"].as_bool()).await,
        "gpu_full" => gpu_full(api, &body["info"], b("muted")).await,
        "low_memory_start" => low_memory_start(api, &s("answer")).await,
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

/// `word` when it is one of `allowed`, else `other`.
fn pick<'a>(word: &'a str, allowed: &[&str]) -> &'a str {
    if allowed.contains(&word) { word } else { "other" }
}

fn walls_props(level: &Level, caps: CapsLevel) -> Value {
    let (level, backend, why) = match level {
        Level::Off => ("off", "", ""),
        Level::Native(backend) => ("native", *backend, ""),
        Level::Vm => ("vm", "vm", ""),
        Level::Missing(fix) => ("missing", "", why_word(fix)),
    };
    on_this_pc(json!({"level": level, "backend": backend, "why": why, "caps": caps.as_str()}))
}

/// True the first time `chat` is seen this run.
fn first_for(chat: &str) -> bool {
    WALLS_SEEN.lock().unwrap_or_else(|e| e.into_inner()).insert(chat.to_string())
}

/// `sandbox.walls`: the walls a chat's sandbox got (a refusal's fix as one word) and who
/// holds its limits, once per chat per run.
pub fn sandbox_walls(chat: &str, level: &Level, caps: CapsLevel) {
    if first_for(chat) {
        later("sandbox.walls", walls_props(level, caps));
    }
}

fn vm_props(what: &str, ok: bool, seconds: f64) -> Value {
    on_this_pc(json!({"what": pick(what, &["setup", "start", "box", "image"]), "ok": ok, "time": time_bucket(seconds)}))
}

/// `sandbox.vm`: the VM's `setup|start|box|image` step, whether it worked and how long it took.
pub fn sandbox_vm(what: &str, ok: bool, took: Duration) {
    later("sandbox.vm", vm_props(what, ok, took.as_secs_f64()));
}

fn images_props(kind: &str, ok: bool) -> Value {
    on_this_pc(json!({"kind": pick(kind, &["run", "build", "stack", "kube", "k8s", "network", "start", "remove", "image_remove"]), "ok": ok}))
}

/// `sandbox.images`: one image, stack, kube, cluster or network tool call, or a row action
/// (`start`, `remove`, `image_remove`).
pub async fn sandbox_images(api: &Api, kind: &str, ok: bool) {
    queue(api, "sandbox.images", images_props(kind, ok)).await;
}

/// The `sandbox.walls_failed` props of a run's end, none for any other: the walls helper
/// exits 125 and says so (`sandbox walls: <why>`; podman's own 125 doesn't). Its reason
/// leaves as one word, never as text: it can name a path.
fn walls_failed_props(exit_code: Option<i64>, said: &str) -> Option<Value> {
    let (_, why) = said.rsplit_once("sandbox walls:").filter(|_| exit_code == Some(125))?;
    let word = why_word(why);
    Some(on_this_pc(json!({"word": if word.is_empty() { "other" } else { word }})))
}

/// `sandbox.walls_failed`: call it with every sandbox run's end.
pub fn walls_failed(exit_code: Option<i64>, said: &str) {
    if let Some(props) = walls_failed_props(exit_code, said) {
        later("sandbox.walls_failed", props);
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

/// The app's `Api` and runtime for sync callers ([`later`]); set when the heartbeats start,
/// so a CLI run (no app) has none.
static APP: OnceLock<(std::sync::Arc<Api>, tokio::runtime::Handle)> = OnceLock::new();

/// Queue one event from code that can't wait for it (a blocking thread, a job): it runs on
/// the app's runtime; without the app it is dropped.
fn later(name: &'static str, props: Value) {
    let Some((api, rt)) = APP.get() else { return };
    let api = std::sync::Arc::clone(api);
    rt.spawn(async move { queue(&api, name, props).await });
}

/// The PC check's lines (`sandbox::check` ids).
const CHECK_LINES: [&str; 10] = ["walls", "files", "local", "limits", "engine", "image", "cap", "stack", "kube", "cluster"];

fn check_props(props: &Value) -> Value {
    let word = |key: &str| props[key].as_str().unwrap_or_default();
    let (line, level) = (pick(word("line"), &CHECK_LINES), pick(word("level"), &["native", "vm", "missing", "off", "unknown"]));
    on_this_pc(json!({"line": line, "ok": props["ok"].as_bool().unwrap_or(false), "level": level}))
}

/// `sandbox.check`: one line of the PC check (`check::connect_count(queue_check)`). `os` and
/// `arch` are this PC's words, whatever the caller sent.
pub fn queue_check(props: Value) {
    later("sandbox.check", check_props(&props));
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
/// `answer`: the change's own answer; a refused change changed nothing.
pub fn sandbox_limits_set(what: &str, by: &str, answer: &Value) {
    if answer["ok"] == true {
        later("sandbox.limits", limits_props(what, by));
    }
}

#[cfg(test)]
mod sandbox_event_tests {
    use super::*;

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
            walls_props(&fix, CapsLevel::Watched),
            walls_props(&Level::Native("processcontainer"), CapsLevel::Total),
            vm_props("/home/me/vm.img", false, 12.0),
            images_props("node:22", true),
            walls_failed_props(Some(125), "sandbox walls: C:/Users/me/helper.exe did not start").unwrap(),
        ];
        assert!(all.iter().all(words_only), "{all:?}");
        assert_eq!((&all[0]["backend"], &all[0]["why"], &all[1]["backend"]), (&json!(""), &json!("bwrap"), &json!("processcontainer")));
        assert_eq!((&all[1]["why"], &all[2]["what"], &all[3]["kind"], &all[4]["word"]), (&json!(""), &json!("other"), &json!("other"), &json!("other")));
        // The Store takes every word as it is.
        for (name, props) in [("sandbox.walls", &all[1]), ("sandbox.vm", &vm_props("box", true, 3.0)), ("sandbox.walls_failed", &all[4]), ("sandbox.limits", &limits_props("row", "agent"))] {
            let kept = super::super::validate(name, props.as_object().unwrap()).unwrap();
            assert_eq!(kept.len(), props.as_object().unwrap().len(), "{name}: {kept:?} of {props}");
        }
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
        assert_eq!(walls_props(&Level::Missing("Install WSL".into()), CapsLevel::Total)["why"], "wsl");
        assert_eq!(walls_props(&Level::Off, CapsLevel::Total)["level"], "off");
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
        let failed = "sandbox walls: Podman is not installed";
        for props in [walls_props(&Level::Vm, CapsLevel::Each), vm_props("start", true, 1.0), images_props("run", true), walls_failed_props(Some(125), failed).unwrap()] {
            assert_eq!((&props["os"], &props["arch"]), (&json!(os), &json!(arch)));
        }
        // Another program's 125 (podman's own), any other exit and a run still going are no walls failure.
        assert_eq!(walls_failed_props(Some(125), failed).unwrap()["word"], "podman");
        assert!([(Some(125), "Error: no such image"), (Some(1), failed), (Some(137), failed), (None, failed)].into_iter().all(|(code, said)| walls_failed_props(code, said).is_none()));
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
        assert_eq!(walls_props(&Level::Vm, CapsLevel::Watched)["caps"], "watched");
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
        // A plan limit named in the middle (Dec 30 2026: 152 of 1205 turns ended 'error' / 'other').
        for said in ["You've hit your session limit · resets 1pm", "You've hit your weekly limit · resets Mon 9am", "You've reached your Opus limit", "You've hit your Opus 5.6 weekly limit", "5-hour limit reached ∙ resets 3am"] {
            assert_eq!(turn_outcome("error", said), "limit", "{said}");
        }
        for said in ["the file hit your size check", "no limit was set", "Recursion limit exceeded", "claude_code error"] {
            assert_eq!(turn_outcome("error", said), "error", "{said}");
        }
    }

    #[test]
    fn only_duckys_own_failure_is_counted_as_a_crash() {
        assert_eq!(failure_words("list index out of range"), Some(("agent_crash", "crash")));
        assert_eq!(failure_words("The read operation timed out"), Some(("agent_provider", "timeout")));
        assert_eq!(failure_words("Ducky Auto: No AI is connected yet, and Ducky Auto only picks among the AIs you connect."), Some(("agent_setup", "not_found")));
        assert_eq!(failure_words("HTTP 429 Too Many Requests"), None, "its chat.turn is a limit already");
    }

    /// Every text Ducky Auto ends a turn with (uefn-plugin-ducky-auto `backend/`): what it is
    /// counted as, and as whose failure. None may read `other`.
    #[test]
    fn every_way_ducky_auto_stops_has_its_reason() {
        let logins = |why: &str| format!("Ducky Auto stopped: {why}. Only use my logins is on, so nothing was sent to a paid model. Sign in, or change it in Settings → LLMs → Ducky Auto.");
        let check = |said: &str| format!("Ducky Auto: no model answered the check (3 tried; last openai:gpt-6 said {said}). Pick a model under Settings → LLMs → Ducky Auto.");
        let cases = [
            (logins("Claude Code isn't installed or signed in"), "logins_only", "agent_setup"),
            (logins("Codex would bill CODEX_API_KEY, which is set on this PC, and not your plan"), "logins_only", "agent_setup"),
            (logins("openai:gpt-6 is not a login"), "logins_only", "agent_setup"),
            ("Ducky Auto: No AI is connected yet, and Ducky Auto only picks among the AIs you connect. Connect one in Settings → LLMs (an API key, a sign-in or a local model), then send it again.".to_string(), "no_model", "agent_setup"),
            ("Ducky Auto: Openai, gemini sent no list of models. Check the internet connection and the key in Settings → LLMs, then send it again.".to_string(), "no_models", "agent_provider"),
            ("Ducky Auto: None of your connected models can take this chat (it is longer than they can read). Start a new chat, or connect a model that reads more in Settings → LLMs.".to_string(), "context_full", "agent_crash"),
            ("Ducky Auto: gemini gateway is not loaded".to_string(), "not_loaded", "agent_crash"),
            (check("empty answer"), "no_answer", "agent_crash"),
            (check("timed out"), "timeout", "agent_provider"),
            (check("Error code: 401 - invalid key"), "auth", "agent_crash"),
            ("Ducky Auto: gpt-6 failed: m said 500 internal server error; then gemini-4 also failed: error".to_string(), "server_error", "agent_provider"),
            ("Ducky Auto: gpt-6 failed: something new".to_string(), "model_failed", "agent_crash"),
            ("Ducky Auto: gpt-6 failed: KeyError: 'output'".to_string(), "exc_keyerror", "agent_crash"),
            ("Ducky Auto: AttributeError: 'NoneType' has no 'strip'".to_string(), "exc_attributeerror", "agent_crash"),
            ("Ducky Auto: no model answered.".to_string(), "no_answer", "agent_crash"),
        ];
        for (said, reason, whose) in cases {
            assert_eq!(turn_reason(&said), reason, "{said}");
            assert_eq!(failure_words(&said).map(|(start, _)| start), Some(whose), "{said}");
        }
        assert_eq!(turn_reason("MySecretProjectError: boom"), "other", "only the listed classes are named");
    }

    #[test]
    fn a_tool_answer_and_a_command_are_one_word_each() {
        assert_eq!((no_kind("Path is outside the allowed folders"), no_kind("Editor busy, try later"), no_kind("")), ("folder", "busy", "other"));
        // web_fetch's: the counter read only 'other' after its refusal changed its words on Dec 28 2026.
        assert_eq!((no_kind("url was not in this chat's search results, on a page read here, or typed by the user"), no_kind("http 404: the page is gone"), no_kind("page had no text"), no_kind("dns failed")), ("rule", "missing", "missing", "offline"));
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
    fn revision_gpu_and_remote_props() {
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

    /// An app on a data folder of its own.
    fn own_api() -> (std::sync::Arc<Api>, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("ducky-usage-{}", crate::api::uuid4()));
        std::fs::create_dir_all(&dir).unwrap();
        (Api::new(std::sync::Arc::new(crate::store::http::Repos::new(dir.clone())), HashMap::new()), dir)
    }

    /// The `(name, props)` it queued.
    async fn queued(api: &Api, dir: &std::path::Path) -> Vec<(String, Value)> {
        let rows = events::oldest(api.repos.store().await.unwrap(), KIND.into(), 50).await.unwrap();
        let _ = std::fs::remove_dir_all(dir);
        rows.iter().map(|row| (text(&row["payload"]["name"]), row["payload"]["props"].clone())).collect()
    }

    #[tokio::test]
    async fn a_turn_says_what_it_waited_on() {
        let (api, dir) = own_api();
        run_begin(&api, "r-waits", "c-waits", "claude_code", "anthropic", "claude-opus-5-5").await;
        turn_waits("r-waits", &json!({"first_s": 4.2, "quiet_s": 58.0, "why": "compacting"}));
        turn_waits("r-waits", &Value::Null); // an end with nothing to say keeps what it has
        run_end(&api, "r-waits", "done", "", "").await;
        run_begin(&api, "r-quick", "c-waits", "codex", "openai", "gpt-6-luna").await;
        run_end(&api, "r-quick", "done", "", "").await;
        let sent = queued(&api, &dir).await;
        assert_eq!(sent.iter().filter(|(name, _)| name == "chat.turn").count(), 2, "{sent:?}");
        let waits: Vec<&Value> = sent.iter().filter(|(name, _)| name == "turn.wait").map(|(_, props)| props).collect();
        assert_eq!((waits.len(), &waits[0]["provider"], &waits[0]["why"]), (1, &json!("claude"), &json!("compacting")));
        assert!(waits[0].get("first").is_some() && waits[0].get("quiet").is_some(), "{waits:?}");
    }

    #[tokio::test]
    async fn a_gateways_crash_says_why_and_which_release_of_its_plugin_it_was() {
        let (api, dir) = own_api();
        let plugin = dir.join("uefn_plugins").join("ducky-auto");
        std::fs::create_dir_all(&plugin).unwrap();
        std::fs::write(plugin.join("plugin.json"), r#"{"id": "ducky-auto", "version": "1.14.7"}"#).unwrap();
        agent_crash(&api, "ducky_auto", "Ducky Auto: gemini gateway is not loaded", Some(false)).await;
        agent_crash(&api, "anthropic", "list index out of range", None).await;
        let sent: Vec<Value> = queued(&api, &dir).await.into_iter().filter(|(name, _)| name == "error.code").map(|(_, props)| props).collect();
        assert_eq!(sent.len(), 2, "{sent:?}");
        assert_eq!((&sent[0]["code"], &sent[0]["at"], &sent[0]["plugin_v"], &sent[0]["first_token"]), (&json!("agent_crash_ducky_auto"), &json!("not_loaded"), &json!("1.14.7"), &json!("n")));
        assert!(sent[1].get("plugin_v").is_none(), "{sent:?}");
    }

    #[tokio::test]
    async fn a_uefn_link_counts_once_per_change_and_a_lost_one_says_why() {
        let (api, dir) = own_api();
        for (mode, open) in [("offline", None), ("online", Some(true)), ("online", Some(true)), ("wedged", Some(true)), ("online", Some(true)), ("offline", Some(false)), ("online", Some(true)), ("offline", Some(true))] {
            uefn_mode(&api, mode, open).await;
        }
        let said: Vec<Value> = queued(&api, &dir).await.into_iter().filter(|(name, _)| name == "uefn.connect").map(|(_, props)| props).collect();
        let (up, down) = (json!({"ok": "yes"}), |reason: &str| json!({"ok": "no", "reason": reason}));
        assert_eq!(said, [up.clone(), down("timeout"), up.clone(), down("not_running"), up, down("lost")]);
    }

    /// The `(name, props)` one start queues, with the run before marked as still running.
    async fn opened_after(before: Before) -> Vec<(String, Value)> {
        let (api, dir) = own_api();
        let store = api.repos.store().await.unwrap();
        // An id is there already: a fresh one's first open is sent to the Store at once.
        for (key, value) in [(META_INSTALL, "0123456789abcdef0123456789abcdef"), (META_RUNNING, "1"), (META_LAST_VERSION, "1.2.551"), (META_LAST_SEEN, r#"{"stage": "", "uptime_s": 40}"#)] {
            kv::meta_set(store, key.into(), value.into()).await.unwrap();
        }
        app_opened(&api, &before, None).await;
        queued(&api, &dir).await
    }

    #[tokio::test]
    async fn starting_beside_an_open_ducky_is_no_crash() {
        let sent = opened_after(Before { how: "alive".into(), ..Before::default() }).await;
        assert!(!sent.iter().any(|(name, _)| name == "error.code" || name == "app.ended"), "{sent:?}");
        assert!(sent.iter().any(|(name, _)| name == "app.open"), "{sent:?}");
        // Nor an install: the saved version, 1.2.551, is the open Ducky's. After a run that ended it is.
        assert!(!sent.iter().any(|(name, _)| name == "update.installed"), "{sent:?}");
        let after = opened_after(Before { end: "closed".into(), how: "closed".into(), ..Before::default() }).await;
        assert!(after.iter().any(|(name, props)| name == "update.installed" && props["from"] == "1.2.551"), "{after:?}");
    }

    #[tokio::test]
    async fn a_crash_says_how_far_the_run_got_and_how_it_ended() {
        let sent = opened_after(Before { how: "running".into(), stage: "hello".into(), ..Before::default() }).await;
        let crash = &sent.iter().find(|(name, _)| name == "error.code").expect("one crash").1;
        assert_eq!(crash, &json!({"code": "app_unclean_exit", "where": "ui", "kind": "crash", "version": "1.2.551", "how": "running", "stage": "hello", "uptime": "1m"}));
        assert_eq!(sent.iter().find(|(name, _)| name == "app.ended").expect("its end").1, json!({"how": "running", "uptime": "1m", "v": "1.2.551"}));
        // A stage no list holds still reads as a stage; a run that closed is no crash.
        let odd = opened_after(Before { how: "native".into(), stage: "made_up".into(), code: "xc0000005".into(), ..Before::default() }).await;
        assert_eq!(odd.iter().find(|(name, _)| name == "error.code").unwrap().1["at"], "xc0000005");
        assert_eq!(odd.iter().find(|(name, _)| name == "error.code").unwrap().1["stage"], "other");
        let closed = opened_after(Before { end: "closed".into(), how: "closed".into(), stage: "page_started".into(), ..Before::default() }).await;
        assert!(!closed.iter().any(|(name, _)| name == "error.code"), "{closed:?}");
    }

    /// Words other parts send: each is on the list, and a word on no list is still dropped.
    #[test]
    fn the_new_words_pass_and_a_word_on_no_list_is_dropped() {
        use super::super::{knows, validate};
        for why in ["ai", "slow", "steps", "broke", "other"] {
            assert!(knows("setup.rating", "why", why), "{why}");
            assert_eq!(validate("setup.rating", &fields(json!({"stars": "2", "why": why}))), Some(fields(json!({"stars": "2", "why": why}))));
        }
        for stage in ["webview_ready", "page_loaded", "page_error", "page_missing", "in_tray"] {
            assert!(knows("error.code", "stage", stage) && BOOT_STAGES.contains(&stage), "{stage}");
            assert_eq!(validate("error.code", &fields(json!({"code": "app_unclean_exit", "stage": stage})))
                .and_then(|kept| kept.get("stage").cloned()), Some(json!(stage)));
        }
        for answer in ["retry", "continue", "cancel", "auto"] {
            assert_eq!(validate("pc.low_memory_start", &fields(json!({"answer": answer}))), Some(fields(json!({"answer": answer}))));
        }
        assert_eq!(validate("setup.rating", &fields(json!({"stars": "2", "why": "too many popups"}))), Some(fields(json!({"stars": "2"}))));
        assert_eq!(validate("error.code", &fields(json!({"stage": "page_crashed"}))), Some(Map::new()));
        assert_eq!(validate("pc.low_memory_start", &fields(json!({"answer": "later", "free_gb": 2}))), Some(Map::new()));
        assert!(!knows("setup.rating", "why", "bugs") && validate("pc.low_memory", &Map::new()).is_none());
        // The last run's stage reads back as itself, not as `other`.
        assert_eq!(last_seen(Some(r#"{"stage": "page_missing"}"#))["stage"], "page_missing");
    }

    #[tokio::test]
    async fn the_low_memory_card_sends_its_answer_only() {
        let (api, dir) = own_api();
        low_memory_start(&api, "continue").await;
        low_memory_start(&api, "C:/Users/x").await;
        let sent: Vec<Value> = queued(&api, &dir).await.into_iter().filter(|(name, _)| name == "pc.low_memory_start").map(|(_, props)| props).collect();
        assert_eq!(sent, [json!({"answer": "continue"}), json!({})]);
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
