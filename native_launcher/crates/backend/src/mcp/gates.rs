//! What runs around a tool call the Rust tool table serves (`shared_mcp._call_tool` and
//! `server.ProtectedFastMCP._guarded_call`), in their order:
//!
//! 1. the chat's mode (agent / ask / plan) from the host's turn checkpoint, never from the
//!    client (`call_mode.calling_mode`), and its block (`plan_safe.mode_tool_block_reason`);
//!    in Ask and Plan, Claude Code's permission prompt is answered from the mode first
//!    ([`mode_answer`], `plan_safe.mode_permission_answer`);
//! 2. strict file protection's audited tools (`ai_ignore.require_safe_tool`);
//! 3. a write waits while the chat has a question open (`rpc.wait_for_question_answers`);
//! 4. an unnamed chat names itself first (`chat_title.require_self_name`);
//! 5. after the call: a check that passed is kept as the run's evidence
//!    (`verify_evidence.record_result`), a plugin's or Epic's change goes into the run's
//!    Changes (`tool_record.record_tool_result`) and the call is counted
//!    (`usage_stats.tool_done`); a tool failing the same way a third time in a row gets the
//!    hammer guard's STOP words on its answer (`hammer_guard`, around `tools._execute_tool`),
//!    and a change in a chat with a step to tick gets the plan's tick line
//!    (`tools._with_plan_tick_nudge`).
//!
//! Each refusal is the words Python's exception carries: the agent reads them as the
//! call's error text. The tools in the table are all bare names (no `ducky_call_tool`,
//! no `server__tool`), which is all [`mode_block_reason`] has to judge.

use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};

use super::limits::QUICK_READS;
use crate::api::Api;
use crate::files::lanes::{self, Env, LanePolicy};
use crate::files::writer::Ctx;
use crate::store::pyjson::{pystr, truthy};

/// `plan_safe.ASK_READ_TOOLS`.
pub const ASK_READ_TOOLS: &[&str] = &[
    "workspace_read_file", "workspace_read_files", "workspace_list_dir", "workspace_tree", "workspace_search",
    "workspace_find", "workspace_file_outline", "view_image", "workspace_list_verse_errors", "workspace_editor_get_state",
    "web_search", "web_fetch", "web_video", "web_github", "sandbox_open", "sandbox_look", "sandbox_output", "sandbox_stack_logs",
    "sandbox_inventory", "sandbox_inspect_service", "sandbox_job_status", "sandbox_events", "sandbox_stats",
    "sandbox_image_search", "sandbox_image_report", "sandbox_revisions", "sandbox_connections",
    "ducky_health", "ducky_get_tools", "ducky_find_tools", "ducky_find", "ducky_get_plan", "ducky_list_plans", "ducky_get_plan_template",
    "ducky_list_plan_templates", "code_list_errors", "ducky_get_errors", "ducky_read_tool_spill", "ducky_get_status",
    "ducky_get_local_project", "ducky_list_projects", "ducky_list_chats", "ducky_list_archive", "ducky_read_chat",
    "ducky_terminal_list", "ducky_terminal_read_output", "ping", "get_project_info", "get_level_info",
    "get_viewport_camera", "get_all_actors", "get_selected_actors", "get_actor_properties", "list_actor_components",
    "list_assets", "search_assets", "get_asset_info", "get_selected_assets", "does_asset_exist", "get_log",
    "get_editor_log", "list_verse_digests", "list_verse_types", "list_verse_devices", "list_verse_modules",
    "search_verse_digest", "get_verse_api",
];
/// Reads a quick helper may call beside [`ASK_READ_TOOLS`] (its list is the `anthropic`
/// plugin's `quick_helper.TOOLS`, whose test reads both of these).
pub const HELPER_READS: &[&str] = &["workspace_git", "skill_search", "skill_read_subskill", "project_memory_list", "project_memory_get"];
/// `plan_safe.PLAN_BOOKKEEPING_TOOLS`.
pub const PLAN_BOOKKEEPING_TOOLS: &[&str] = &[
    "ducky_create_plan", "ducky_update_plan", "ducky_plan_add_node", "ducky_plan_update_node", "ducky_plan_delete_node",
    "ducky_plan_move_node", "ducky_ask_user", "ducky_rename_self",
];
/// A card the person sends or closes: it changes nothing, so every mode may open it.
pub const FEEDBACK_CARD: &str = "ducky_feedback_card";
/// `ai_ignore.SAFE_TOOLS`.
pub const SAFE_TOOLS: &[&str] = &[
    "workspace_read_file", "workspace_read_files", "workspace_file_outline", "view_image", "workspace_list_dir",
    "workspace_tree", "workspace_search", "workspace_find", "workspace_write_file", "workspace_edit_file",
    "workspace_multi_edit", "workspace_replace_lines", "workspace_move_file", "workspace_delete_file", "ducky_ask_user",
    "ducky_rename_self", "ducky_create_plan", "ducky_plan_update_node", FEEDBACK_CARD,
];
const EXTERNAL_AGENTS: &[&str] = &["codex", "claude_code", "cursor"];

pub const NO_CHECKPOINT: &str = "Cannot determine calling chat mode: no matching host turn checkpoint";
pub const STRICT_BLOCKED: &str =
    "AI_FILE_PROTECTION: this tool is blocked in strict protection mode. Use guarded workspace tools; only the user can change protection.";
pub const NO_PANEL: &str = "Cannot verify the user's answers: panel unavailable. Task tools remain blocked.";
pub const NAME_FIRST: &str = "Call ducky_rename_self first with a 2–4 word task name, then retry this tool.";
/// One bounded wait of the question gate; it loops until no question is open.
const QUESTION_ROUND: Duration = Duration::from_secs(5);
/// How long a write waits on a question whose ask call is gone before it is refused.
const QUESTION_BOUND: Duration = Duration::from_secs(60);
const RUNS_MAX: usize = 256;
const NAMED_MAX: usize = 512;

/// (conv_id, run_id) -> the run's mode; only a found checkpoint is kept.
static MODES: LazyLock<Mutex<HashMap<(String, String), String>>> = LazyLock::new(Mutex::default);
/// Chats seen with a real title: a named chat is never unnamed by a tool call.
static NAMED: LazyLock<Mutex<Vec<String>>> = LazyLock::new(Mutex::default);
/// (conv_id, tool) -> its last call failed (`usage_stats._last_failed`).
static LAST_FAILED: LazyLock<Mutex<HashMap<(String, String), bool>>> = LazyLock::new(Mutex::default);
/// conv_id -> words for the answer [`with_steer`] hands back next (the hammer guard's STOP,
/// the plan's tick line): the steps after a call see its name, the answer's last step only
/// the chat.
static NOTES: LazyLock<Mutex<HashMap<String, Vec<String>>>> = LazyLock::new(Mutex::default);
/// conv_id -> when its last tool lookup came back empty, until a call started after it works.
static MISSED: LazyLock<Mutex<HashMap<String, Instant>>> = LazyLock::new(Mutex::default);

fn field(identity: &Value, key: &str) -> String {
    identity[key].as_str().unwrap_or_default().trim().to_string()
}

/// A quick helper calls, on the connection marked as its own (`mcp::server`).
pub fn is_helper(identity: &Value) -> bool {
    identity["helper"] == true
}

/// What a quick helper hears for a tool that is no read. None: it may call it.
pub fn helper_refusal(name: &str) -> Option<String> {
    let reads = ASK_READ_TOOLS.contains(&name) || HELPER_READS.contains(&name);
    (!reads).then(|| format!("A quick helper only looks things up, and {name} is not one of its reads. Say in your answer what has to be done; the agent that sent you does it."))
}

/// `is_placeholder_title`: a name the app gave ("New ducky 3", "Group"), never chosen.
/// ponytail: `api::chat_doc::is_placeholder` is the same rule, private to `api`.
pub fn is_placeholder(title: &str) -> bool {
    let lowered = title.trim().to_lowercase();
    let name = lowered.trim_end_matches(|c: char| c.is_ascii_digit()).trim_end();
    let new = name.strip_prefix("new").map(str::trim_start);
    lowered.is_empty() || matches!(name, "ducky" | "chat" | "group" | "subagent" | "sub-agent") || matches!(new, Some("ducky" | "chat"))
}

/// The chat without its messages.
async fn chat(api: &Api, conv_id: &str) -> Option<Value> {
    let who = api.repos.who().await.ok()?;
    api.repos.chats().await.ok()?.conv_get(who, conv_id.to_string(), None, false).await.ok().flatten()
}

async fn run_reply(api: &Api, conv_id: &str, run_id: &str) -> Option<Value> {
    let who = api.repos.who().await.ok()?;
    api.repos.chats().await.ok()?.run_reply(who, conv_id.to_string(), run_id.to_string()).await.ok().flatten()
}

/// The run's requested mode from its checkpoint: the last assistant message of that run.
pub fn checkpoint_mode(messages: &Value, run_id: &str) -> String {
    let found = messages.as_array().into_iter().flatten().rev().find(|m| m["role"] == "assistant" && m["run_id"].as_str() == Some(run_id));
    // Older Agent checkpoints predate requested_mode.
    found.map(|m| m["requested_mode"].as_str().filter(|mode| !mode.is_empty()).unwrap_or("agent").to_string()).unwrap_or_default()
}

/// `calling_mode`: the host-written checkpoint's mode; an outside agent with none is refused.
pub async fn calling_mode(api: &Api, identity: &Value) -> Result<String, String> {
    let (conv_id, run_id) = (field(identity, "conv_id"), field(identity, "run_id"));
    if !conv_id.is_empty() && !run_id.is_empty() {
        let key = (conv_id.clone(), run_id.clone());
        let kept = MODES.lock().unwrap_or_else(|e| e.into_inner()).get(&key).cloned();
        let mode = match kept {
            Some(mode) => mode,
            None => {
                // Only that run's row: until its first reply is saved every call asks again, and
                // each time the whole chat was opened for it (50 MB and more, several at once).
                let reply = run_reply(api, &conv_id, &run_id).await;
                let mode = checkpoint_mode(&json!(reply.as_slice()), &run_id);
                if !mode.is_empty() {
                    let mut modes = MODES.lock().unwrap_or_else(|e| e.into_inner());
                    if modes.len() >= RUNS_MAX {
                        modes.clear(); // ponytail: Python drops the oldest; a run's mode is read again cheaply
                    }
                    modes.insert(key, mode.clone());
                }
                mode
            }
        };
        if !mode.is_empty() {
            return Ok(mode);
        }
    }
    if EXTERNAL_AGENTS.contains(&field(identity, "coding_agent").as_str()) {
        return Err(NO_CHECKPOINT.into());
    }
    Ok("agent".into())
}

/// `mode_tool_block_reason` for a bare tool name the catalog has.
pub fn mode_block_reason(mode: &str, name: &str) -> String {
    let blocked = |label: &str| format!("blocked in {label} mode: tool is not a verified read operation");
    match mode {
        "agent" => String::new(),
        "ask" | "plan" if name == FEEDBACK_CARD => String::new(),
        "ask" if ASK_READ_TOOLS.contains(&name) => String::new(),
        "ask" => blocked("Ask"),
        "plan" if ASK_READ_TOOLS.contains(&name) || PLAN_BOOKKEEPING_TOOLS.contains(&name) => String::new(),
        "plan" => blocked("Plan"),
        _ => "blocked: invalid agent mode".into(),
    }
}

async fn settings(api: &Api) -> Map<String, Value> {
    match api.repos.settings().await {
        Ok(settings) => settings.load_fields().await.unwrap_or_default(),
        Err(_) => Map::new(),
    }
}

/// `require_safe_tool`.
pub fn safe_tool_refusal(strict: bool, name: &str) -> Option<&'static str> {
    (strict && !SAFE_TOOLS.contains(&name)).then_some(STRICT_BLOCKED)
}

/// The refusal a write gets when the chat's question has waited past `bound`.
fn question_open(asked_at: f64) -> String {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64());
    let minutes = ((now - asked_at).max(0.0) / 60.0).round() as u64;
    format!("Your question to the person is still open (asked {minutes} minutes ago). Reads work; writes wait for the answer. End your turn.")
}

/// `wait_for_question_answers`: returns once the chat has no open question. After `bound`
/// a question whose ask call is gone refuses the write; one beside a live ask call waits on.
async fn wait_for_answers(api: &Api, conv_id: &str, bound: Duration) -> Result<(), String> {
    use crate::panel_rest::ui_rpc;
    let started = Instant::now();
    loop {
        let left = bound.saturating_sub(started.elapsed());
        let round = if left.is_zero() { QUESTION_ROUND } else { QUESTION_ROUND.min(left) };
        match ui_rpc::question_gate(api, conv_id, round).await {
            Ok(false) => return Ok(()),
            Ok(true) => {}
            Err(_) => return Err(NO_PANEL.into()),
        }
        if started.elapsed() >= bound {
            match ui_rpc::open_question(conv_id).await {
                None => return Ok(()),
                Some((_, true)) => {}
                Some((asked_at, false)) => return Err(question_open(asked_at)),
            }
        }
    }
}

fn remember_named(conv_id: &str) {
    let mut named = NAMED.lock().unwrap_or_else(|e| e.into_inner());
    if !named.iter().any(|c| c == conv_id) {
        named.push(conv_id.to_string());
        if named.len() > NAMED_MAX {
            named.remove(0);
        }
    }
}

/// `require_self_name`.
async fn self_name_refusal(api: &Api, mode: &str, name: &str, conv_id: &str, auto_title: bool) -> Option<&'static str> {
    if mode == "ask" || conv_id.is_empty() || name == "ducky_rename_self" {
        return None;
    }
    if NAMED.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|c| c == conv_id) {
        return None;
    }
    let doc = chat(api, conv_id).await?;
    let title = pystr(&doc["title"]);
    if !is_placeholder(&title) {
        remember_named(conv_id);
        return None;
    }
    auto_title.then_some(NAME_FIRST)
}

/// Every gate before the call: the refusal text, or None to run it.
pub async fn before(api: &Api, name: &str, identity: &Value) -> Option<String> {
    before_with(api, name, identity, |mode| mode_block_reason(mode, name)).await
}

/// [`before`] with the mode's block from `block(mode)`: `ducky_call_tool` judges it against
/// the tool it runs, with the catalog (`toolsets::mode_tool_block_reason`).
pub async fn before_with(api: &Api, name: &str, identity: &Value, block: impl FnOnce(&str) -> String) -> Option<String> {
    let mode = match calling_mode(api, identity).await {
        Ok(mode) => mode,
        Err(why) => return Some(why),
    };
    let reason = block(&mode);
    if !reason.is_empty() {
        return Some(reason);
    }
    let settings = settings(api).await;
    if let Some(why) = safe_tool_refusal(settings.get("ai_ignore_strict").is_some_and(truthy), name) {
        return Some(why.into());
    }
    let conv_id = field(identity, "conv_id");
    if conv_id.is_empty() {
        return None;
    }
    // A read changes nothing, so it never waits for the person's answer.
    if !QUICK_READS.contains(&name) {
        if let Err(why) = wait_for_answers(api, &conv_id, QUESTION_BOUND).await {
            return Some(why);
        }
    }
    let auto_title = settings.get("chat_auto_title").is_none_or(truthy);
    self_name_refusal(api, &mode, name, &conv_id, auto_title).await.map(str::to_string)
}

/// The tools the mode judges a prompt's target against: the table's, and the prompt itself.
fn prompt_catalog() -> crate::agent::turn::toolsets::Catalog {
    use crate::agent::turn::toolsets::PERMISSION_PROMPT_TOOL;
    let mut catalog: crate::agent::turn::toolsets::Catalog = crate::tools::offered().into_iter().map(|tool| (pystr(&tool["name"]), tool)).collect();
    catalog.entry(PERMISSION_PROMPT_TOOL).or_insert_with(|| json!({"name": PERMISSION_PROMPT_TOOL}));
    catalog
}

/// The words a team member's write outside its lane gets from a tool the writer never sees:
/// `create_project_verse_file`, `create_project_file`, `rename_` / `move_` /
/// `delete_project_entry` and `verse_test_scaffold` write over the listener or their own
/// way, so the writer's lane policy never judged them. The `workspace_*` tools are left to
/// the writer, which refuses with the same words. Epic's calls and every tool that writes
/// no project path return before any lookup, so none waits on this.
pub async fn lane_refusal(api: &Api, name: &str, arguments: &Value, identity: &Value) -> Option<String> {
    let args = arguments.as_object()?;
    let called = if name == "ducky_call_tool" { args.get("name").and_then(Value::as_str).unwrap_or_default() } else { name };
    if called.starts_with("unreal__") {
        return None;
    }
    let (tool, paths) = lanes::extract_paths(name, args);
    if paths.is_empty() || tool.starts_with("workspace_") {
        return None;
    }
    let conv_id = field(identity, "conv_id");
    if conv_id.is_empty() {
        return None;
    }
    let saved = settings(api).await.get("write_lanes_mode").map(pystr).unwrap_or_default();
    if lane_mode(&saved) != lanes::MODE_ENFORCE {
        return None;
    }
    let member = crate::tools::core::edit::tick_lane(identity, &conv_id).await;
    lane_words(&saved, member, name, args, &conv_id, &field(identity, "leader_conv_id"))
}

/// The writer's lane mode for a saved setting (`Writing::of`): one it doesn't know is shadow.
fn lane_mode(saved: &str) -> &'static str {
    match saved.trim().to_lowercase().as_str() {
        lanes::MODE_OFF => lanes::MODE_OFF,
        lanes::MODE_ENFORCE => lanes::MODE_ENFORCE,
        _ => lanes::MODE_SHADOW,
    }
}

/// [`lane_refusal`] once the member's lane is looked up (None: no member, or no lane).
/// Only enforce refuses, as in the writer.
fn lane_words(saved_mode: &str, member: Option<(Env, Vec<String>)>, name: &str, args: &Map<String, Value>, conv_id: &str, leader: &str) -> Option<String> {
    let (env, lane) = member?;
    let policy = LanePolicy { mode: lane_mode(saved_mode).into(), env };
    let ctx = Ctx { lane: Some(lane), leader_conv_id: leader.to_string(), ..Ctx::agent(conv_id) };
    lanes::lane_block_reason(&policy, Some(&ctx), name, args).map(|decision| decision.reason)
}

/// A whole tool result before the gates, as `shared_mcp._call_tool` and
/// `server._guarded_call` gave one, else None. A team member's write outside its lane is
/// refused ([`lane_refusal`]). Claude Code's `ducky_permission_prompt` in Ask or Plan mode
/// is answered: a target the mode allows goes ahead without a card, any other is denied
/// with the mode's reason. The prompt is no read itself, so [`before`] refuses it and
/// Claude reported every read as blocked. Agent mode leaves the prompt to the person's card.
/// Runs before [`before`].
pub async fn mode_answer(api: &Api, name: &str, arguments: &Value, identity: &Value) -> Option<Value> {
    use crate::agent::turn::toolsets::{mode_permission_answer, PERMISSION_PROMPT_TOOL};
    if let Some(why) = lane_refusal(api, name, arguments, identity).await {
        return Some(json!({"content": [{"type": "text", "text": why}], "isError": true}));
    }
    // Every other call skips the mode lookup.
    if !name.ends_with(PERMISSION_PROMPT_TOOL) {
        return None;
    }
    // Claude Code asks before each quick helper, in every mode: a helper only reads.
    if matches!(arguments["tool_name"].as_str(), Some("Agent" | "Task")) {
        let answer = crate::panel_chats::helpers::may_start(&field(identity, "conv_id"), arguments);
        return Some(json!({"content": [{"type": "text", "text": answer.to_string()}], "isError": false}));
    }
    let mode = calling_mode(api, identity).await.ok().filter(|mode| mode != "agent")?;
    let text = mode_permission_answer(&mode, name, arguments, &prompt_catalog())?;
    Some(json!({"content": [{"type": "text", "text": text}], "isError": false}))
}

/// The first text of a result.
fn first_text(result: &Value) -> String {
    let blocks = result["content"].as_array().into_iter().flatten();
    blocks.filter(|b| b["type"] == "text").map(|b| pystr(&b["text"])).next().unwrap_or_default()
}

/// `shared_mcp._refused`: `{"ok": false…` or `ERROR…` without isError.
pub fn refused(result: &Value) -> bool {
    let text: String = first_text(result).chars().take(200).collect();
    let text = text.trim_start();
    text.starts_with("ERROR") && text[5..].chars().next().is_none_or(|c| !c.is_alphanumeric() && c != '_')
        || text.strip_prefix('{').is_some_and(|rest| {
            let rest = rest.trim_start();
            rest.strip_prefix("\"ok\"").is_some_and(|rest| rest.trim_start().strip_prefix(':').is_some_and(|v| v.trim_start().starts_with("false")))
        })
}

/// `usage_stats.fail_of`: the "fail" word of a JSON answer.
pub(crate) fn fail_of(text: &str) -> String {
    let s = text.trim_start();
    if !s.starts_with('{') || !s.contains("\"fail\"") {
        return String::new();
    }
    serde_json::from_str::<Value>(s).ok().filter(|d| truthy(&d["fail"])).map(|d| pystr(&d["fail"])).unwrap_or_default()
}

/// The `tool.call` count's props (`_usage_tool_done` + `usage_stats.tool_done`). A refusal or
/// an error says what it was about in one `no` word (`usage_events::no_kind`), as Python's
/// `said` does: without it ducky_call_tool's own refusals were 300 a day with no reason.
/// A tool's own `fail` word that the usage list doesn't hold would be dropped with the reason
/// in it (1.2.551: every Epic `args` and `editor_error`): it counts as `error` or `refused`,
/// and `no` says what it was about.
/// The run's tool/fail counters are the agent runner's.
pub fn tool_call_props(name: &str, conv_id: &str, result: &Value, seconds: f64, timed_out: bool) -> Map<String, Value> {
    let ok = !timed_out && !truthy(&result["isError"]) && !refused(result);
    let mut props = Map::new();
    props.insert("tool".into(), json!(name));
    props.insert("ok".into(), json!(ok));
    props.insert("duration_s".into(), json!(seconds));
    if !ok {
        let text = first_text(result);
        let low = text.chars().take(500).collect::<String>().to_lowercase();
        let word = fail_of(&text);
        let knows = |prop: &str| crate::api::usage::knows("tool.call", prop, &word);
        let fail = if timed_out {
            "timeout"
        } else if knows("fail") {
            word.as_str()
        } else if !word.is_empty() {
            if truthy(&result["isError"]) { "error" } else { "refused" }
        } else if low.contains("command failed (exit code") {
            "exit_nonzero"
        } else if refused(result) || low.contains("refused") || low.contains("belongs to") {
            "refused"
        } else {
            "error"
        };
        let why = match fail {
            "exit_nonzero" => "exit_code",
            "refused" => "refused",
            _ => "error",
        };
        if ["refused", "error"].contains(&fail) && !text.is_empty() {
            let no = if knows("no") { word.as_str() } else { crate::api::usage_events::no_kind(&text) };
            props.insert("no".into(), json!(no));
        }
        props.insert("fail".into(), json!(fail));
        props.insert("why".into(), json!(why));
    }
    if !conv_id.is_empty() {
        let mut last = LAST_FAILED.lock().unwrap_or_else(|e| e.into_inner());
        if last.insert((conv_id.to_string(), name.to_string()), !ok).unwrap_or(false) {
            props.insert("after_fail".into(), json!("yes"));
        }
        if last.len() > 2000 {
            last.clear();
        }
    }
    props
}

/// The program behind a tool whose changes nothing else writes down (`plugin_for_tool`): the
/// plugin that owns it, "uefn" for Epic's, "ducky" for another nested server's. None: a
/// built-in tool, which journals its own.
fn changes_as(name: &str) -> Option<String> {
    if let Some((server, _)) = name.split_once("__") {
        return Some(if server == "unreal" { "uefn" } else { "ducky" }.to_string());
    }
    let rows = crate::plugins::pool()?.for_tool(name).cached_tools();
    rows.iter().find(|row| row["name"] == name).map(|row| Some(pystr(&row["plugin"])).filter(|p| truthy(&row["plugin"]) && !p.is_empty()).unwrap_or_else(|| "ducky".into()))
}

/// After the call: keep a passed check for the run, list what it changed, and count the call.
pub async fn after(api: &Api, name: &str, arguments: &Value, identity: &Value, result: &Value, started: Instant, timed_out: bool) {
    let scope = (field(identity, "conv_id"), field(identity, "run_id"));
    if !timed_out {
        crate::agent::turn::evidence::record_result(&crate::app_data_dir(), &scope, name, arguments, result).await;
    }
    finish(api, name, arguments, identity, result, started.elapsed().as_secs_f64(), timed_out).await;
}

/// [`after`] past the run's evidence, which lives in the app's own data folder.
async fn finish(api: &Api, name: &str, arguments: &Value, identity: &Value, result: &Value, seconds: f64, timed_out: bool) {
    let scope = (field(identity, "conv_id"), field(identity, "run_id"));
    let props = tool_call_props(name, &scope.0, result, seconds, timed_out);
    if !is_helper(identity) {
        // Both leave words for the chat's agent, which made neither this call nor this mistake.
        note_streak(&scope.0, name, result, props["ok"] == true);
        let missed = missed_lookup(name, result);
        // Ask and Plan mode have no work to go on with.
        if !missed || calling_mode(api, identity).await.is_ok_and(|mode| mode == "agent") {
            note_missed(&scope.0, missed, props["ok"] == true, seconds);
        }
        note_tick(api, identity, &scope.0, name, props["ok"] == true).await;
    }
    if let Some(program) = Some(scope.1).filter(|run| !run.is_empty() && !timed_out).and_then(|_| changes_as(name)) {
        // Beside the answer: the journal never holds up a tool's reply.
        let (who, name, args, said, ok) = (identity.clone(), name.to_string(), arguments.clone(), first_text(result), props["ok"] == true);
        tokio::spawn(async move { crate::files::tool_record::record_tool_result(who, &name, &args, &said, ok, &program).await });
    }
    count(api, name, arguments, props).await;
}

/// The tool's arguments as agents are offered them, for the STOP words.
fn schema_of(name: &str) -> Option<Value> {
    crate::tools::listing(name).map(|tool| tool["inputSchema"].clone()).filter(|schema| !schema.is_null())
}

/// The hammer guard on every agent's call: without it an agent retried one failing tool for
/// dozens of calls. Per chat, so one chat's failures never stop another. Epic's answers
/// already carry [`super::nested`]'s repeat line, and one answer never says it twice.
fn note_streak(conv_id: &str, name: &str, result: &Value, ok: bool) {
    use crate::agent::turn::lanes;
    if conv_id.is_empty() || name.starts_with("unreal__") {
        return;
    }
    if ok {
        lanes::note_success(conv_id, name);
        return;
    }
    let error = first_text(result);
    // The person's Stop is not the tool failing, and neither is work that still goes on.
    if error.trim() == "Cancelled" || says_busy(&error) {
        return;
    }
    let times = lanes::note_failure(conv_id, name, &streak_error(&error));
    if !lanes::should_stop(times) {
        return;
    }
    leave_note(conv_id, lanes::stop_words(name, times, schema_of(name).as_ref()));
}

/// A lookup that found no such tool, toolset or skill page. UEFN being closed or silent is
/// none: only the person can change that.
fn missed_lookup(name: &str, result: &Value) -> bool {
    let said = first_text(result);
    match name {
        "ducky_get_tools" => {
            let answer: Value = serde_json::from_str(said.trim()).unwrap_or_default();
            truthy(&result["isError"]) || answer["found"] == false || answer["total"] == 0
        }
        "skill_search" | "skill_read_subskill" => truthy(&result["isError"]) || refused(result),
        // Epic's own "Toolset 'X' not found" comes as text ([`super::nested`]).
        _ => (name == "ducky_call_tool" || name.starts_with("unreal__")) && (fail_of(&said) == "not_found" || said.starts_with("Epic MCP: ")),
    }
}

/// Keep a chat's miss until a later call works. A call sent beside the lookup says nothing
/// about it, so one that began before the miss leaves it.
fn note_missed(conv_id: &str, missed: bool, ok: bool, seconds: f64) {
    if conv_id.is_empty() {
        return;
    }
    let mut all = MISSED.lock().unwrap_or_else(|e| e.into_inner());
    let now = Instant::now();
    if missed {
        if all.len() >= NAMED_MAX && !all.contains_key(conv_id) {
            all.clear();
        }
        all.insert(conv_id.to_string(), now);
    } else if ok && all.get(conv_id).is_some_and(|at| now.duration_since(*at).as_secs_f64() > seconds) {
        all.remove(conv_id);
    }
}

/// Whether the chat's turn ended on a lookup that found nothing, with no call that worked
/// after it (`teams::deliver` starts such a chat once more). Forgets it.
pub fn take_missed(conv_id: &str) -> bool {
    MISSED.lock().unwrap_or_else(|e| e.into_inner()).remove(conv_id).is_some()
}

/// A JSON answer of `"code": "busy"`: the work goes on by itself and the agent is told to call
/// again (`sandbox_stack_up` while the VM wakes), so STOP under it would say the opposite.
fn says_busy(text: &str) -> bool {
    serde_json::from_str::<Value>(text.trim()).is_ok_and(|answer| answer["code"] == "busy")
}

/// What a failure says, for its streak. [`lanes::normalize_error`] drops quoted text, which in
/// a JSON answer is every string: each `{"ok": false, "error": ...}` looked the same, so three
/// different refusals in a row said STOP. A JSON answer counts by its own `error`, or by its
/// text with the quotes taken off; any other answer by its text.
fn streak_error(text: &str) -> String {
    let Ok(answer) = serde_json::from_str::<Value>(text.trim()) else { return text.to_string() };
    match answer.get("error").and_then(Value::as_str).filter(|error| !error.trim().is_empty()) {
        Some(error) => error.to_string(),
        None => text.replace('"', " "),
    }
}

/// The plan's tick line on a changing tool's answer, as the old app added it: without it only
/// a plan tool's own reply said so, and finished steps stayed unticked while the work went
/// on. One plan read, after the tool answered, and only for a call that changed something.
async fn note_tick(api: &Api, identity: &Value, conv_id: &str, name: &str, ok: bool) {
    use crate::agent::plans::ticks;
    if !ok || conv_id.is_empty() || !ticks::carries_tick(name) {
        return;
    }
    // Ask mode changes nothing, so there is nothing to tick.
    if !calling_mode(api, identity).await.is_ok_and(|mode| mode != "ask") {
        return;
    }
    let Ok(Some(plan)) = crate::agent::plans::store::stored_plan(api, conv_id).await else { return };
    if plan["status"] == "archived" {
        return;
    }
    let line = ticks::tick_nudge(&plan);
    if !line.is_empty() {
        leave_note(conv_id, line);
    }
}

fn leave_note(conv_id: &str, note: String) {
    let mut notes = NOTES.lock().unwrap_or_else(|e| e.into_inner());
    if notes.len() >= NAMED_MAX && !notes.contains_key(conv_id) {
        notes.clear();
    }
    notes.entry(conv_id.to_string()).or_default().push(note);
}

/// A block of its own, so an answer that is JSON stays readable as JSON; words the answer
/// already says are not said twice.
fn add_text(result: &mut Value, text: String) {
    let blocks = result["content"].as_array().into_iter().flatten();
    if !blocks.filter_map(|b| b["text"].as_str()).any(|said| said.contains(text.as_str())) {
        push_text(result, text);
    }
}

/// The person's words always go on, whatever the answer already says.
fn push_text(result: &mut Value, text: String) {
    let block = json!({"type": "text", "text": text});
    match result["content"].as_array_mut() {
        Some(content) => content.push(block),
        None => result["content"] = json!([block]),
    }
}

/// `tool.call` for one ended call, with a command's kind or the Epic tool that failed, and
/// `skill.used` for a skill read.
async fn count(api: &Api, name: &str, arguments: &Value, mut props: Map<String, Value>) {
    if let Some(inner) = failed_epic_tool(name, arguments, &props) {
        props.insert("inner".into(), json!(inner));
    }
    if let Some(kind) = crate::api::usage_events::command_word(name, arguments) {
        props.insert("cmd".into(), json!(kind));
    }
    crate::api::usage::track(api, "tool.call", &props).await;
    crate::api::usage_events::skill_used(api, name, arguments).await;
}

/// Epic's tool inside a failed `unreal__call_tool`: without it 346 failures a day (Dec 22 2026)
/// all read as the one wrapper.
fn failed_epic_tool(name: &str, arguments: &Value, props: &Map<String, Value>) -> Option<String> {
    let args = arguments.as_object().filter(|_| name == "unreal__call_tool" && props["ok"] == false)?;
    Some(super::epic_catalog::split_call(args).1.to_lowercase()).filter(|tool| !tool.is_empty())
}

tokio::task_local! {
    /// Set when `ducky_call_tool` counted the tool it ran, so the wrapper is not counted again.
    static INNER_COUNTED: Arc<AtomicBool>;
}

/// Run `work`; true = a wrapped call inside it was already counted as its own tool.
pub async fn counting_inner<F: Future>(work: F) -> (F::Output, bool) {
    let flag = Arc::new(AtomicBool::new(false));
    let out = INNER_COUNTED.scope(flag.clone(), work).await;
    (out, flag.load(Ordering::Relaxed))
}

/// `ducky_call_tool` counted the tool it ran (outside [`counting_inner`] it does nothing).
pub fn mark_inner_counted() {
    let _ = INNER_COUNTED.try_with(|flag| flag.store(true, Ordering::Relaxed));
}

/// `server._with_steer`'s words before the person's mid-turn messages.
const STEER_NOTE: &str = "[The person just sent this while you were working and is waiting. Answer it in the chat now, \
     before any other tool call: every question in it, the answer in bold first, then what is done, left or changed in \
     short ## sections with lists; for an order alone, one bold sentence on what changes. They never see your thoughts. It adds to your task; it replaces or cancels earlier work only where it says so. Do \
     what it asks, then finish everything else they asked for earlier in this turn.]\n";

/// The person's message is with the agent, and this call, begun after it, ends with no word in
/// the chat since: its result says so, once. A quick helper's never does.
pub fn remind(identity: &Value, began: Instant, result: &mut Value) {
    use crate::panel_chats::steer::{STEER, STILL_WAITING};
    let conv_id = field(identity, "conv_id");
    if !is_helper(identity) && STEER.lock().unwrap_or_else(|e| e.into_inner()).remind(&conv_id, began) {
        push_text(result, STILL_WAITING.into());
    }
}

/// The person's messages sent into this chat's running turn, handed over at this tool's end:
/// as real user messages to an agent that takes them (`steer::hand_over`), else added to this
/// tool's result (`server.ProtectedFastMCP` does it for Python's tools; the Rust ones never
/// did, so a queued message waited for the turn's end). Each shows as their bubble then.
/// The words left for this chat after the call (STOP, the tick line) and a context checkpoint
/// the turn just crossed come first, on this one answer.
pub async fn with_steer(api: &Api, identity: &Value, mut result: Value) -> Value {
    use crate::panel_chats::steer::STEER;
    let conv_id = field(identity, "conv_id");
    if conv_id.is_empty() {
        return result;
    }
    if is_helper(identity) {
        // Nothing for the chat goes into a helper's answer; its agent can hear the person now.
        crate::panel_chats::steer::offer(&conv_id).await;
        return result;
    }
    let mut left = NOTES.lock().unwrap_or_else(|e| e.into_inner()).remove(&conv_id).unwrap_or_default();
    left.push(crate::panel_chats::context_checkpoint::for_tool_result(api, &conv_id).await);
    for words in left.into_iter().filter(|words| !words.is_empty()) {
        add_text(&mut result, words);
    }
    let lease = crate::panel_chats::steer::hand_over(&conv_id).await;
    let texts: Vec<&str> = lease["texts"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    if texts.is_empty() {
        return result;
    }
    push_text(&mut result, format!("{STEER_NOTE}{}", texts.join("\n\n")));
    let shown = STEER.lock().unwrap_or_else(|e| e.into_inner()).ack(&conv_id, lease["lease_id"].as_str().unwrap_or_default());
    crate::panel_chats::steer::show(api, &conv_id, shown).await;
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_queued_message_rides_on_the_next_rust_tool_result() {
        use crate::panel_chats::steer::STEER;
        let dir = std::env::temp_dir().join(format!("ducky-steer-{}", crate::api::uuid4()));
        let api = Api::new(std::sync::Arc::new(crate::store::http::Repos::new(dir.clone())), HashMap::new());
        let conv = format!("steer-{}", crate::api::uuid4());
        let identity = json!({"conv_id": conv});
        let plain = json!({"content": [{"type": "text", "text": "ok"}]});
        assert_eq!(with_steer(&api, &identity, plain.clone()).await, plain, "nothing queued");
        STEER.lock().unwrap().post(&conv, "s1", "use blue", true, 0.0);
        let out = with_steer(&api, &identity, plain.clone()).await;
        let content = out["content"].as_array().unwrap();
        assert_eq!(content.len(), 2);
        assert!(content[1]["text"].as_str().unwrap().ends_with("use blue"));
        assert!(STEER.lock().unwrap().was_delivered(&conv, "s1"));
        assert!(content[1]["text"].as_str().unwrap().contains("Answer it in the chat now"));
        assert_eq!(with_steer(&api, &identity, plain.clone()).await, plain, "attached once");
        // The next call ends without a word: its result reminds the agent, and never repeats the message.
        std::thread::sleep(Duration::from_millis(2));
        let (began, mut next) = (Instant::now(), plain.clone());
        remind(&json!({"conv_id": conv, "helper": true}), began, &mut next);
        assert_eq!(next, plain, "a helper is no place for it");
        remind(&identity, began, &mut next);
        assert_eq!(next["content"][1]["text"], crate::panel_chats::steer::STILL_WAITING);
        assert!(!next.to_string().contains("use blue"));
        let mut after = plain.clone();
        remind(&identity, began, &mut after);
        assert_eq!(after, plain, "once");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn nothing_meant_for_the_agent_goes_into_a_quick_helpers_answer() {
        use crate::panel_chats::steer::STEER;
        let dir = std::env::temp_dir().join(format!("ducky-helper-gate-{}", crate::api::uuid4()));
        let api = Api::new(std::sync::Arc::new(crate::store::http::Repos::new(dir.clone())), HashMap::new());
        let conv = format!("helper-{}", crate::api::uuid4());
        let (agent, helper) = (json!({"conv_id": conv}), json!({"conv_id": conv, "helper": true}));
        let failed = json!({"content": [{"type": "text", "text": "no such file"}], "isError": true});
        // Its own failures never count against the agent, so no STOP waits for either of them.
        for _ in 0..4 {
            finish(&api, "workspace_read_file", &json!({}), &helper, &failed, 0.1, false).await;
        }
        STEER.lock().unwrap().post(&conv, "s1", "use blue", true, crate::store::now());
        assert_eq!(with_steer(&api, &helper, failed.clone()).await, failed);
        assert!(!STEER.lock().unwrap().was_delivered(&conv, "s1"));
        let out = with_steer(&api, &agent, json!({"content": [{"type": "text", "text": "ok"}]})).await;
        let said: Vec<&str> = out["content"].as_array().unwrap().iter().filter_map(|b| b["text"].as_str()).collect();
        assert!(said.len() == 2 && said[1].ends_with("use blue"), "the agent's next call has it, and only that: {said:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_quick_helper_may_call_reads_and_nothing_else() {
        for name in ["workspace_read_files", "workspace_git", "skill_read_subskill", "web_search", "get_verse_api"] {
            assert_eq!(helper_refusal(name), None, "{name}");
        }
        for name in ["workspace_write_file", "ducky_terminal_run", "ducky_call_tool", "ducky_ask_user", "execute_python", "sandbox_run", ""] {
            assert!(helper_refusal(name).is_some_and(|why| why.contains("only looks things up")), "{name}");
        }
        assert!(!is_helper(&json!({})) && !is_helper(&json!({"helper": "yes"})) && is_helper(&json!({"helper": true})));
    }

    #[tokio::test]
    async fn the_question_before_a_quick_helper_is_answered_in_every_mode_without_a_card() {
        let (api, dir) = question_api();
        let ask = |kind: &str| json!({"tool_name": "Agent", "tool_use_id": "c1", "input": {"subagent_type": kind, "description": "Look", "prompt": "Look"}});
        for mode in ["agent", "plan"] {
            let who = chat_in(mode);
            let answer = mode_answer(&api, "ducky_permission_prompt", &ask("quick-helper"), &who).await.unwrap();
            assert_eq!(serde_json::from_str::<Value>(answer["content"][0]["text"].as_str().unwrap()).unwrap()["behavior"], "allow", "{mode}");
            let answer = mode_answer(&api, "ducky_permission_prompt", &ask("fork"), &who).await.unwrap();
            assert_eq!(serde_json::from_str::<Value>(answer["content"][0]["text"].as_str().unwrap()).unwrap()["behavior"], "deny", "{mode}");
            crate::panel_chats::helpers::end_run(who["conv_id"].as_str().unwrap());
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    fn question_api() -> (std::sync::Arc<Api>, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("ducky-gate-{}", crate::api::uuid4()));
        std::fs::create_dir_all(&dir).unwrap();
        (Api::new(std::sync::Arc::new(crate::store::http::Repos::new(dir.clone())), HashMap::new()), dir)
    }

    async fn ask(api: &Api, conv: &str) -> String {
        let params = json!({"conv_id": conv, "questions": [{"id": "a", "prompt": "Pick?"}]});
        crate::panel_rest::ui_rpc::submit(api, "ask_user", params.as_object().unwrap()).await.unwrap().0
    }

    #[tokio::test]
    async fn a_stale_question_is_dropped_and_the_write_runs() {
        let (api, dir) = question_api();
        let conv = format!("stale-{}", crate::api::uuid4());
        ask(&api, &conv).await;
        let store = api.repos.store().await.unwrap();
        crate::store::kv::set_doc(store, "workspace_state", format!("deleted_chat:{conv}"), json!(true)).await.unwrap();
        let quick = tokio::time::timeout(Duration::from_secs(2), wait_for_answers(&api, &conv, Duration::from_secs(60))).await;
        assert_eq!(quick, Ok(Ok(())));
        assert!(crate::panel_rest::ui_rpc::open_question(&conv).await.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_question_without_its_ask_call_refuses_after_the_bound() {
        let (api, dir) = question_api();
        let conv = format!("orphan-{}", crate::api::uuid4());
        let rid = ask(&api, &conv).await;
        // The ask call waited one leg and went away.
        assert!(crate::panel_rest::ui_rpc::wait(&rid, Duration::from_millis(10)).await.is_none());
        let out = wait_for_answers(&api, &conv, Duration::from_millis(5_500)).await;
        let why = out.unwrap_err();
        assert!(why.starts_with("Your question to the person is still open (asked 0 minutes ago)."), "{why}");
        assert!(why.ends_with("Reads work; writes wait for the answer. End your turn."));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_write_beside_a_live_ask_call_still_waits() {
        let (api, dir) = question_api();
        let conv = format!("live-{}", crate::api::uuid4());
        let rid = ask(&api, &conv).await;
        let asking = tokio::spawn(async move { crate::panel_rest::ui_rpc::wait(&rid, Duration::from_secs(30)).await });
        let held = tokio::time::timeout(Duration::from_secs(7), wait_for_answers(&api, &conv, Duration::from_millis(100))).await;
        assert!(held.is_err(), "still waiting for the answer");
        asking.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A chat whose run is in `mode`, as its checkpoint would say.
    fn chat_in(mode: &str) -> Value {
        let (conv, run) = (format!("prompt-{}", crate::api::uuid4()), "r1".to_string());
        MODES.lock().unwrap().insert((conv.clone(), run.clone()), mode.to_string());
        json!({"conv_id": conv, "run_id": run})
    }

    #[tokio::test]
    async fn in_plan_mode_the_permission_prompt_is_answered_from_the_mode_and_in_agent_mode_the_card_asks() {
        let (api, dir) = question_api();
        let prompt = |tool: &str| json!({"tool_name": tool, "input": {"path": "a.txt"}});
        let said = |result: Option<Value>| -> Value {
            let result = result.expect("answered from the mode");
            assert_eq!(result["isError"], false, "an answer, not an error");
            serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap()
        };
        let plan = chat_in("plan");
        assert_eq!(said(mode_answer(&api, "ducky_permission_prompt", &prompt("Read"), &plan).await), json!({"behavior": "allow", "updatedInput": {"path": "a.txt"}}));
        let refused = said(mode_answer(&api, "ducky_permission_prompt", &prompt("Write"), &plan).await);
        assert_eq!(refused["behavior"], "deny");
        assert!(refused["message"].as_str().unwrap().starts_with("blocked in Plan mode"), "{refused}");
        assert!(mode_answer(&api, "workspace_write_file", &prompt("Read"), &plan).await.is_none(), "only the prompt is answered");
        let ask = chat_in("ask");
        assert_eq!(said(mode_answer(&api, "ducky_permission_prompt", &prompt("Grep"), &ask).await)["behavior"], "allow");
        assert!(mode_answer(&api, "ducky_permission_prompt", &prompt("Write"), &chat_in("agent")).await.is_none(), "Agent mode: the card asks");
        assert!(mode_answer(&api, "ducky_permission_prompt", &prompt("Write"), &json!({})).await.is_none(), "no chat is Agent mode");
        // The mode's own block on everything else is as strict as before.
        assert_eq!(mode_block_reason("plan", "ducky_permission_prompt"), "blocked in Plan mode: tool is not a verified read operation");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_member_with_a_lane_is_refused_outside_it_and_not_inside_and_a_chat_without_one_never() {
        let lane = || Some((Env::new(["C:/Proj".to_string()], "C:/Data/sandboxes"), vec!["Content/A/**".to_string()]));
        let args = |v: Value| v.as_object().cloned().unwrap();
        let outside = args(json!({"parent_relative": "Content/B", "name": "shop"}));
        let inside = args(json!({"parent_relative": "Content/A", "name": "shop"}));
        let words = lane_words("enforce", lane(), "create_project_verse_file", &outside, "c1", "lead");
        assert_eq!(words, Some(lanes::denial_text("Content/B/shop.verse", &["Content/A/**".into()], "lead")), "the writer's own words");
        assert_eq!(lane_words("enforce", lane(), "create_project_verse_file", &inside, "c1", "lead"), None);
        // The other writers, also through ducky_call_tool and a server prefix.
        let moved = args(json!({"name": "move_project_entry", "arguments": {"source_relative": "Content/A/a.verse", "dest_parent_relative": "Content/B"}}));
        assert!(lane_words("enforce", lane(), "ducky_call_tool", &moved, "c1", "").is_some_and(|w| w.contains("Content/B/a.verse")));
        let renamed = args(json!({"source_relative": "Content/A/a.verse", "new_name": "b.verse"}));
        assert_eq!(lane_words("enforce", lane(), "uefn__rename_project_entry", &renamed, "c1", ""), None, "a rename inside the lane");
        assert!(lane_words("enforce", lane(), "delete_project_entry", &args(json!({"relative_path": "Content/C"})), "c1", "").is_some());
        assert!(lane_words("enforce", lane(), "create_project_file", &outside, "c1", "").is_some());
        assert!(lane_words("enforce", lane(), "verse_test_scaffold", &Map::new(), "c1", "").is_some(), "its test file is outside the lane");
        // No lane: never refused. Shadow (also the default) and off: never refused here.
        assert_eq!(lane_words("enforce", None, "create_project_verse_file", &outside, "c1", "lead"), None);
        for mode in ["shadow", "", "off", "odd"] {
            assert_eq!(lane_words(mode, lane(), "create_project_verse_file", &outside, "c1", "lead"), None, "{mode}");
        }
    }

    #[tokio::test]
    async fn epics_calls_reads_the_writers_own_tools_and_chats_with_no_id_are_never_looked_up() {
        let (api, dir) = question_api();
        let member = json!({"conv_id": "c1"});
        let create = json!({"parent_relative": "Content/B", "name": "shop"});
        // Each returns before the settings or the roster are read.
        assert_eq!(lane_refusal(&api, "unreal__create_project_file", &create, &member).await, None);
        let wrapped = json!({"name": "unreal__delete_project_entry", "arguments": {"relative_path": "Content/B"}});
        assert_eq!(lane_refusal(&api, "ducky_call_tool", &wrapped, &member).await, None);
        assert_eq!(lane_refusal(&api, "get_all_actors", &json!({}), &member).await, None);
        assert_eq!(lane_refusal(&api, "workspace_write_file", &json!({"path": "Content/B/a.verse"}), &member).await, None, "the writer judges its own");
        assert_eq!(lane_refusal(&api, "create_project_verse_file", &create, &json!({})).await, None, "no chat");
        assert_eq!(lane_refusal(&api, "create_project_verse_file", &json!("odd"), &member).await, None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ask_and_plan_allow_only_reads_and_bookkeeping() {
        assert_eq!(mode_block_reason("agent", "workspace_write_file"), "");
        assert_eq!(mode_block_reason("ask", "workspace_read_file"), "");
        assert_eq!(mode_block_reason("ask", "workspace_write_file"), "blocked in Ask mode: tool is not a verified read operation");
        assert_eq!(mode_block_reason("ask", "workspace_git"), "blocked in Ask mode: tool is not a verified read operation");
        assert_eq!(mode_block_reason("plan", "ducky_plan_update_node"), "");
        assert_eq!(mode_block_reason("plan", "workspace_edit_file"), "blocked in Plan mode: tool is not a verified read operation");
        assert_eq!(mode_block_reason("plan", "sandbox_stack_logs"), "");
        assert_eq!(mode_block_reason("ask", "sandbox_stack_logs"), "");
        assert_eq!(mode_block_reason("plan", "sandbox_stack_up"), "blocked in Plan mode: tool is not a verified read operation");
        assert_eq!(mode_block_reason("plan", "sandbox_stats"), "");
        assert_eq!(mode_block_reason("ask", "sandbox_inventory"), "");
        for mode in ["ask", "plan"] {
            assert_eq!(mode_block_reason(mode, "sandbox_image_search"), "");
            assert_eq!(mode_block_reason(mode, "sandbox_image_report"), "");
            assert_eq!(mode_block_reason(mode, "sandbox_revisions"), "");
            assert_eq!(mode_block_reason(mode, "sandbox_connections"), "");
            assert!(mode_block_reason(mode, "sandbox_stack_job").starts_with("blocked in"));
            assert!(mode_block_reason(mode, "sandbox_stack_watch").starts_with("blocked in"));
            assert!(mode_block_reason(mode, "sandbox_debug").starts_with("blocked in"));
        }
        // A change that reads like a query stays refused.
        assert_eq!(mode_block_reason("plan", "sandbox_project_preview"), "blocked in Plan mode: tool is not a verified read operation");
        assert_eq!(mode_block_reason("ask", "sandbox_limits"), "blocked in Ask mode: tool is not a verified read operation");
        assert_eq!(mode_block_reason("yolo", "workspace_read_file"), "blocked: invalid agent mode");
    }

    #[test]
    fn the_checkpoint_is_the_runs_last_assistant_message() {
        let messages = json!([
            {"role": "assistant", "run_id": "r1", "requested_mode": "plan"},
            {"role": "user", "run_id": "r2"},
            {"role": "assistant", "run_id": "r2"},
        ]);
        assert_eq!(checkpoint_mode(&messages, "r1"), "plan");
        assert_eq!(checkpoint_mode(&messages, "r2"), "agent");
        assert_eq!(checkpoint_mode(&messages, "r3"), "");
    }

    #[test]
    fn strict_mode_keeps_only_audited_tools() {
        assert_eq!(safe_tool_refusal(true, "workspace_git"), Some(STRICT_BLOCKED));
        assert_eq!(safe_tool_refusal(true, "workspace_edit_file"), None);
        assert_eq!(safe_tool_refusal(false, "workspace_git"), None);
    }

    #[test]
    fn refusals_and_failures_are_counted_as_python_counts_them() {
        let text = |t: &str, err: bool| json!({"content": [{"type": "text", "text": t}], "isError": err});
        assert!(refused(&text("{\"ok\": false, \"error\": \"x\"}", false)));
        assert!(refused(&text("ERROR: nope", false)));
        assert!(!refused(&text("ERRORS listed", false)) && !refused(&text("{\"ok\": true}", false)));
        let props = tool_call_props("ducky_terminal_run", "", &text("{\"ok\": false, \"fail\": \"not_approved\"}", false), 0.5, false);
        assert_eq!((props["ok"].clone(), props["fail"].clone(), props["why"].clone()), (json!(false), json!("not_approved"), json!("error")));
        let props = tool_call_props("t", "c1", &text("fine", false), 0.1, false);
        assert!(props["ok"] == true && !props.contains_key("fail"));
        // A refusal or an error says what it was about; a fail word of its own needs no `no`.
        let refusal = tool_call_props("ducky_call_tool", "", &text("{\"ok\": false, \"error\": \"Not allowed in this chat's mode: blocked in Plan mode\"}", false), 0.1, false);
        assert_eq!((refusal["fail"].clone(), refusal["no"].clone()), (json!("refused"), json!("rule")));
        let invalid = tool_call_props("ducky_call_tool", "", &text("Error executing tool ducky_call_tool: Invalid call: ducky_call_tool takes the tool itself", true), 0.1, false);
        assert_eq!((invalid["fail"].clone(), invalid["no"].clone()), (json!("error"), json!("args")));
        let unknown = tool_call_props("ducky_call_tool", "", &text("{\"ok\": false, \"error\": \"Unknown tool: x\", \"fail\": \"not_found\"}", false), 0.1, false);
        assert!(unknown["fail"] == "not_found" && !unknown.contains_key("no"));
        assert!(!tool_call_props("t", "c1", &text("boom", true), 0.1, false).contains_key("after_fail"));
        assert_eq!(tool_call_props("t", "c1", &text("boom", true), 0.1, false)["after_fail"], "yes");
    }

    /// 1.2.551 sent `fail: args` and `fail: editor_error`, which the usage list doesn't hold:
    /// both were dropped, and with them every reason of a failed Epic call. Whatever word a
    /// tool uses, the row that leaves says how the call failed and what it was about.
    #[test]
    fn no_fail_word_is_lost_on_the_way_out() {
        let sent = |word: &str, said: &str, err: bool| {
            let answer = json!({"ok": false, "fail": word, "error": said}).to_string();
            let props = tool_call_props("t", "", &json!({"content": [{"type": "text", "text": answer}], "isError": err}), 0.1, false);
            crate::api::usage::validate("tool.call", &props).expect("a listed event")
        };
        let epic = sent("args", "unreal-mcp call_tool failed: Invalid argument", true);
        assert_eq!((epic["fail"].as_str(), epic["no"].as_str()), (Some("error"), Some("args")));
        let editor = sent("editor_error", "unreal-mcp call_tool failed: Failed to spawn the actor", true);
        assert_eq!((editor["fail"].as_str(), editor["no"].as_str()), (Some("error"), Some("editor_error")));
        let folder = sent("outside_sandbox", "C:/x is outside the allowed folders", false);
        assert_eq!((folder["fail"].as_str(), folder["no"].as_str()), (Some("refused"), Some("folder")));
        for word in ["installed_app", "foreign_files", "no_match", "a_word_nobody_listed", "busy", "not_found", "timeout", "exit_nonzero"] {
            for err in [true, false] {
                let row = sent(word, "x", err);
                let fail = row.get("fail").and_then(Value::as_str).unwrap_or_else(|| panic!("{word}: the row lost its fail word"));
                assert!(!["error", "refused"].contains(&fail) || row.contains_key("no"), "{word}: nothing says what it was about");
            }
        }
    }

    #[test]
    fn a_failed_epic_call_names_epics_tool() {
        let failed = Map::from_iter([("ok".to_string(), json!(false))]);
        let worked = Map::from_iter([("ok".to_string(), json!(true))]);
        let split = json!({"toolset_name": "LevelToolset", "tool_name": "AddToSceneFromClass"});
        assert_eq!(failed_epic_tool("unreal__call_tool", &split, &failed).as_deref(), Some("addtoscenefromclass"));
        let joined = json!({"tool_name": "EditorToolset.LevelToolset.AddToSceneFromClass"});
        assert_eq!(failed_epic_tool("unreal__call_tool", &joined, &failed).as_deref(), Some("addtoscenefromclass"));
        assert_eq!(failed_epic_tool("unreal__call_tool", &split, &worked), None, "only a failure names it");
        assert_eq!(failed_epic_tool("unreal__call_tool", &json!({}), &failed), None);
        assert_eq!(failed_epic_tool("workspace_read_file", &split, &failed), None);
        let mut row = failed;
        row.insert("inner".into(), json!("addtoscenefromclass"));
        assert_eq!(crate::api::usage::validate("tool.call", &row).unwrap()["inner"], "addtoscenefromclass");
    }

    #[test]
    fn epics_and_nested_tools_are_listed_as_changes_and_built_in_ones_list_their_own() {
        assert_eq!(changes_as("unreal__call_tool").as_deref(), Some("uefn"));
        assert_eq!(changes_as("my-site__blog_create_post").as_deref(), Some("ducky"));
        assert_eq!(changes_as("workspace_write_file"), None);
        assert_eq!(changes_as("ducky_terminal_run"), None);
    }

    /// The usage rows one finished call queues, in a data folder of its own.
    async fn counted(name: &str, args: Value) -> Vec<(String, Value)> {
        let (api, dir) = question_api();
        let done = json!({"content": [{"type": "text", "text": "fine"}]});
        count(&api, name, &args, tool_call_props(name, "", &done, 0.1, false)).await;
        let rows = crate::store::events::oldest(api.repos.store().await.unwrap(), "usage_queue".into(), 10).await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        rows.iter().map(|row| (pystr(&row["payload"]["name"]), row["payload"]["props"].clone())).collect()
    }

    #[tokio::test]
    async fn a_command_says_its_kind_and_a_skill_read_its_pack() {
        let ran = counted("ducky_terminal_run", json!({"command": "cargo test -p backend"})).await;
        assert_eq!((ran.len(), &ran[0].1["cmd"]), (1, &json!("test")));
        let read = counted("skill_read_subskill", json!({"pack_id": "verse", "subskill_id": "ui"})).await;
        assert_eq!(read.iter().map(|(name, _)| name.as_str()).collect::<Vec<_>>(), ["tool.call", "skill.used"]);
        assert_eq!(read[1].1, json!({"skill": "verse"}));
        let other = counted("workspace_read_file", json!({"path": "a.py", "name": "verse"})).await;
        assert!(other.len() == 1 && other[0].1.get("cmd").is_none(), "{other:?}");
    }

    #[tokio::test]
    async fn a_wrapped_call_counted_inside_is_not_counted_again() {
        assert_eq!(counting_inner(async { mark_inner_counted(); 1 }).await, (1, true));
        // A refusal before the inner tool ran: only the wrapper counts it.
        assert_eq!(counting_inner(async { 2 }).await, (2, false));
        mark_inner_counted();
    }

    /// One call through the steps after it (as [`after`] runs them), then the texts of the
    /// answer the agent reads.
    async fn answer_of(api: &Api, conv: &str, name: &str, args: Value, said: &str, failed: bool) -> Vec<String> {
        let identity = json!({"conv_id": conv});
        let result = json!({"content": [{"type": "text", "text": said}], "isError": failed});
        finish(api, name, &args, &identity, &result, 0.1, false).await;
        let out = with_steer(api, &identity, result).await;
        out["content"].as_array().unwrap().iter().map(|block| pystr(&block["text"])).collect()
    }

    fn stop_for(name: &str, times: u32) -> String {
        crate::agent::turn::lanes::stop_words(name, times, schema_of(name).as_ref())
    }

    #[tokio::test]
    async fn the_third_failure_of_a_tool_says_stop_even_with_other_arguments_each_time() {
        let (api, dir) = question_api();
        let conv = format!("hammer-{}", crate::api::uuid4());
        let tool = "workspace_read_file";
        for (n, file) in ["a.txt", "b.txt"].into_iter().enumerate() {
            let said = answer_of(&api, &conv, tool, json!({"path": file}), &format!("ERROR: '{file}' not found (try {n})"), true).await;
            assert_eq!(said.len(), 1, "no words before the third: {said:?}");
        }
        let third = answer_of(&api, &conv, tool, json!({"path": "c.txt"}), "ERROR: 'c.txt' not found (try 2)", true).await;
        assert_eq!(third, ["ERROR: 'c.txt' not found (try 2)".to_string(), stop_for(tool, 3)], "the answer keeps its error and the words follow");
        assert!(third[1].starts_with("STOP: workspace_read_file has failed 3 times"));
        let next = answer_of(&api, &conv, "workspace_list_dir", json!({}), "fine", false).await;
        assert_eq!(next, ["fine"], "the words ride on one answer only");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_lookup_that_found_nothing_is_told_from_a_closed_uefn_and_from_an_answer() {
        let said = |text: &str, failed: bool| json!({"content": [{"type": "text", "text": text}], "isError": failed});
        for (name, text) in [
            ("ducky_get_tools", r#"{"found":false,"name":"unreal__x"}"#),
            ("ducky_get_tools", r#"{"pattern":"inspect","total":0,"matches":[]}"#),
            ("ducky_call_tool", r#"{"ok":false,"error":"Unknown tool: x","fail":"not_found"}"#),
            ("unreal__describe_toolsets", "Epic MCP: Toolset 'LevelTools' not found"),
        ] {
            assert!(missed_lookup(name, &said(text, false)), "{name}: {text}");
        }
        assert!(missed_lookup("skill_read_subskill", &said("Error executing tool skill_read_subskill: no such page", true)));
        for (name, text) in [
            ("ducky_get_tools", r#"{"pattern":"actor","total":3,"matches":[]}"#),
            ("ducky_call_tool", r#"{"ok":false,"error":"UEFN's MCP is not connected.","fail":"offline"}"#),
            ("unreal__list_toolsets", "[]"),
            ("workspace_read_file", r#"{"ok":false,"fail":"not_found"}"#),
        ] {
            assert!(!missed_lookup(name, &said(text, false)), "{name}: {text}");
        }
    }

    #[test]
    fn a_miss_stays_until_a_call_started_after_it_works() {
        let conv = format!("missed-{}", crate::api::uuid4());
        note_missed(&conv, false, true, 0.0);
        assert!(!take_missed(&conv), "nothing missed");
        note_missed(&conv, true, true, 0.1);
        note_missed(&conv, false, true, 5.0);
        assert!(take_missed(&conv), "a call sent beside the lookup says nothing about it");
        assert!(!take_missed(&conv), "told once");
        note_missed(&conv, true, true, 0.1);
        note_missed(&conv, false, false, 0.0);
        std::thread::sleep(Duration::from_millis(5));
        note_missed(&conv, false, true, 0.0);
        assert!(!take_missed(&conv), "the agent went on by itself");
    }

    #[tokio::test]
    async fn a_success_in_between_starts_the_count_over() {
        let (api, dir) = question_api();
        let conv = format!("hammer-{}", crate::api::uuid4());
        let tool = "workspace_read_file";
        let fail = |n: u32| format!("ERROR: file {n} not found");
        for (said, failed) in [(fail(1), true), (fail(2), true), ("fine".to_string(), false), (fail(3), true), (fail(4), true)] {
            assert_eq!(answer_of(&api, &conv, tool, json!({}), &said, failed).await.len(), 1, "{said}");
        }
        assert_eq!(answer_of(&api, &conv, tool, json!({}), &fail(5), true).await.len(), 2, "three in a row since the success");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn different_json_refusals_are_no_streak_and_the_same_one_is() {
        // Windows walls cluster-x64, Dec 23 2026: three different sandbox_k8s refusals in a
        // row got the STOP words, as every JSON answer normalized to the same text.
        let (api, dir) = question_api();
        let conv = format!("hammer-json-{}", crate::api::uuid4());
        let tool = "workspace_read_file";
        for flag in ["--kubeconfig", "--server", "port-forward"] {
            let said = format!(r#"{{"ok": false, "refused": true, "error": "kubectl {flag} is not allowed here"}}"#);
            assert_eq!(answer_of(&api, &conv, tool, json!({}), &said, false).await, std::slice::from_ref(&said), "another refusal each time is no streak");
        }
        let conv = format!("hammer-json-{}", crate::api::uuid4());
        for (n, file) in ["a", "b", "c"].into_iter().enumerate() {
            let said = format!(r#"{{"ok": false, "error": "'{file}.txt' not found (try {n})"}}"#);
            assert_eq!(answer_of(&api, &conv, tool, json!({}), &said, false).await.len(), if n == 2 { 2 } else { 1 }, "{said}");
        }
        assert_eq!(streak_error(r#"{"ok": false, "why": "busy"}"#), r#"{ ok : false,  why :  busy }"#);
        assert_eq!(streak_error("ERROR: 'x' missing"), "ERROR: 'x' missing");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_busy_answer_that_asks_for_another_call_is_never_told_to_stop() {
        // macOS walls vm-x64-data-a, Dec 23 2026: the VM woke for minutes, and the third "call
        // sandbox_stack_up again in a minute" came with "Do not call it again" below it.
        let (api, dir) = question_api();
        let conv = format!("hammer-busy-{}", crate::api::uuid4());
        let tool = "sandbox_stack_up";
        let busy = json!({"ok": false, "error": crate::sandbox::tools::STACK_STILL_RUNNING, "code": "busy", "as_of_ms": 1}).to_string();
        for _ in 0..5 {
            assert_eq!(answer_of(&api, &conv, tool, json!({}), &busy, false).await, std::slice::from_ref(&busy));
        }
        let refused = r#"{"ok": false, "error": "The file is not a compose file.", "code": "bad_file"}"#;
        for n in 1..=3 {
            assert_eq!(answer_of(&api, &conv, tool, json!({}), refused, false).await.len(), if n == 3 { 2 } else { 1 }, "a real failure still counts");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn each_chat_counts_its_own_failures_and_epic_keeps_its_own_line() {
        let (api, dir) = question_api();
        let (one, two) = (format!("hammer-a-{}", crate::api::uuid4()), format!("hammer-b-{}", crate::api::uuid4()));
        let tool = "workspace_read_file";
        let said = "ERROR: file not found";
        answer_of(&api, &one, tool, json!({}), said, true).await;
        answer_of(&api, &one, tool, json!({}), said, true).await;
        assert_eq!(answer_of(&api, &two, tool, json!({}), said, true).await.len(), 1);
        assert_eq!(answer_of(&api, &one, tool, json!({}), said, true).await.len(), 2, "the first chat's third");
        assert_eq!(answer_of(&api, &two, tool, json!({}), said, true).await.len(), 1, "the other chat has failed twice");
        let epic = format!("hammer-epic-{}", crate::api::uuid4());
        for _ in 0..4 {
            let answer = answer_of(&api, &epic, "unreal__call_tool", json!({"tool_name": "AddToSceneFromClass"}), "unreal call_tool failed: boom", true).await;
            assert_eq!(answer.len(), 1, "Epic's answer says it once, in its own words");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    async fn plan_for(api: &Api, conv: &str, step: &str) {
        let plan = json!({"id": "p1", "chat_id": conv, "title": "T", "status": "open", "nodes": [
            {"id": "s1", "content": "Do it", "status": step, "children": []}]});
        let store = api.repos.store().await.unwrap();
        crate::store::plans::plan_put(store, crate::store::plans::ONE_LIST_PROJECT.into(), conv.to_string(), "project".into(), plan).await.unwrap();
    }

    #[tokio::test]
    async fn a_change_in_a_chat_with_an_open_step_carries_the_tick_line_and_reads_plan_tools_and_planless_chats_do_not() {
        let (api, dir) = question_api();
        let conv = format!("tick-{}", crate::api::uuid4());
        plan_for(&api, &conv, "in_progress").await;
        let wrote = answer_of(&api, &conv, "workspace_write_file", json!({"path": "a.txt"}), "{\"ok\": true, \"path\": \"a.txt\"}", false).await;
        assert_eq!(wrote.len(), 2, "{wrote:?}");
        assert!(serde_json::from_str::<Value>(&wrote[0]).is_ok(), "the JSON answer stays JSON: {}", wrote[0]);
        assert!(wrote[1].starts_with("[PLAN TICK] CHECK OFF NOW: 1 `s1` [in_progress] — Do it."), "{}", wrote[1]);
        let again = answer_of(&api, &conv, "workspace_write_file", json!({"path": "b.txt"}), "saved", false).await;
        assert_eq!(again.len(), 2, "every change, as the old app did");
        assert_eq!(answer_of(&api, &conv, "workspace_read_file", json!({"path": "a.txt"}), "text", false).await.len(), 1, "a read");
        assert_eq!(answer_of(&api, &conv, "ducky_plan_update_node", json!({"node_id": "s1"}), "{\"ok\": true}", false).await.len(), 1, "a plan tool");
        assert_eq!(answer_of(&api, &conv, "workspace_write_file", json!({}), "ERROR: no path", true).await.len(), 1, "a change that failed");
        let planless = format!("tick-none-{}", crate::api::uuid4());
        assert_eq!(answer_of(&api, &planless, "workspace_write_file", json!({}), "saved", false).await.len(), 1, "a chat without a plan");
        let done = format!("tick-done-{}", crate::api::uuid4());
        plan_for(&api, &done, "completed").await;
        assert_eq!(answer_of(&api, &done, "workspace_write_file", json!({}), "saved", false).await.len(), 1, "nothing left to tick");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn placeholder_titles_match_the_app() {
        assert!(is_placeholder("New ducky 3") && is_placeholder("Group") && is_placeholder(""));
        assert!(!is_placeholder("Verse Fixer"));
    }
}
