//! A chat's own context tools (`backend/tools/panel/ducky_panel.py`,
//! `frontend/ui_web/context_control.py`): `ducky_get_chat_context`, `ducky_reset_chat_context`,
//! `ducky_restore_chat_context`, `ducky_fresh_session` and `ducky_rename_self`.
//!
//! ponytail: the caller is the identity's `conv_id` (Python also falls back to the active
//! chat). The window, prices, logged usage (`pricing`) and every breakdown row (`meter`)
//! are counted here. The prompt has no MCP server instructions, plugin blocks or tool
//! index yet (their owners don't build them in Rust), and the memory index is the open
//! project's. Restoring skills leaves `skill_snapshot` empty, so the next turn builds it.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Map, Value};

use super::context::{breakdown_used_tokens, cache_mode, context_omit_set, keep_last_messages, mode_suffix};
use super::external;
use super::format::Fmt;
use super::meter;
use super::pricing::{self, Gateways, Models};
use super::prompt::{system_prompt_parts, Platform, PromptInputs};
use super::state::RUNS;
use super::usage;
use crate::api::Api;
use crate::bridge::island_host;
use crate::store::chat_messages::Save;
use crate::store::kv;
use crate::store::pyjson::{dumps, int, pystr, repr, truthy};
use crate::tools::core::{arg_bool, arg_str, error, text as shown, tool_json};
use crate::tools::{Called, Run};

type Out = Result<Value, String>;

/// The stored omit ids (`CONTEXT_OMIT_IDS`), sorted.
const OMIT_IDS: [&str; 7] = ["mcp", "personality", "rules", "skill", "system", "tool_index", "tools"];
const SEGMENTS: [&str; 13] =
    ["all", "conversation", "summarized", "system", "personality", "mcp_tools", "tools", "rules", "skill", "mcp", "tool_index", "draft", "session"];
const ONE_LIST: &str = "_no_project";
/// `UEFN_LISTENER_PORT`.
const LISTENER_PORT: u16 = 4200;
/// How long the meter waits for the tool list.
const TOOLS_WAIT: Duration = Duration::from_secs(5);

fn app() -> Result<Arc<Api>, String> {
    island_host::app().cloned().ok_or_else(|| "Ducky's window is not in this process.".to_string())
}

macro_rules! tool {
    ($name:literal) => {
        ($name, (|args: Value, who: Value| -> Called {
            Box::pin(async move {
                match app() {
                    Ok(api) => call(api, $name, &args, &who).await,
                    Err(message) => error($name, message),
                }
            })
        }) as Run)
    };
}

/// Register: the chat context tools that run here.
pub fn tools() -> std::collections::HashMap<&'static str, Run> {
    std::collections::HashMap::from([
        tool!("ducky_get_chat_context"),
        tool!("ducky_reset_chat_context"),
        tool!("ducky_restore_chat_context"),
        tool!("ducky_fresh_session"),
        tool!("ducky_compact_session"),
        tool!("ducky_rename_self"),
    ])
}

/// One tool's `CallToolResult` body.
pub async fn call(api: Arc<Api>, name: &str, args: &Value, who: &Value) -> Value {
    let out = match name {
        "ducky_get_chat_context" => get_chat_context(&api, args).await,
        "ducky_reset_chat_context" => reset(&api, args).await,
        "ducky_restore_chat_context" => restore(&api, args).await,
        "ducky_fresh_session" => fresh_session(&api, args, who).await,
        "ducky_compact_session" => compact_session(&api, args, who).await,
        "ducky_rename_self" => rename_self(api, args, who).await,
        _ => return json!({"error": format!("{name} is not a Rust tool")}),
    };
    match out {
        Ok(value) => shown(tool_json(&value, arg_bool(args, "pretty"))),
        Err(message) => error(name, message),
    }
}

fn failed(e: impl std::fmt::Display) -> String {
    e.to_string()
}

/// `str(value or "")`.
fn s(value: &Value) -> String {
    if truthy(value) { pystr(value) } else { String::new() }
}

/// A chat document's field (`Map`'s `[]` panics on a missing key).
fn field<'a>(doc: &'a Map<String, Value>, name: &str) -> &'a Value {
    doc.get(name).unwrap_or(&Value::Null)
}

fn caller(who: &Value) -> String {
    who.get("conv_id").and_then(Value::as_str).unwrap_or("").trim().to_string()
}

// ----------------------------------------------------------------------------- the chat

async fn load(api: &Api, conv_id: &str) -> Result<Map<String, Value>, String> {
    let chats = api.repos.chats().await.map_err(failed)?;
    let who = api.repos.who().await.map_err(failed)?;
    let doc = chats.conv_get(who, conv_id.to_string(), None, true).await.map_err(failed)?;
    doc.and_then(|doc| doc.as_object().cloned()).ok_or_else(|| format!("Conversation not found: {}", repr(&json!(conv_id))))
}

/// `save_conversation`; `messages: Some(vec![])` clears the transcript.
async fn save(api: &Api, doc: Map<String, Value>, messages: Option<Vec<Value>>) -> Result<(), String> {
    save_doc(api, doc, messages, true).await
}

/// `save_conversation(touch_updated=touch)`.
pub(super) async fn save_doc(api: &Api, mut doc: Map<String, Value>, messages: Option<Vec<Value>>, touch: bool) -> Result<(), String> {
    let chats = api.repos.chats().await.map_err(failed)?;
    let who = api.repos.who().await.map_err(failed)?;
    let project_id = chats.conv_project_id(who.id.clone(), pystr(field(&doc, "id"))).await.map_err(failed)?.unwrap_or_else(|| ONE_LIST.into());
    doc.remove("messages");
    if touch {
        doc.insert("updated".into(), json!(crate::store::now()));
    }
    let save = Save { project_id, doc, messages, dirty_from: None, expect_rev: None, base_hashes: None, dirty_rows: Vec::new() };
    chats.conv_save(who, save).await.map_err(failed)?;
    Ok(())
}

fn messages(doc: &Map<String, Value>) -> Vec<Value> {
    doc.get("messages").and_then(Value::as_array).cloned().unwrap_or_default()
}

fn omitted(doc: &Map<String, Value>) -> Vec<String> {
    context_omit_set(field(doc, "context_omit")).into_iter().collect()
}

// ----------------------------------------------------------------------------- memory

/// `estimate_tokens`: about four characters a token.
fn estimate(chars: usize) -> i64 {
    (chars as i64 + 3) / 4
}

/// `_json_tokens`: `json.dumps` escapes every non-ASCII character.
fn json_tokens(value: &Value) -> i64 {
    match value {
        Value::Null => 0,
        Value::String(text) => estimate(text.chars().count()),
        _ => estimate(dumps(value).chars().map(|c| if c.is_ascii() { 1 } else if (c as u32) > 0xFFFF { 12 } else { 6 }).sum()),
    }
}

/// `estimate_messages_tokens`.
fn estimate_messages(messages: &[Value]) -> i64 {
    let mut total = 0;
    for message in messages {
        total += match &message["content"] {
            Value::String(text) => estimate(text.chars().count()),
            list @ Value::Array(_) => json_tokens(list),
            _ => 0,
        };
        for block in message["blocks"].as_array().into_iter().flatten().filter(|b| b.is_object()) {
            total += estimate(s(&block["name"]).chars().count()) + 8 + json_tokens(&block["arguments"]);
            if let Some(text) = block["text"].as_str() {
                total += estimate(text.chars().count());
            }
            total += match &block["result"] {
                Value::Object(result) => json_tokens(result.get("data").filter(|d| !d.is_null()).unwrap_or(&block["result"])),
                other => json_tokens(other),
            };
        }
    }
    total
}

/// `int(setting or default)`.
fn setting(settings: &Map<String, Value>, name: &str, default: i64) -> i64 {
    settings.get(name).filter(|v| truthy(v)).map_or(default, int)
}

/// `should_compress(force=False)`; `limit` is the chat's model window when it is listed.
pub(crate) fn should_compress(messages: &[Value], keep: i64, through: i64, summary: &str, settings: &Map<String, Value>, limit: Option<i64>) -> bool {
    let count = messages.len() as i64;
    let foldable = (count - keep).max(0);
    if foldable <= 0 || foldable <= through {
        return false;
    }
    let at_messages = setting(settings, "memory_compress_messages", 40).max(2).max(keep + 1);
    if count - through >= at_messages {
        return true;
    }
    let tokens = setting(settings, "memory_compress_tokens", 80_000).max(1000);
    estimate_messages(&meter::compacted(messages, summary, through, "")) >= pricing::high_water(tokens, limit)
}

/// The meter's view of a chat: its models, gateways and settings.
struct Meter {
    settings: Map<String, Value>,
    models: Models,
    gateways: Gateways,
}

impl Meter {
    async fn load(api: &Api) -> Result<Self, String> {
        let settings = api.repos.settings().await.map_err(failed)?.load_fields().await.map_err(failed)?;
        // ponytail: no gateway registrations here until the plugin sidecar answers them.
        Ok(Meter { settings, models: Models::load(api).await, gateways: Gateways::default() })
    }

    fn agent_provider(&self) -> String {
        s(field(&self.settings, "agent_provider")).trim().to_lowercase()
    }

    /// `compute_context_report`'s model and gateway: the asked model, else the chat's,
    /// else Settings'; the chat's gateway, else the one that owns the model.
    fn turn(&self, doc: &Map<String, Value>, asked: &str) -> (String, String) {
        let mut model = asked.trim().to_string();
        for fallback in [s(field(doc, "model")), s(field(&self.settings, "agent_model"))] {
            if model.is_empty() {
                model = fallback.trim().to_string();
            }
        }
        let mut provider = s(field(doc, "provider")).trim().to_lowercase();
        if provider.is_empty() && !model.is_empty() {
            provider = self.models.resolve_provider(&model, &self.agent_provider(), &self.gateways);
        }
        if provider.is_empty() {
            provider = self.agent_provider();
        }
        (model, provider)
    }

    /// `context_limit_for_model(...) or 0`.
    fn limit(&self, model: &str, provider: &str) -> i64 {
        self.models.context_limit(model, provider, &self.agent_provider()).unwrap_or(0)
    }

    /// `compute_context_report`'s breakdown, and what the next call costs.
    async fn report(&self, api: &Arc<Api>, doc: &Map<String, Value>, model: &str, provider: &str, mode: &str) -> (i64, Vec<Value>) {
        let (messages, summary, id) = (messages(doc), s(field(doc, "context_summary")), pystr(field(doc, "id")));
        let omit = context_omit_set(field(doc, "context_omit"));
        let snapshot = field(doc, "prompt_cache_snapshot");
        let skill_enabled = if omit.contains("skill") { String::new() } else { self.skills(api, doc).await };
        let gate = meter::skill_gated(&skill_enabled, mode, "", &messages, snapshot, &omit);
        let skill_active = if gate { String::new() } else { skill_enabled.clone() };
        let parts = system_prompt_parts(&self.inputs(api, doc, &skill_active, mode).await, Platform::this());
        let tools = if crate::agent::turn::context::mcp_tools_omitted(&omit) { Vec::new() } else { tool_floor(api, &id, mode).await };
        let history = meter::History {
            messages: &messages,
            summary: &summary,
            through: int(field(doc, "context_summary_through")),
            summary_tokens: int(field(doc, "context_summary_tokens")),
            conv_id: &id,
        };
        let fmt = Fmt::parse(&s(field(&self.settings, "tool_result_format")));
        let tokens = setting(&self.settings, "memory_compress_tokens", 80_000).max(1000);
        let high_water = pricing::high_water(tokens, self.models.context_limit(model, provider, &self.agent_provider()));
        let conversation = meter::conversation_report(&history, model, provider, fmt, Some(high_water));
        let freeze = truthy(field(&self.settings, "freeze_prompt_prefix"));
        // ponytail: no gateway registers a `cache_mode` here until the plugin sidecar answers it.
        let prompt = meter::Prompt {
            parts: &parts,
            omit: &omit,
            title: &s(field(doc, "title")),
            personality: &s(field(doc, "ducky_personality")),
            skill_enabled: &skill_enabled,
            skill_active: &skill_active,
            skill_gated: gate && !skill_enabled.trim().is_empty(),
            tools: &tools,
            freeze,
            snapshot,
            cache_mode: cache_mode(freeze, "", false),
        };
        let rows = meter::breakdown(&prompt, model, provider, &conversation, 0);
        (rows.iter().map(breakdown_used_tokens).sum(), rows)
    }

    /// The chat's skill index: its frozen `skill_snapshot`, else built from its selection.
    async fn skills(&self, api: &Api, doc: &Map<String, Value>) -> String {
        let snapshot = s(field(doc, "skill_snapshot"));
        if !snapshot.trim().is_empty() {
            return snapshot;
        }
        let (conv, settings) = (doc.clone(), self.settings.clone());
        crate::skills::on_pass(api, move |pass| {
            let sel = crate::skills::selection::for_conversation(&conv, &settings, &pass.list_pack_ids());
            crate::skills::skill_index::build_skill_prompt(pass, &sel, &None, false)
        })
        .await
        .unwrap_or_default()
    }

    /// What `get_system_prompt_parts` is given for the meter (no chat id: no plan block).
    async fn inputs(&self, api: &Api, doc: &Map<String, Value>, skill: &str, mode: &str) -> PromptInputs {
        let root = s(field(&self.settings, "uefn_project_root")).trim().to_string();
        let name = { let n = s(field(doc, "ducky_name")); if n.is_empty() { s(field(doc, "title")) } else { n } }.trim().to_string();
        let budget = setting(&self.settings, "memory_index_max_chars", 8_000).max(0) as usize;
        let memory = match api.repos.store().await {
            Ok(store) => crate::skills::memory::list_entries(store, &root).await.ok().map(|entries| (root.clone(), crate::skills::memory::index_markdown(&entries, 60, budget, "", &name))),
            Err(_) => None,
        };
        let auto_title = self.settings.get("chat_auto_title").is_none_or(truthy);
        let path = std::path::Path::new(&root);
        PromptInputs {
            listener_port: LISTENER_PORT,
            folder_project: !root.is_empty() && !crate::api::project_paths::has_uefnproject(path) && !path.join("Content").is_dir(),
            project_root: root,
            skill_text: skill.to_string(),
            mode_suffix: mode_suffix(mode).to_string(),
            ducky_personality: s(field(doc, "ducky_personality")),
            needs_name: auto_title && meter::is_placeholder_title(&name),
            memory,
            plan_protocol: crate::agent::plans::review::PLAN_PROTOCOL.to_string(),
            toon: Fmt::parse(&s(field(&self.settings, "tool_result_format"))) == Fmt::Toon,
            ducky_name: name,
            ..PromptInputs::default()
        }
    }

    /// `token_high_water(conv=...)`: the chat's own stored model and gateway.
    fn chat_window(&self, doc: &Map<String, Value>) -> Option<i64> {
        self.models.context_limit(&s(field(doc, "model")), &s(field(doc, "provider")), &self.agent_provider())
    }
}

/// What a chat's turn builds its prompt from (`get_system_prompt_parts` with its `conv_id`):
/// the meter's inputs (skills, memory, plan protocol), the chat's plan outline and the MCP
/// server's instructions, the plugin hosts' blocks ([`crate::plugins::prompt_extras`]), the
/// tool index of `tool_defs`, the local slim prompt and strict protection. None when the
/// settings can't be read. Python's turn never gates the skill index (`skill_gated` is the
/// meter's view only), so neither does this.
pub(super) async fn turn_prompt_inputs(api: &Api, doc: &Map<String, Value>, conv_id: &str, mode: &str, mcp_instructions: String, tool_defs: &[Value]) -> Option<PromptInputs> {
    let meter = Meter::load(api).await.ok()?;
    let skill = meter.skills(api, doc).await;
    let mut inputs = meter.inputs(api, doc, &skill, mode).await;
    let plan = crate::agent::plans::team::load_plan_view(api, conv_id, &inputs.project_root).await.ok().flatten();
    inputs.plan_block = plan.map(|plan| crate::agent::plans::ticks::prompt_block(&plan, 40)).unwrap_or_default();
    inputs.mcp_instructions = mcp_instructions;
    let provider = s(field(doc, "provider"));
    let extras = crate::plugins::prompt_extras(&provider).await;
    inputs.local_slim = super::extras::provider_wants_local_slim(&provider, Some(&extras["registration"]));
    if inputs.local_slim {
        let (conv, settings) = (doc.clone(), meter.settings.clone());
        let compact = crate::skills::on_pass(api, move |pass| {
            let sel = crate::skills::selection::for_conversation(&conv, &settings, &pass.list_pack_ids());
            crate::skills::skill_index::build_skill_prompt(pass, &sel, &None, true)
        });
        inputs.compact_skill_text = compact.await.ok();
    }
    plugin_blocks(&mut inputs, &extras, tool_defs).await;
    // `current_policy()` fails closed: rules that can't be read count as strict.
    inputs.strict_protection = crate::files::ignore::IgnorePolicy::from_settings(&meter.settings, Vec::new()).map_or(true, |policy| policy.strict);
    Some(inputs)
}

/// The desktop plugins', nested MCP servers' and tool index blocks. A tool's owner in the
/// index is the desktop plugin listing it, else "ducky" (`plugin_for_tool(name) or "ducky"`).
async fn plugin_blocks(inputs: &mut PromptInputs, extras: &Value, tool_defs: &[Value]) {
    use super::blocks;
    let rows = extras["desktop_rows"].as_array().cloned().unwrap_or_default();
    let prefs = extras["blender_prefs"].clone();
    let owners: std::collections::HashMap<String, String> = rows
        .iter()
        .flat_map(|row| row["tool_names"].as_array().into_iter().flatten().map(move |name| (pystr(name), pystr(&row["id"]))))
        .collect();
    // Blender's line checks its socket, so the block is built off the async workers.
    let desktop = tokio::task::spawn_blocking(move || blocks::desktop_plugins_block(&rows, &|pid| blocks::live_status_for(pid, &prefs)));
    inputs.desktop_plugins_block = desktop.await.unwrap_or_default();
    inputs.mcp_plugins_block = blocks::mcp_plugins_block(extras["mcp_manifests"].as_array().map_or(&[], Vec::as_slice));
    let desc_max = if inputs.local_slim { blocks::DESC_MAX_LOCAL } else { blocks::DESC_MAX };
    inputs.tool_index_block = blocks::tool_index_prompt_block(Some(tool_defs), desc_max, &|name| owners.get(name).cloned().unwrap_or_else(|| "ducky".into()));
}

// ----------------------------------------------------------------------------- tools

/// The tool floor the next call sends (`select_tools` of the chat's tool list), as schemas.
async fn tool_floor(api: &Arc<Api>, conv_id: &str, mode: &str) -> Vec<Value> {
    let who = json!({"conv_id": conv_id, "coding_agent": "ducky"});
    match tokio::time::timeout(TOOLS_WAIT, super::chat::McpTools::open(Arc::clone(api), who, mode)).await {
        Ok(Some((_, defs))) => super::toolsets::select_tools(&defs, mode.eq_ignore_ascii_case("plan")).iter().map(meter::tool_schema).collect(),
        _ => Vec::new(),
    }
}

/// The `mode` argument, "agent" when not given.
fn mode(args: &Value) -> String {
    let mode = arg_str(args, "mode").trim().to_lowercase();
    if mode.is_empty() { "agent".into() } else { mode }
}

async fn get_chat_context(api: &Arc<Api>, args: &Value) -> Out {
    let doc = load(api, arg_str(args, "conv_id").trim()).await?;
    let meter = Meter::load(api).await?;
    let settings = &meter.settings;
    let messages = messages(&doc);
    let keep = keep_last_messages(field(settings, "memory_keep_last_messages"));
    let summary = s(field(&doc, "context_summary"));
    let through = int(field(&doc, "context_summary_through"));
    let stored_tokens = int(field(&doc, "context_summary_tokens"));
    let tokens = if stored_tokens != 0 { stored_tokens } else { estimate(summary.chars().count()) };
    let report = usage::report(field(&doc, "token_usage"), &messages);
    let (model, provider) = meter.turn(&doc, &arg_str(args, "model"));
    // ponytail: no coding-agent registry here yet (the plugin host has it), so every chat
    // normalizes to Ducky's own meter until one is passed in.
    let registry = crate::agent::cli::agents::Registry::default();
    let agent = registry.normalize(Some(&s(field(&doc, "coding_agent"))));
    if agent != "ducky" {
        let cfg = crate::agent::cli::agents::coding_agent_cfg(&registry, field(settings, "coding_agents"), &agent);
        let who = external::Agent { id: &agent, token_provider: &agent, enabled: cfg.get("enabled").is_none_or(truthy), permission_mode: None };
        let tools = tool_floor(api, &pystr(field(&doc, "id")), "agent").await;
        let fmt = Fmt::parse(&s(field(settings, "tool_result_format")));
        let usage = external::report(&doc, &who, &model, &meter.models, &meter.gateways, &meter.agent_provider(), fmt, &tools);
        return Ok(with_memory(&doc, usage, &messages, keep, &summary, through, tokens, settings, meter.chat_window(&doc)));
    }
    let (used, breakdown) = meter.report(api, &doc, &model, &provider, &mode(args)).await;
    let calls = report["calls"].as_array().cloned().unwrap_or_default();
    let (input, output) = (int(&report["total_input"]), int(&report["total_output"]));
    let (read, write) = (int(&report["total_cache_read"]), int(&report["total_cache_write"]));
    let cost = if !calls.is_empty() {
        meter.models.usage_cost(&provider, &model, &calls, &meter.gateways)
    } else if input != 0 || output != 0 {
        // A chat logged before per-call usage: priced from its totals.
        meter.models.estimate_cost(&provider, &model, [input, output, read, write], &meter.gateways)
    } else {
        None
    };
    let priced: Vec<Value> = calls
        .into_iter()
        .map(|mut call| {
            let cost = meter.models.call_cost(&call, &provider, &model, &meter.gateways);
            if let Some(row) = call.as_object_mut() {
                row.insert("cost_usd".into(), json!(cost));
            }
            call
        })
        .collect();
    Ok(json!({
        "conv_id": field(&doc, "id"),
        "title": s(field(&doc, "title")),
        "used_tokens": used,
        "context_limit": meter.limit(&model, &provider),
        "input_tokens": input,
        "output_tokens": output,
        "total_tokens": report["total_tokens"],
        "total_cache_read": read,
        "total_cache_write": write,
        "cache_hit_rate": report["cache_hit_rate"],
        "cache_hit_rate_cumulative": report["cache_hit_rate_cumulative"],
        "call_count": report["call_count"],
        "calls": priced,
        "cost_usd": cost,
        "breakdown": breakdown,
        "omitted": omitted(&doc),
        "context_summary_tokens": tokens,
        "context_summary_through": through,
        "keep_last": keep,
        "message_count": messages.len(),
        "compress_recommended": should_compress(&messages, keep, through, &summary, settings, meter.chat_window(&doc)),
        "has_context_summary": !summary.trim().is_empty(),
    }))
}
/// `compress_chat_context` (`compress_conversation(force=True)`): the chat's older turns
/// folded into its rolling summary, saved on the chat where the meter reads it.
pub(crate) async fn compress_chat(api: Arc<Api>, args: Map<String, Value>) -> Out {
    let args = Value::Object(args);
    let doc = match load(&api, arg_str(&args, "conv_id").trim()).await {
        Ok(doc) => doc,
        Err(error) => return Ok(json!({"ok": false, "error": error})),
    };
    let meter = Meter::load(&api).await?;
    let window = meter.chat_window(&doc);
    let use_llm = args.get("use_llm").is_none_or(|_| arg_bool(&args, "use_llm"));
    compress_doc(&api, doc, &meter.settings, window, use_llm).await
}

/// [`compress_chat`] on a loaded chat. The digest's lasting notes go to the open project's
/// memory too (`_maybe_extract_durable`): folded away, they would leave the chat for good.
async fn compress_doc(api: &Api, mut doc: Map<String, Value>, settings: &Map<String, Value>, window: Option<i64>, use_llm: bool) -> Out {
    use crate::agent_host::context_memory::{compress, save_durable, summary_model, Summary};
    let messages = messages(&doc);
    let keep = keep_last_messages(field(settings, "memory_keep_last_messages"));
    let prior = Summary { text: s(field(&doc, "context_summary")), through: int(field(&doc, "context_summary_through")), tokens: int(field(&doc, "context_summary_tokens")) };
    let should = should_compress(&messages, keep, prior.through, &prior.text, settings, window);
    let model = use_llm.then(|| summary_model(settings));
    let (saved, answer) = compress(&messages, keep, &prior, should, true, model.as_deref()).await;
    if let Some(summary) = saved {
        doc.insert("context_summary".into(), json!(summary.text));
        doc.insert("context_summary_through".into(), json!(summary.through));
        doc.insert("context_summary_tokens".into(), json!(summary.tokens));
        let who = s(field(&doc, "ducky_name"));
        save_doc(api, doc, None, false).await?;
        let root = s(field(settings, "uefn_project_root")).trim().to_string();
        if let Ok(store) = api.repos.store().await {
            // Notes are a bonus on top of the saved summary: a failed save never fails the shortening.
            let _ = save_durable(store, &summary.text, &who, &root).await;
        }
    }
    Ok(answer)
}

/// The chat's rolling summary and the message count it covers.
fn memory_of(doc: &Map<String, Value>) -> (String, i64) {
    (s(field(doc, "context_summary")), int(field(doc, "context_summary_through")))
}

/// The runner's epoch compaction before a built-in turn: when `should_compress` says so,
/// the older turns fold into the summary (by the summary model, mechanically when
/// auto-compress is off). Answers the summary the turn sends; None when the chat can't be read.
pub(super) async fn compact_before_turn(api: &Api, conv_id: &str) -> Option<(String, i64)> {
    let meter = Meter::load(api).await.ok()?;
    let doc = load(api, conv_id).await.ok()?;
    let window = meter.chat_window(&doc);
    let use_llm = meter.settings.get("memory_auto_compress").is_none_or(truthy);
    epoch(api, doc, &meter.settings, window, use_llm).await
}

/// The chat's older turns folded at once, after the model said the chat is over its window:
/// the threshold no longer matters, the window was the proof. Answers the summary the retry
/// sends; None when nothing more could fold (too few messages), so a retry would fail the same.
pub(super) async fn shorten_after_too_long(api: &Api, conv_id: &str) -> Option<(String, i64)> {
    let meter = Meter::load(api).await.ok()?;
    let doc = load(api, conv_id).await.ok()?;
    let (_, before) = memory_of(&doc);
    let window = meter.chat_window(&doc);
    let use_llm = meter.settings.get("memory_auto_compress").is_none_or(truthy);
    compress_doc(api, doc, &meter.settings, window, use_llm).await.ok()?;
    let (summary, through) = memory_of(&load(api, conv_id).await.ok()?);
    (through > before && !summary.trim().is_empty()).then_some((summary, through))
}

/// [`compact_before_turn`] on a loaded chat.
async fn epoch(api: &Api, doc: Map<String, Value>, settings: &Map<String, Value>, window: Option<i64>, use_llm: bool) -> Option<(String, i64)> {
    let keep = keep_last_messages(field(settings, "memory_keep_last_messages"));
    let (summary, through) = memory_of(&doc);
    if !should_compress(&messages(&doc), keep, through, &summary, settings, window) {
        return Some((summary, through));
    }
    let id = s(field(&doc, "id"));
    compress_doc(api, doc, settings, window, use_llm).await.ok()?;
    Some(memory_of(&load(api, &id).await.ok()?))
}

/// `ducky_get_chat_context`'s answer: the chat, its `usage`, then its memory.
#[allow(clippy::too_many_arguments)]
fn with_memory(doc: &Map<String, Value>, usage: Map<String, Value>, messages: &[Value], keep: i64, summary: &str, through: i64, tokens: i64, settings: &Map<String, Value>, window: Option<i64>) -> Value {
    let mut out = Map::new();
    out.insert("conv_id".into(), field(doc, "id").clone());
    out.insert("title".into(), json!(s(field(doc, "title"))));
    out.extend(usage);
    for (key, value) in [
        ("context_summary_tokens", json!(tokens)),
        ("context_summary_through", json!(through)),
        ("keep_last", json!(keep)),
        ("message_count", json!(messages.len())),
        ("compress_recommended", json!(should_compress(messages, keep, through, summary, settings, window))),
        ("has_context_summary", json!(!summary.trim().is_empty())),
    ] {
        out.insert(key.into(), value);
    }
    Value::Object(out)
}

/// `_normalize_segments`.
fn segments(raw: &Value) -> Result<BTreeSet<String>, String> {
    let mut out = BTreeSet::new();
    for seg in raw.as_array().into_iter().flatten() {
        let key = s(seg).trim().to_lowercase();
        if key.is_empty() {
            continue;
        }
        if !SEGMENTS.contains(&key.as_str()) {
            return Err(format!("Unknown context segment: {}", repr(seg)));
        }
        out.insert(key);
    }
    if out.is_empty() {
        return Err("segments must not be empty".into());
    }
    Ok(out)
}

/// `_expand_mcp_tools`: MCP Tools is one row over two stored ids.
fn expand_mcp_tools(mut segs: BTreeSet<String>) -> BTreeSet<String> {
    if segs.remove("mcp_tools") {
        segs.extend(["tools".to_string(), "mcp".to_string()]);
    }
    segs
}

fn add_omit(doc: &mut Map<String, Value>, id: &str) {
    let omit = doc.entry("context_omit").or_insert_with(|| json!([]));
    if !omit.is_array() {
        *omit = json!([]);
    }
    if let Some(list) = omit.as_array_mut().filter(|list| !list.iter().any(|x| x == id)) {
        list.push(json!(id));
    }
}

fn remove_omit(doc: &mut Map<String, Value>, id: &str) {
    let Some(list) = doc.get("context_omit").and_then(Value::as_array).filter(|l| !l.is_empty()) else { return };
    let kept: Vec<Value> = list.iter().filter(|x| *x != id).cloned().collect();
    doc.insert("context_omit".into(), if kept.is_empty() { Value::Null } else { Value::Array(kept) });
}

/// `<chats>/<conv_id>/attachments`, for an id that names one folder.
fn attachments_dir(conv_id: &str) -> Option<std::path::PathBuf> {
    let safe = (1..=80).contains(&conv_id.len())
        && conv_id.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
        && conv_id.chars().any(|c| c != '.');
    safe.then(|| crate::app_data_dir().join("chats").join("projects").join(ONE_LIST).join("conversations").join(conv_id).join("attachments"))
}

/// The answer, and `usage_after` for the chat's model (`_usage_after`).
async fn finish(api: &Arc<Api>, args: &Value, doc: &Map<String, Value>, list: &str, done: BTreeSet<String>) -> Out {
    let meter = Meter::load(api).await?;
    let (model, provider) = meter.turn(doc, &arg_str(args, "model"));
    let omitted = omitted(doc);
    let mut out = Map::new();
    out.insert("ok".into(), json!(true));
    out.insert("conv_id".into(), field(doc, "id").clone());
    out.insert("title".into(), json!(s(field(doc, "title"))));
    out.insert(list.into(), json!(done));
    out.insert("omitted".into(), json!(omitted));
    let (used, _) = meter.report(api, doc, &model, &provider, &mode(args)).await;
    out.insert("usage_after".into(), json!({"used_tokens": used, "context_limit": meter.limit(&model, &provider), "omitted": omitted}));
    Ok(Value::Object(out))
}

/// `reset_context`.
async fn reset(api: &Arc<Api>, args: &Value) -> Out {
    let mut doc = load(api, arg_str(args, "conv_id").trim()).await?;
    let id = pystr(field(&doc, "id"));
    let mut segs = expand_mcp_tools(segments(&args["segments"])?);
    if segs.remove("all") {
        segs.insert("conversation".into());
        segs.extend(OMIT_IDS.map(String::from));
    }
    let mut cleared = BTreeSet::new();
    if segs.remove("session") {
        // Between tasks only: never stop a working agent to give it a new session.
        if RUNS.is_running(&id) {
            return Err("This chat's agent is working; start a fresh session after its turn ends.".into());
        }
        doc.insert("upstream_session_id".into(), json!(""));
        doc.insert("coding_agent_stats".into(), Value::Null);
        cleared.insert("session".to_string());
    }
    if !segs.is_empty() && RUNS.is_running(&id) {
        let _ = RUNS.cancel(&id, false);
        let _ = RUNS.wait_for_idle(&id, Duration::from_secs(2)).await;
    }
    let mut transcript = None;
    if segs.contains("conversation") || segs.contains("summarized") {
        // ponytail: refuses while the run is still going, whichever chat is on screen.
        if RUNS.is_running(&id) {
            return Err("Cannot clear conversation on the chat that is currently running. Cancel the agent first.".into());
        }
        transcript = Some(Vec::new());
        doc.insert("messages".into(), json!([]));
        doc.insert("upstream_session_id".into(), json!(""));
        doc.insert("coding_agent_stats".into(), Value::Null);
        doc.insert("token_usage".into(), usage::empty());
        if let Some(dir) = attachments_dir(&id) {
            let _ = tokio::fs::remove_dir_all(dir).await;
        }
        cleared.extend(["conversation", "summarized"].into_iter().filter(|x| segs.contains(*x)).map(String::from));
    }
    if segs.contains("skill") {
        add_omit(&mut doc, "skill");
        let packs = crate::skills::on_pass(api, |pass| pass.list_pack_ids()).await?;
        doc.insert("skill_snapshot".into(), json!(""));
        doc.insert("disabled_packs".into(), json!(packs));
        for name in ["enabled_packs", "enabled_subskills", "enabled_skills"] {
            doc.insert(name.into(), Value::Null);
        }
        cleared.insert("skill".to_string());
    }
    for omit_id in OMIT_IDS.into_iter().filter(|x| *x != "skill" && segs.contains(*x)) {
        add_omit(&mut doc, omit_id);
        cleared.insert(if matches!(omit_id, "tools" | "mcp") { "mcp_tools" } else { omit_id }.to_string());
    }
    save(api, doc.clone(), transcript).await?;
    api.publish(vec![json!({"type": "context_changed", "conv_id": id})]);
    finish(api, args, &doc, "cleared", cleared).await
}

/// `restore_context`.
async fn restore(api: &Arc<Api>, args: &Value) -> Out {
    let mut doc = load(api, arg_str(args, "conv_id").trim()).await?;
    let id = pystr(field(&doc, "id"));
    let mut segs = expand_mcp_tools(segments(&args["segments"])?);
    if segs.contains("all") {
        segs = BTreeSet::from(OMIT_IDS.map(String::from));
    }
    let mut restored = BTreeSet::new();
    for omit_id in OMIT_IDS.into_iter().filter(|x| segs.contains(*x)) {
        remove_omit(&mut doc, omit_id);
        restored.insert(if matches!(omit_id, "tools" | "mcp") { "mcp_tools" } else { omit_id }.to_string());
        if omit_id == "skill" {
            doc.insert("disabled_packs".into(), json!([]));
            doc.insert("skill_snapshot".into(), json!(""));
        }
    }
    save(api, doc.clone(), None).await?;
    api.publish(vec![json!({"type": "context_changed", "conv_id": id})]);
    finish(api, args, &doc, "restored", restored).await
}

/// `request_fresh`: the next turn starts a new session with this handoff.
async fn fresh_session(api: &Api, args: &Value, who: &Value) -> Out {
    let text = arg_str(args, "handoff").trim().to_string();
    if text.is_empty() {
        return Err("handoff must not be empty".into());
    }
    let me = caller(who);
    if me.is_empty() {
        return Err("No calling chat: only an agent can ask for its own fresh session.".into());
    }
    let store = api.repos.store().await.map_err(failed)?;
    kv::set_doc(store, "workspace_state", format!("fresh_session:{me}"), json!({"handoff": text, "at": crate::store::now()})).await.map_err(failed)?;
    crate::panel_chats::context_checkpoint::mark_answered(store, &me, "fresh", "").await;
    Ok(json!({"status": "after_this_turn", "conv_id": me, "handoff_chars": text.chars().count()}))
}

/// `request_compact`: the next turn starts by compacting this chat's session.
async fn compact_session(api: &Api, args: &Value, who: &Value) -> Out {
    let me = caller(who);
    if me.is_empty() {
        return Err("No calling chat: only an agent can compact its own session.".into());
    }
    let reason = arg_str(args, "reason").trim().to_string();
    let store = api.repos.store().await.map_err(failed)?;
    kv::set_doc(store, "workspace_state", format!("compact_session:{me}"), json!({"reason": reason, "at": crate::store::now()})).await.map_err(failed)?;
    crate::panel_chats::context_checkpoint::mark_answered(store, &me, "compact", &reason).await;
    Ok(json!({"status": "before_next_turn", "conv_id": me}))
}

async fn rename_self(api: Arc<Api>, args: &Value, who: &Value) -> Out {
    let conv_id = caller(who);
    let cleaned = sanitize_role_title(&arg_str(args, "title"));
    if conv_id.is_empty() || cleaned.is_empty() {
        return Err("A bound conversation and a nonempty task name are required.".into());
    }
    let fields = Map::from_iter([("conv_id".to_string(), json!(conv_id)), ("title".to_string(), json!(cleaned))]);
    crate::api::chats::rename_conversation(api, fields).await?;
    Ok(json!({"id": conv_id, "title": cleaned}))
}

/// `sanitize_role_title`: a model's reply down to a bare job title of at most four words
/// and 40 characters, title-cased only when it was all lowercase.
pub fn sanitize_role_title(raw: &str) -> String {
    let line = raw.trim().split(['\n', '\r', '\x0b', '\x0c', '\x1c', '\x1d', '\x1e', '\u{85}', '\u{2028}', '\u{2029}']).next().unwrap_or("");
    let text = line.trim().trim_matches(['`', '*', '_']).trim_matches(['"', '\'', '“', '”', '‘', '’']);
    let text = text.trim_end_matches(['.', ',', ';', ':', '!', '?']).trim();
    let words: Vec<&str> = text.split_whitespace().take(4).collect();
    let text: String = words.join(" ").chars().take(40).collect::<String>().trim().to_string();
    let cased = text.chars().any(|c| c.is_lowercase() || c.is_uppercase());
    if !cased || text.chars().any(char::is_uppercase) {
        return text;
    }
    let mut titled = String::new();
    let mut after_letter = false;
    for c in text.chars() {
        if c.is_alphabetic() {
            if after_letter { titled.extend(c.to_lowercase()) } else { titled.extend(c.to_uppercase()) }
            after_letter = true;
        } else {
            titled.push(c);
            after_letter = false;
        }
    }
    titled
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_title_is_cut_and_cased_like_python() {
        assert_eq!(sanitize_role_title("  **\"verse coder for npcs.\"**\nmore"), "Verse Coder For Npcs");
        assert_eq!(sanitize_role_title("NPC VFX Artist!"), "NPC VFX Artist");
        assert_eq!(sanitize_role_title("a b c d e f"), "A B C D");
        assert_eq!(sanitize_role_title("   "), "");
        assert_eq!(sanitize_role_title("3d   modeler"), "3D Modeler");
    }

    #[test]
    fn segments_refuse_like_python() {
        assert_eq!(segments(&json!(["Nope"])).unwrap_err(), "Unknown context segment: 'Nope'");
        assert_eq!(segments(&json!(["", null])).unwrap_err(), "segments must not be empty");
        assert_eq!(expand_mcp_tools(segments(&json!([" MCP_Tools "])).unwrap()), BTreeSet::from(["mcp".to_string(), "tools".to_string()]));
    }

    #[test]
    fn compress_counts_messages_then_tokens() {
        let rows: Vec<Value> = (0..30).map(|n| json!({"role": "user", "content": format!("m{n}")})).collect();
        let settings = Map::new();
        assert!(!should_compress(&rows, 20, 0, "", &settings, None));
        let more: Vec<Value> = (0..45).map(|n| json!({"role": "user", "content": format!("m{n}")})).collect();
        assert!(should_compress(&more, 20, 0, "", &settings, None));
        assert!(!should_compress(&more, 20, 30, "summary", &settings, None));
        // 30 messages of ~600 tokens pass a 1000-token high-water (a 1500-token window).
        let long: Vec<Value> = (0..30).map(|_| json!({"role": "user", "content": "x".repeat(2400)})).collect();
        assert!(!should_compress(&long[..21], 20, 0, "", &settings, None));
        assert!(should_compress(&long, 20, 0, "", &settings, Some(1500)));
        assert_eq!(json_tokens(&json!({"a": "é"})), estimate("{\"a\": \"\\u00e9\"}".len()));
    }

    #[tokio::test]
    async fn a_saved_summary_is_what_the_next_status_reads() {
        let dir = std::env::temp_dir().join(format!("ducky-compress-{}", crate::api::uuid4()));
        std::fs::create_dir_all(&dir).unwrap();
        let api = Api::new(Arc::new(crate::store::http::Repos::new(dir.clone())), std::collections::HashMap::new());
        let rows: Vec<Value> = (0..45).map(|n| json!({"role": if n % 2 == 0 { "user" } else { "assistant" }, "content": format!("m{n}")})).collect();
        let doc = json!({"id": "conv-compress", "title": "t", "updated": 1.0}).as_object().cloned().unwrap();
        save_doc(&api, doc, Some(rows.clone()), false).await.unwrap();
        let settings = Map::new();
        let answer = compress_doc(&api, load(&api, "conv-compress").await.unwrap(), &settings, None, false).await.unwrap();
        assert_eq!((answer["compressed"].clone(), answer["method"].clone()), (json!(true), json!("mechanical")), "{answer}");
        let doc = load(&api, "conv-compress").await.unwrap();
        let (summary, through) = (s(field(&doc, "context_summary")), int(field(&doc, "context_summary_through")));
        assert!(summary.starts_with("Original goal: m0"), "{summary}");
        assert_eq!(through, answer["context_summary_through"].as_i64().unwrap());
        assert_eq!(int(field(&doc, "context_summary_tokens")), answer["context_summary_tokens"].as_i64().unwrap());
        assert_eq!(field(&doc, "updated"), &json!(1.0), "a compress keeps the chat's updated time");
        let status = with_memory(&doc, Map::new(), &messages(&doc), 20, &summary, through, 0, &settings, None);
        assert_eq!((status["has_context_summary"].clone(), status["compress_recommended"].clone()), (json!(true), json!(false)));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_turn_compacts_a_long_chat_first_and_sends_the_summary_and_the_rest() {
        let dir = std::env::temp_dir().join(format!("ducky-epoch-{}", crate::api::uuid4()));
        std::fs::create_dir_all(&dir).unwrap();
        let api = Api::new(Arc::new(crate::store::http::Repos::new(dir.clone())), std::collections::HashMap::new());
        let rows: Vec<Value> = (0..45).map(|n| json!({"role": if n % 2 == 0 { "user" } else { "assistant" }, "content": format!("m{n}")})).collect();
        let settings = Map::new();
        for (id, count) in [("conv-short", 10), ("conv-long", 45)] {
            let doc = json!({"id": id, "title": "t", "updated": 1.0}).as_object().cloned().unwrap();
            save_doc(&api, doc, Some(rows[..count].to_vec()), false).await.unwrap();
        }
        let short = epoch(&api, load(&api, "conv-short").await.unwrap(), &settings, None, false).await.unwrap();
        assert_eq!(short, (String::new(), 0), "a short chat is sent whole");
        let (summary, through) = epoch(&api, load(&api, "conv-long").await.unwrap(), &settings, None, false).await.unwrap();
        assert!(through > 0 && summary.starts_with("Original goal: m0"), "{through} {summary}");
        let sent = meter::compacted(&rows, &summary, through, "conv-long");
        assert_eq!(sent.len(), 1 + 45 - through as usize);
        assert!(pystr(&sent[0]["content"]).contains(&summary));
        assert_eq!(sent[1], rows[through as usize]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_shortened_chats_lasting_notes_reach_its_projects_memory_once() {
        use crate::agent_host::context_memory::{durable_entry, save_durable};
        let dir = std::env::temp_dir().join(format!("ducky-notes-{}", crate::api::uuid4()));
        let root = dir.join("Isle");
        std::fs::create_dir_all(root.join("Content")).unwrap();
        let api = Api::new(Arc::new(crate::store::http::Repos::new(dir.clone())), std::collections::HashMap::new());
        let mut rows: Vec<Value> = (0..30).map(|n| json!({"role": if n % 2 == 0 { "user" } else { "assistant" }, "content": format!("m{n}")})).collect();
        rows[1] = json!({"role": "assistant", "content": "Settled:\n- Always place devices from the Content Drawer path\n- Never scale Fortnite devices\n- nothing to keep here"});
        let doc = json!({"id": "conv-notes", "title": "t", "ducky_name": "Verse Coder", "updated": 1.0}).as_object().cloned().unwrap();
        save_doc(&api, doc, Some(rows), false).await.unwrap();
        let settings = Map::from_iter([("uefn_project_root".to_string(), json!(root.to_string_lossy()))]);
        let store = api.repos.store().await.unwrap();
        let notes = || async {
            let entry = crate::skills::memory::read_entry(store, &durable_entry("Verse Coder").unwrap(), &root.to_string_lossy()).await.unwrap();
            entry.map(|e| pystr(&e["content"])).unwrap_or_default()
        };
        compress_doc(&api, load(&api, "conv-notes").await.unwrap(), &settings, None, false).await.unwrap();
        let first = notes().await;
        assert!(first.contains("- Always place devices from the Content Drawer path") && first.contains("- Never scale Fortnite devices"), "{first}");
        assert!(!first.contains("nothing to keep"), "{first}");
        compress_doc(&api, load(&api, "conv-notes").await.unwrap(), &settings, None, false).await.unwrap();
        let again = notes().await;
        assert_eq!(again.matches("Never scale Fortnite devices").count(), 1, "no second copy: {again}");
        assert_eq!(save_durable(store, "- Always use this path", "Verse Coder", "").await, Ok(0), "a chat outside any project saves nothing");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_chat_over_the_window_folds_below_the_threshold_and_only_once() {
        let dir = std::env::temp_dir().join(format!("ducky-too-long-{}", crate::api::uuid4()));
        std::fs::create_dir_all(&dir).unwrap();
        let api = Api::new(Arc::new(crate::store::http::Repos::new(dir.clone())), std::collections::HashMap::new());
        // Mechanical folding only: a test never calls a summary model.
        let fields = Map::from_iter([("memory_auto_compress".to_string(), json!(false))]);
        api.repos.settings().await.unwrap().save_fields(fields, Map::new(), None).await.unwrap();
        let rows: Vec<Value> = (0..30).map(|n| json!({"role": if n % 2 == 0 { "user" } else { "assistant" }, "content": format!("m{n}")})).collect();
        for (id, count) in [("conv-few", 3), ("conv-many", 30)] {
            let doc = json!({"id": id, "title": "t", "updated": 1.0}).as_object().cloned().unwrap();
            save_doc(&api, doc, Some(rows[..count].to_vec()), false).await.unwrap();
        }
        assert!(!should_compress(&rows, 20, 0, "", &Map::new(), None), "under the usual threshold");
        let (summary, through) = shorten_after_too_long(&api, "conv-many").await.expect("folded");
        assert!(through > 0 && summary.starts_with("Original goal: m0"), "{through} {summary}");
        assert_eq!(shorten_after_too_long(&api, "conv-many").await, None, "nothing new to fold the second time");
        assert_eq!(shorten_after_too_long(&api, "conv-few").await, None, "too few messages to fold");
        let _ = std::fs::remove_dir_all(dir);
    }
}
