//! The context meter (`frontend/ui_web/context_tokens.py` `compute_context_report`,
//! `_conversation_report`, `_apply_stale_clear_for_meter`; `backend/agent/context_trim.py`;
//! `context_memory.build_compacted_messages`; `backend/agent/prompt_cache.py`'s drift):
//! what the next call sends of the prompt and the history, with the same stale tool
//! results stubbed that the runner stubs.
//!
//! ponytail: a cleared stub is written in `UEFN_DUCKY_TOOL_FORMAT` (else TOON), as Python's
//! meter process does with no run's format override set.

use std::collections::BTreeSet;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{json, Map, Value};

use super::context::{
    breakdown_item, breakdown_item_omitted, count_tokens, mcp_tools_omitted, message_image_tokens, message_item, message_text, split_sections, tool_server, Extra,
};
use super::format::{self, Fmt};
use crate::store::pyjson::{dumps, pystr, repr, truthy};

pub const MEMORY_PREFIX: &str = "[Context memory — compressed older turns; full history remains saved in this chat]";
const KEEP_RECENT_TOOL_RESULTS: usize = 5;
const EXCLUDE_TOOLS: [&str; 1] = ["ducky_ask_user"];
const MIN_CLEARABLE_CHARS: usize = 200;
const CLEARED_MARKER: &str = "[Old tool result cleared";
const IMAGE_CLEARED: &str = "[image cleared]";

fn s(value: &Value) -> String {
    if truthy(value) { pystr(value) } else { String::new() }
}

/// `context_memory_head`: the summary as the first message the model reads.
pub fn memory_head(summary: &str, conv_id: &str) -> Value {
    let cid = conv_id.trim();
    let prefix = if cid.is_empty() {
        MEMORY_PREFIX.to_string()
    } else {
        format!("{MEMORY_PREFIX}\nFull history: ducky_read_chat({}) — search it if a detail is missing here.", repr(&json!(cid)))
    };
    json!({"role": "user", "content": format!("{prefix}\n\n{}", summary.trim())})
}

/// `build_compacted_messages`: the summary's head, then what came after it.
pub fn compacted(messages: &[Value], summary: &str, through: i64, conv_id: &str) -> Vec<Value> {
    if through > 0 && !summary.trim().is_empty() {
        let from = (through as usize).min(messages.len());
        return std::iter::once(memory_head(summary, conv_id)).chain(messages[from..].iter().cloned()).collect();
    }
    messages.to_vec()
}

fn estimate(chars: usize) -> i64 {
    (chars as i64 + 3) / 4
}

fn is_cleared(text: &str) -> bool {
    text.contains(CLEARED_MARKER) || text.contains(IMAGE_CLEARED)
}

/// `high_water_thresholds`: (trigger, target) at a half and a quarter of the high-water.
fn thresholds(high_water: i64) -> (i64, i64) {
    let hw = high_water.max(1) as f64;
    (((hw * 0.5) as i64).max(1), ((hw * 0.25) as i64).max(0))
}

/// `plan_clears` (force off): the oldest results to stub, or none when clearing frees too little.
fn plan_clears(sizes: &[i64], keep_recent: usize, trigger: i64, target: i64) -> Vec<usize> {
    if sizes.len() <= keep_recent {
        return Vec::new();
    }
    let total: i64 = sizes.iter().map(|n| (*n).max(0)).sum();
    let (trigger, target) = (trigger.max(0), target.max(0));
    if total < trigger || total <= target {
        return Vec::new();
    }
    let (mut chosen, mut remaining, mut freed) = (Vec::new(), total, 0);
    for (i, size) in sizes.iter().enumerate().take(sizes.len() - keep_recent) {
        if remaining <= target {
            break;
        }
        chosen.push(i);
        remaining -= (*size).max(0);
        freed += (*size).max(0);
    }
    if freed < (trigger - target).max(0) {
        return Vec::new();
    }
    chosen
}

/// `cleared_stub`: what the model reads instead of an old result.
fn cleared_stub(ok: bool, tool: &str, chars: usize, conv_id: &str) -> String {
    let cid = conv_id.trim();
    let hint = if cid.is_empty() {
        "Re-call the tool if you need it again.".to_string()
    } else {
        format!("Re-call the tool, or ducky_read_chat({}) for the original result.", repr(&json!(cid)))
    };
    let tool = if tool.is_empty() { "tool" } else { tool };
    let payload = dumps(&json!({"ok": ok, "tool": tool, "data": format!("{CLEARED_MARKER} ({chars} chars). {hint}]")}));
    format::tool_result(tool, &payload, Fmt::parse(&std::env::var("UEFN_DUCKY_TOOL_FORMAT").unwrap_or_default()))
}

/// `_apply_stale_clear_for_meter`: the history with the stubs the runner will send.
fn stale_clear(mut messages: Vec<Value>, fmt: Fmt, conv_id: &str, high_water: i64) -> Vec<Value> {
    // (message, block or None for a capture's images, size, chars, tool, ok)
    let mut entries: Vec<(usize, Option<usize>, i64, usize, String, bool)> = Vec::new();
    for (mi, message) in messages.iter().enumerate() {
        for (bi, block) in message.get("blocks").and_then(Value::as_array).into_iter().flatten().enumerate() {
            if !block.is_object() || block["type"] != "tool_call" {
                continue;
            }
            let name = s(&block["name"]);
            if EXCLUDE_TOOLS.contains(&name.as_str()) {
                continue;
            }
            let text = format::tool_block(block, fmt);
            let chars = text.chars().count();
            if is_cleared(&text) || chars < MIN_CLEARABLE_CHARS {
                continue;
            }
            entries.push((mi, Some(bi), estimate(chars), chars, name, s(&block["status"]) != "error"));
        }
        if s(&message["role"]) == "user" {
            let content = s(&message["content"]);
            if content.trim_start().starts_with("[capture attached") && !is_cleared(&content) {
                let images = message_image_tokens(message);
                if images > 0 {
                    entries.push((mi, None, images, content.chars().count(), String::new(), true));
                }
            }
        }
    }
    let (trigger, target) = thresholds(high_water);
    let sizes: Vec<i64> = entries.iter().map(|e| e.2).collect();
    for i in plan_clears(&sizes, KEEP_RECENT_TOOL_RESULTS, trigger, target) {
        let (mi, bi, _, chars, name, ok) = &entries[i];
        let Some(message) = messages[*mi].as_object_mut() else { continue };
        match bi {
            None => {
                message.insert("attachments".into(), json!([]));
                message.insert("content".into(), json!(IMAGE_CLEARED));
            }
            Some(bi) => {
                if let Some(block) = message.get_mut("blocks").and_then(Value::as_array_mut).and_then(|b| b.get_mut(*bi)).and_then(Value::as_object_mut) {
                    block.insert("llm_content".into(), json!(cleared_stub(*ok, name, *chars, conv_id)));
                }
            }
        }
    }
    messages
}

/// What the history costs the next call (`_conversation_report`).
#[derive(Default, Debug, PartialEq)]
pub struct Conversation {
    pub summarized: i64,
    pub conversation: i64,
    pub summarized_items: Vec<Value>,
    pub conversation_items: Vec<Value>,
}

/// The chat's history as counted for the meter.
pub struct History<'a> {
    pub messages: &'a [Value],
    pub summary: &'a str,
    pub through: i64,
    pub summary_tokens: i64,
    pub conv_id: &'a str,
}

/// `_conversation_report`; `high_water` is `token_high_water` for the turn's model, and
/// None sends the history without stubs (`apply_stale_clear=False`).
pub fn conversation_report(history: &History, model: &str, provider: &str, fmt: Fmt, high_water: Option<i64>) -> Conversation {
    let messages = history.messages;
    if messages.is_empty() {
        return Conversation::default();
    }
    // `keep_last` only matters when compressing, never for the view.
    let view = compacted(messages, history.summary, history.through, history.conv_id);
    let mut out = Conversation::default();
    let tail = if view.len() < messages.len() {
        out.summarized = count_tokens(&message_text(&view[0], fmt), model, provider);
        if out.summarized == 0 && history.summary_tokens != 0 {
            out.summarized = history.summary_tokens;
        }
        if out.summarized != 0 {
            out.summarized_items.push(json!({"label": "Rolling context summary", "tokens": out.summarized}));
        }
        view[1..].to_vec()
    } else {
        messages.to_vec()
    };
    let tail = match high_water {
        Some(high_water) => stale_clear(tail, fmt, history.conv_id, high_water),
        None => tail,
    };
    for (i, message) in tail.iter().enumerate() {
        let tokens = count_tokens(&message_text(message, fmt), model, provider) + message_image_tokens(message);
        out.conversation += tokens;
        if tokens > 0 {
            out.conversation_items.push(message_item(message, i + 1, tokens));
        }
    }
    out
}

// ----------------------------------------------------------------------------- the prompt

const SKILL_HEADER: &str = "\n## UEFN operator skill (follow exactly for wiring and Verse devices)\n";
const INTRO: &str = "You are the UEFN Ducky agent embedded in UEFN-Ducky.exe. You edit Fortnite Creative / UEFN projects using MCP tools only.\n";
/// The rows of the frozen (cached) prompt prefix.
const FROZEN_IDS: [&str; 4] = ["mcp_tools", "skill", "personality", "rules"];

/// `SKILL_INTENT_RE`: the operator skill is only sent to chats doing Verse/device work.
static SKILL_INTENT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(create|write|edit|add|make|build|implement|fix|compile|verse|devices?|granters?|triggers?|wiring|wire|@editable|spawn|place|put|wallet|currency|file|files|directly|code|logic|npc|grant|walk|\.verse)\b").unwrap()
});

/// `skill_intent_matched`: the draft or any earlier user message looks like Verse/device work.
pub fn skill_intent_matched(text: &str, history: &[Value]) -> bool {
    SKILL_INTENT.is_match(text) || history.iter().filter(|m| m["role"] == "user").any(|m| m["content"].as_str().is_some_and(|c| SKILL_INTENT.is_match(c)))
}

static PLACEHOLDER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^(new\s*ducky|new\s*chat|ducky|chat|group|sub-?agent)\s*\d*$").unwrap());

/// `is_placeholder_title`: the chat still has the name it was made with ("NewDucky1").
pub fn is_placeholder_title(title: &str) -> bool {
    let text = title.trim();
    text.is_empty() || PLACEHOLDER.is_match(text)
}

/// `_normalize_snapshot`'s blocks: the chat's frozen prompt blocks, as text.
fn snapshot_blocks(snapshot: &Value) -> Option<Map<String, Value>> {
    let blocks = snapshot.get("blocks")?.as_object()?;
    Some(blocks.iter().map(|(k, v)| (k.clone(), json!(pystr(v)))).collect())
}

/// `snapshot_has_block`.
pub fn snapshot_has_block(snapshot: &Value, key: &str) -> bool {
    snapshot_blocks(snapshot).is_some_and(|b| b.get(key).and_then(Value::as_str).is_some_and(|t| !t.trim().is_empty()))
}

fn part<'a>(parts: &'a Map<String, Value>, key: &str) -> &'a str {
    parts.get(key).and_then(Value::as_str).unwrap_or_default()
}

/// `_blocks_from_parts`: the blocks a frozen prefix is made of.
fn live_blocks(parts: &Map<String, Value>, omit: &BTreeSet<String>) -> Map<String, Value> {
    let mut blocks = Map::new();
    let mut put = |k: &str, v: String| {
        blocks.insert(k.into(), json!(v));
    };
    if !omit.contains("system") {
        put("intro", INTRO.into());
    }
    if !omit.contains("mcp") {
        put("mcp", part(parts, "mcp").trim().into());
    }
    let index = part(parts, "tool_index").trim();
    if !omit.contains("tool_index") && !omit.contains("mcp") && !index.is_empty() {
        put("tool_index", if index.ends_with('\n') { index.into() } else { format!("{index}\n") });
    }
    let skill = part(parts, "skill").trim();
    if !omit.contains("skill") && !skill.is_empty() {
        put("skill", format!("{}{skill}\n", SKILL_HEADER.trim_start_matches('\n')));
    }
    if !omit.contains("personality") {
        put("personality", part(parts, "personality").trim().into());
    }
    if !omit.contains("rules") {
        put("rules", part(parts, "static_rules").into());
    }
    blocks
}

/// `drift_block`: what changed since the chat's prefix was frozen.
fn drift_block(live: &Map<String, Value>, frozen: &Map<String, Value>) -> String {
    let mut lines = Vec::new();
    for key in ["mcp", "tool_index", "skill", "rules", "personality"] {
        let text = |m: &Map<String, Value>| m.get(key).and_then(Value::as_str).unwrap_or_default().trim().to_string();
        let now = text(live);
        if now.is_empty() || now == text(frozen) {
            continue;
        }
        lines.push(format!("- {} changed since this chat's frozen prefix was captured.", key.replace('_', " ")));
        let heading = match key {
            "skill" => "Updated skill",
            "mcp" => "Updated MCP instructions",
            "rules" => "Updated rules",
            "tool_index" => "Updated tool index",
            _ => continue,
        };
        lines.push(format!("\n### {heading}\n{now}\n"));
    }
    lines.join("\n").trim().to_string()
}

/// `frozen_prefix_for_conv` read-only: the snapshot's blocks while it still fits the
/// prompt, else the live ones (no drift).
fn cache_drift(parts: &Map<String, Value>, omit: &BTreeSet<String>, snapshot: &Value) -> String {
    let live = live_blocks(parts, omit);
    let slim = matches!(part(parts, "local_slim").trim(), "1" | "true" | "yes");
    let version = snapshot.get("version").filter(|v| truthy(v)).map_or(2, crate::store::pyjson::int);
    match snapshot_blocks(snapshot) {
        Some(frozen) if !frozen.is_empty() && snapshot.get("local_slim").is_some_and(truthy) == slim && version >= 2 => drift_block(&live, &frozen),
        _ => String::new(),
    }
}

/// `_slim_schema`: no titles, `$refs`, trivial defaults or hidden params; `anyOf [X, null]` is X.
fn slim_schema(node: &Value) -> Value {
    const DROP: [&str; 11] = ["title", "additionalProperties", "additional_properties", "$schema", "$id", "$ref", "$defs", "definitions", "unevaluatedProperties", "examples", "prefixItems"];
    let trivial = |v: &Value| match v {
        Value::Null => true,
        Value::Bool(b) => !b,
        Value::Number(n) => n.as_f64() == Some(0.0),
        Value::String(s) => s.is_empty(),
        Value::Array(a) => a.is_empty(),
        Value::Object(o) => o.is_empty(),
    };
    let node = match node {
        Value::Array(items) => return Value::Array(items.iter().map(slim_schema).collect()),
        Value::Object(node) => node,
        other => return other.clone(),
    };
    let mut out = Map::new();
    for (key, value) in node {
        if DROP.contains(&key.as_str()) || (key == "default" && trivial(value)) {
            continue;
        }
        let slimmed = match (key.as_str(), value.as_object()) {
            ("properties", Some(props)) => Value::Object(props.iter().filter(|(k, _)| *k != "pretty").map(|(k, v)| (k.clone(), slim_schema(v))).collect()),
            _ => slim_schema(value),
        };
        out.insert(key.clone(), slimmed);
    }
    if let Some(any_of) = out.get("anyOf").and_then(Value::as_array).filter(|a| a.len() == 2) {
        let kept: Vec<&Value> = any_of.iter().filter(|x| **x != json!({"type": "null"})).collect();
        if let [Value::Object(only)] = kept.as_slice() {
            let mut merged = only.clone();
            for (k, v) in &out {
                if k != "anyOf" && !merged.contains_key(k) {
                    merged.insert(k.clone(), v.clone());
                }
            }
            return Value::Object(merged);
        }
    }
    Value::Object(out)
}

/// `mcp_tool_to_anthropic`: a `tools/list` row as the model is sent it (no gateway names
/// another `tool_schema` here).
pub fn tool_schema(tool: &Value) -> Value {
    let name = s(&tool["name"]);
    let description = super::context::splitlines(&s(&tool["description"])).into_iter().map(str::trim).collect::<Vec<_>>().join("\n").trim().to_string();
    let input = if truthy(&tool["inputSchema"]) { tool["inputSchema"].clone() } else { json!({"type": "object", "properties": {}}) };
    let mut schema = slim_schema(&input);
    if let Some(obj) = schema.as_object_mut() {
        if let Some(required) = obj.get("required").and_then(Value::as_array) {
            let kept: Vec<Value> = required.iter().filter(|r| r.as_str() != Some("pretty")).cloned().collect();
            if kept.is_empty() {
                obj.remove("required");
            } else {
                obj.insert("required".into(), Value::Array(kept));
            }
        }
    }
    json!({"name": name, "description": if description.is_empty() { name.clone() } else { description }, "input_schema": schema})
}

/// `_tool_definition_report`: the whole floor counted once, and one row a tool, biggest first.
pub fn tool_report(schemas: &[Value], model: &str, provider: &str) -> (i64, Vec<Value>) {
    if schemas.is_empty() {
        return (0, Vec::new());
    }
    let total = count_tokens(&dumps(&Value::Array(schemas.to_vec())), model, provider);
    let mut items: Vec<Value> = schemas
        .iter()
        .map(|schema| {
            let name = s(&schema["name"]);
            json!({"label": name, "sublabel": tool_server(&name), "tokens": count_tokens(&dumps(schema), model, provider)})
        })
        .collect();
    items.sort_by_key(|item| std::cmp::Reverse(item["tokens"].as_i64().unwrap_or(0)));
    (total, items)
}

/// What the prompt is made of for the next call.
pub struct Prompt<'a> {
    /// `system_prompt_parts`, built with the skill the call sends.
    pub parts: &'a Map<String, Value>,
    pub omit: &'a BTreeSet<String>,
    /// The chat's title: the personality row is counted under it.
    pub title: &'a str,
    pub personality: &'a str,
    /// The chat's skills, and what of it the next call sends (empty when gated).
    pub skill_enabled: &'a str,
    pub skill_active: &'a str,
    pub skill_gated: bool,
    /// The tool floor's schemas (`tool_schema` of `select_tools`).
    pub tools: &'a [Value],
    /// `freeze_prompt_prefix`, and the chat's `prompt_cache_snapshot`.
    pub freeze: bool,
    pub snapshot: &'a Value,
    pub cache_mode: Option<&'a str>,
}

/// `compute_context_report`'s skill gate: skills ride along only when the draft or the
/// chat asked for Verse/device work, or the frozen prefix already holds them.
pub fn skill_gated(enabled: &str, mode: &str, draft: &str, messages: &[Value], snapshot: &Value, omit: &BTreeSet<String>) -> bool {
    !enabled.is_empty() && mode.to_lowercase() != "plan" && !omit.contains("skill") && !skill_intent_matched(draft, messages) && !snapshot_has_block(snapshot, "skill")
}

fn wrapped(header: &str, text: &str) -> String {
    if text.trim().is_empty() { text.to_string() } else { format!("{header}{text}\n") }
}

fn without_content(mut row: Value) -> Value {
    if let Some(entry) = row.as_object_mut() {
        entry.remove("content");
        for item in entry.get_mut("items").and_then(Value::as_array_mut).into_iter().flatten() {
            if let Some(item) = item.as_object_mut() {
                item.remove("content");
            }
        }
    }
    row
}

/// The breakdown rows in the meter's order (system, personality, mcp_tools, rules, skill,
/// summarized, conversation, draft), without their text. A row shows when it costs
/// something, is system / conversation / skill, or was dropped from the context.
pub fn breakdown(p: &Prompt, model: &str, provider: &str, history: &Conversation, draft_tokens: i64) -> Vec<Value> {
    let count = |text: &str| count_tokens(text, model, provider);
    let (parts, omit) = (p.parts, p.omit);
    let mut rows: Vec<(&str, i64, Vec<Value>)> = Vec::new();

    let mut system = (0, Vec::new());
    if !omit.contains("system") {
        let runtime = format!("{INTRO}\n{}", part(parts, "runtime"));
        system.0 = count(&runtime);
        system.1.push(json!({"label": "Runtime context", "tokens": system.0}));
        let memory = part(parts, "memory");
        if !memory.trim().is_empty() {
            let tokens = count(memory);
            system.0 += tokens;
            system.1.push(json!({"label": "Project memory", "tokens": tokens}));
        }
        let drift = if p.freeze { cache_drift(parts, omit, p.snapshot) } else { String::new() };
        if !drift.trim().is_empty() {
            let tokens = count(&format!("\n## Context updates (not in frozen system prompt)\n{drift}\n"));
            system.0 += tokens;
            system.1.push(json!({"label": "Cache drift (live vs frozen prefix)", "tokens": tokens}));
        }
    }
    rows.push(("system", system.0, system.1));

    let personality = if omit.contains("personality") { String::new() } else { super::prompt::personality_block(p.title, p.personality) };
    rows.push(("personality", if personality.trim().is_empty() { 0 } else { count(&personality) }, Vec::new()));

    let mcp = part(parts, "mcp");
    let index = part(parts, "tool_index").trim();
    let tools_off = mcp_tools_omitted(omit);
    let index_tokens = if omit.contains("tool_index") || index.is_empty() { 0 } else { count(index) };
    let mut mcp_tools = (0, Vec::new());
    if !tools_off {
        let mcp_tokens = count(&wrapped("\n## MCP server instructions\n", mcp));
        let (tool_tokens, tool_items) = tool_report(p.tools, model, provider);
        for mut sec in split_sections(mcp, model, provider, "Server instructions") {
            if let Some(sec) = sec.as_object_mut() {
                sec.insert("sublabel".into(), json!("Server instructions"));
            }
            mcp_tools.1.push(sec);
        }
        mcp_tools.1.extend(tool_items);
        if mcp_tools.1.is_empty() {
            if mcp_tokens > 0 {
                mcp_tools.1.push(json!({"label": "Server instructions", "tokens": mcp_tokens}));
            }
            if tool_tokens > 0 {
                mcp_tools.1.push(json!({"label": "Tool definitions (floor)", "tokens": tool_tokens}));
            }
        }
        mcp_tools.0 = tool_tokens + mcp_tokens;
    }
    if index_tokens > 0 {
        mcp_tools.1.push(json!({"label": "Tool index (names + blurbs; schemas via ducky_get_tools)", "tokens": index_tokens}));
    }
    rows.push(("mcp_tools", mcp_tools.0 + index_tokens, mcp_tools.1));

    let (rules, mut rule_items) = if omit.contains("rules") { (0, Vec::new()) } else { (count(part(parts, "rules")), split_sections(part(parts, "offline_rules"), model, provider, "Listener/offline rules")) };
    if !omit.contains("rules") {
        rule_items.extend(split_sections(part(parts, "static_rules"), model, provider, "Rules"));
    }
    rows.push(("rules", rules, rule_items));

    let skills = |text: &str| if omit.contains("skill") { 0 } else { count(&wrapped(SKILL_HEADER, text)) };
    let skill_items = if omit.contains("skill") { Vec::new() } else { split_sections(p.skill_enabled, model, provider, "Skill preamble") };
    rows.push(("skill", skills(p.skill_enabled), skill_items));
    let skill_active = skills(p.skill_active);

    rows.push(("summarized", history.summarized, history.summarized_items.clone()));
    rows.push(("conversation", history.conversation, history.conversation_items.clone()));
    rows.push(("draft", draft_tokens, Vec::new()));

    rows.into_iter()
        .filter_map(|(id, tokens, items)| {
            let dropped = breakdown_item_omitted(id, omit);
            if !(tokens > 0 || ["system", "conversation", "skill"].contains(&id) || dropped) {
                return None;
            }
            let extra = Extra {
                items: if dropped { Vec::new() } else { items },
                gated: (id == "skill" && !dropped && p.skill_gated).then_some(skill_active),
                cache_mode: if FROZEN_IDS.contains(&id) && !dropped { p.cache_mode.unwrap_or_default().to_string() } else { String::new() },
                ..Extra::default()
            };
            breakdown_item(id, if dropped { 0 } else { tokens }, extra).map(without_content)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clearing_frees_the_oldest_results_past_the_trigger() {
        assert!(plan_clears(&[10; 5], 5, 1, 0).is_empty(), "nothing past the kept five");
        assert_eq!(plan_clears(&[100, 100, 100, 1, 1, 1, 1, 1], 5, 150, 50), vec![0, 1, 2]);
        assert!(plan_clears(&[100, 1, 1, 1, 1, 1], 5, 150, 50).is_empty(), "under the trigger");
        assert_eq!(plan_clears(&[60, 60, 1, 1, 1, 1, 1], 5, 120, 0), vec![0, 1]);
        assert_eq!(thresholds(21299), (10649, 5324));
    }

    #[test]
    fn the_summary_head_names_the_chat() {
        let head = memory_head("  older  ", "c1");
        assert_eq!(head["content"], format!("{MEMORY_PREFIX}\nFull history: ducky_read_chat('c1') — search it if a detail is missing here.\n\nolder"));
        let rows: Vec<Value> = (0..4).map(|n| json!({"role": "user", "content": format!("m{n}")})).collect();
        assert_eq!(compacted(&rows, "sum", 2, "").len(), 3);
        assert_eq!(compacted(&rows, "", 2, "").len(), 4);
    }

    #[test]
    fn old_big_results_are_stubbed_and_counted_smaller() {
        let big = "y".repeat(4000);
        let block = |n: usize| json!({"type": "tool_call", "name": "workspace_read_file", "status": "success", "result": {"data": format!("{n}{big}")}});
        let rows: Vec<Value> = (0..8).map(|n| json!({"role": "assistant", "content": "", "blocks": [block(n)]})).collect();
        let history = History { messages: &rows, summary: "", through: 0, summary_tokens: 0, conv_id: "c1" };
        let kept = conversation_report(&history, "", "", Fmt::Json, None);
        assert_eq!(kept, conversation_report(&history, "", "", Fmt::Json, Some(1_000_000)));
        let cleared = conversation_report(&history, "", "", Fmt::Json, Some(2000));
        assert_eq!(kept.conversation_items.len(), 8);
        assert!(cleared.conversation < kept.conversation, "{cleared:?}");
        let out = stale_clear(rows.clone(), Fmt::Json, "c1", 2000);
        let stub = out[0]["blocks"][0]["llm_content"].as_str().unwrap_or_default();
        assert!(stub.contains(CLEARED_MARKER) && stub.contains("ducky_read_chat('c1')"), "{stub}");
        let (parts, omit) = (Map::new(), BTreeSet::new());
        let prompt = Prompt { parts: &parts, omit: &omit, title: "", personality: "", skill_enabled: "", skill_active: "", skill_gated: false, tools: &[], freeze: false, snapshot: &Value::Null, cache_mode: None };
        let ids: Vec<Value> = breakdown(&prompt, "", "", &cleared, 0).iter().map(|r| r["id"].clone()).collect();
        assert_eq!(ids, ["system", "skill", "conversation"]);
    }

    fn prompt_parts() -> Map<String, Value> {
        let input = super::super::prompt::PromptInputs { listener_port: 4200, project_root: "C:/p".into(), skill_text: "## Verse\nwire it".into(), ..Default::default() };
        super::super::prompt::system_prompt_parts(&input, super::super::prompt::Platform::Windows)
    }

    #[test]
    fn prompt_rows_come_in_the_meters_order() {
        let parts = prompt_parts();
        let omit = BTreeSet::new();
        let tools = [tool_schema(&json!({"name": "ducky_ping", "description": "  Ping.\n    Twice. ", "inputSchema": {"type": "object", "title": "x", "properties": {"pretty": {"type": "boolean"}, "n": {"anyOf": [{"type": "integer"}, {"type": "null"}], "default": null, "description": "N"}}, "required": ["pretty"]}}))];
        assert_eq!(tools[0], json!({"name": "ducky_ping", "description": "Ping.\nTwice.", "input_schema": {"type": "object", "properties": {"n": {"type": "integer", "description": "N"}}}}));
        let prompt = Prompt { parts: &parts, omit: &omit, title: "Bob", personality: "Kind.", skill_enabled: "## Verse\nwire it", skill_active: "", skill_gated: true, tools: &tools, freeze: true, snapshot: &Value::Null, cache_mode: Some("cached") };
        let rows = breakdown(&prompt, "", "", &Conversation::default(), 3);
        let ids: Vec<&str> = rows.iter().map(|r| r["id"].as_str().unwrap_or_default()).collect();
        assert_eq!(ids, ["system", "personality", "mcp_tools", "rules", "skill", "conversation", "draft"]);
        assert_eq!((rows[4]["gated"].clone(), rows[4]["active_tokens"].clone(), rows[4]["cache_mode"].clone()), (json!(true), json!(0), json!("cached")));
        assert!(rows[0].get("cache_mode").is_none() && rows.iter().all(|r| r.get("content").is_none()));
        let tool_row = rows[2]["items"].as_array().cloned().unwrap_or_default();
        assert!(tool_row.iter().any(|i| i["label"] == "ducky_ping" && i["sublabel"] == "ducky"));
        assert_eq!(rows[2]["tokens"], json!(count_tokens(&dumps(&json!(tools)), "", "") + count_tokens(&format!("\n## MCP server instructions\n{}\n", part(&parts, "mcp")), "", "")));
        let dropped: BTreeSet<String> = ["mcp_tools", "tool_index", "rules"].map(String::from).into();
        let prompt = Prompt { omit: &dropped, ..prompt };
        let rows = breakdown(&prompt, "", "", &Conversation::default(), 0);
        assert_eq!((rows[2]["id"].clone(), rows[2]["tokens"].clone(), rows[2].get("items").is_none()), (json!("mcp_tools"), json!(0), true));
    }

    #[test]
    fn skills_wait_for_verse_work_and_drift_shows_what_changed() {
        let asked = [json!({"role": "user", "content": "Please compile it"})];
        assert!(skill_intent_matched("", &asked) && skill_intent_matched("edit x.verse", &[]) && !skill_intent_matched("hello there", &[]));
        let omit = BTreeSet::new();
        assert!(skill_gated("skills", "agent", "hi", &[], &Value::Null, &omit));
        assert!(!skill_gated("skills", "plan", "hi", &[], &Value::Null, &omit));
        assert!(!skill_gated("skills", "agent", "hi", &[], &json!({"blocks": {"skill": "x"}}), &omit));
        let parts = prompt_parts();
        let mut frozen = live_blocks(&parts, &omit);
        assert_eq!(cache_drift(&parts, &omit, &json!({"version": 2, "blocks": frozen})), "");
        frozen.insert("rules".into(), json!("## Rules\nold"));
        let drift = cache_drift(&parts, &omit, &json!({"version": 2, "blocks": frozen}));
        assert!(drift.starts_with("- rules changed since this chat's frozen prefix was captured.\n\n### Updated rules\n## Rules\n"), "{drift}");
        assert_eq!(cache_drift(&parts, &omit, &json!({"version": 1, "blocks": frozen})), "", "an old snapshot is re-frozen");
    }
}
