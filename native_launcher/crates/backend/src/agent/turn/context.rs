//! The context meter's parts (`frontend/ui_web/context_tokens.py`): what a message counts,
//! the breakdown rows and their labels and colors.
//!
//! Tokens are counted with `tiktoken-rs`, the same BPE ranks as Python's `tiktoken`.

use std::collections::BTreeSet;
use std::sync::LazyLock;

use serde_json::{json, Map, Value};
use tiktoken_rs::tokenizer::{self, Tokenizer};
use tiktoken_rs::CoreBPE;

use super::format::{self, Fmt};
use crate::store::pyjson::{dumps, pystr, truthy};

/// A flat estimate per image attachment (about a 1092×1092 picture).
pub const IMAGE_TOKEN_ESTIMATE: i64 = 1600;

/// `(id, label, color)` of each breakdown row.
const ROWS: [(&str, &str, &str); 13] = [
    ("system", "System prompt", "#9ca3af"),
    ("personality", "Ducky personality", "#e879f9"),
    ("mcp_tools", "MCP Tools", "#a78bfa"),
    ("tools", "MCP Tools", "#a78bfa"),
    ("mcp", "MCP Tools", "#a78bfa"),
    ("tool_index", "Tool index (lazy)", "#c4b5fd"),
    ("rules", "Rules", "#4ade80"),
    ("skill", "Skills", "#facc15"),
    ("subagents", "Subagent definitions", "#60a5fa"),
    ("agent_internals", "Agent internals (est.)", "#64748b"),
    ("summarized", "Summarized conversation", "#f87171"),
    ("conversation", "Conversation", "#fb923c"),
    ("draft", "Draft", "#38bdf8"),
];

static CL100K: LazyLock<Option<CoreBPE>> = LazyLock::new(|| tiktoken_rs::cl100k_base().ok());
static O200K: LazyLock<Option<CoreBPE>> = LazyLock::new(|| tiktoken_rs::o200k_base().ok());
static P50K: LazyLock<Option<CoreBPE>> = LazyLock::new(|| tiktoken_rs::p50k_base().ok());
static R50K: LazyLock<Option<CoreBPE>> = LazyLock::new(|| tiktoken_rs::r50k_base().ok());

/// `_encoding_for_model`: the model's own encoding for OpenAI models, else `cl100k_base`.
fn encoding_for(model: &str, provider: &str) -> Option<&'static CoreBPE> {
    let (m, p) = (model.to_lowercase(), provider.to_lowercase());
    let openai = p == "openai" || m.contains("gpt") || m.starts_with("o1") || m.starts_with("o3");
    // ponytail: the o200k models Python's tiktoken 0.13 knows and tiktoken-rs 0.7 doesn't;
    // drop once tiktoken-rs lists them.
    let newer = ["gpt-5-", "gpt-4.5-", "gpt-oss-"].iter().any(|p| model.starts_with(p)) || matches!(model, "gpt-5" | "o4-mini");
    let known = if newer { Some(Tokenizer::O200kBase) } else { tokenizer::get_tokenizer(model) };
    let encoding = match openai.then_some(known).flatten() {
        Some(Tokenizer::O200kBase) => &O200K,
        Some(Tokenizer::P50kBase | Tokenizer::P50kEdit) => &P50K,
        Some(Tokenizer::R50kBase | Tokenizer::Gpt2) => &R50K,
        _ => &CL100K,
    };
    encoding.as_ref().or(CL100K.as_ref())
}

/// `count_tokens`: tiktoken's count, or `len / 3.2` when no encoding loads.
///
/// ponytail: special-token text (`<|endoftext|>`) is counted as plain text; Python's
/// `encode` raises on it, so the meter there fails where this counts.
pub fn count_tokens(text: &str, model: &str, provider: &str) -> i64 {
    if text.is_empty() {
        return 0;
    }
    match encoding_for(model, provider) {
        Some(bpe) => bpe.encode_ordinary(text).len() as i64,
        None => format::rough_tokens(text),
    }
}

/// Python's `str.splitlines()`: every line break it knows, none kept.
pub fn splitlines(text: &str) -> Vec<&str> {
    let mut lines = Vec::new();
    let mut start = 0;
    let mut chars = text.char_indices().peekable();
    while let Some((at, c)) = chars.next() {
        if matches!(c, '\n' | '\r' | '\x0b' | '\x0c' | '\x1c' | '\x1d' | '\x1e' | '\u{85}' | '\u{2028}' | '\u{2029}') {
            lines.push(&text[start..at]);
            start = at + c.len_utf8();
            if c == '\r' && chars.peek().is_some_and(|(_, n)| *n == '\n') {
                chars.next();
                start += 1;
            }
        }
    }
    if start < text.len() {
        lines.push(&text[start..]);
    }
    lines
}

/// `_message_text`: the content, then each block as the model reads it.
pub fn message_text(message: &Value, fmt: Fmt) -> String {
    let mut parts = Vec::new();
    if let Some(content) = message.get("content").filter(|c| truthy(c)) {
        parts.push(pystr(content));
    }
    for block in message.get("blocks").and_then(Value::as_array).into_iter().flatten().filter(|b| b.is_object()) {
        parts.push(if block["type"] == "tool_call" { format::tool_block(block, fmt) } else { dumps(block) });
    }
    parts.join("\n")
}

/// `_message_image_tokens`.
pub fn message_image_tokens(message: &Value) -> i64 {
    let images = message.get("attachments").and_then(Value::as_array).into_iter().flatten();
    images.filter(|a| a.get("kind").filter(|k| truthy(k)).is_some_and(|k| pystr(k).trim().to_lowercase() == "image")).count() as i64 * IMAGE_TOKEN_ESTIMATE
}

/// `_mode_suffix`: what Ask and Plan add to the system prompt.
pub fn mode_suffix(mode: &str) -> &'static str {
    match mode.to_lowercase().as_str() {
        "ask" => "\n\n[Mode: Ask] Answer in plain language only. Do not call tools or propose tool use.",
        "plan" => "\n\n[Mode: Plan] Discovery and planning only. Prefer read-only inspection tools. Do not modify the level, devices, or project files until the user confirms.",
        _ => "",
    }
}

/// `_last_user_message`.
pub fn last_user_message(messages: &[Value]) -> String {
    messages.iter().rev().filter(|m| m["role"] == "user").find_map(|m| m["content"].as_str().filter(|c| !c.trim().is_empty())).unwrap_or_default().to_string()
}

/// `_tool_server`: the server a tool is grouped under.
pub fn tool_server(name: &str) -> &str {
    if let Some(rest) = name.strip_prefix("mcp__") {
        if let Some((server, _)) = rest.split_once("__").filter(|(s, _)| !s.is_empty()) {
            return server;
        }
    }
    name.split_once('_').map_or("core", |(head, _)| head)
}

/// `_split_sections`: a markdown block as one row per `## heading`.
pub fn split_sections(text: &str, model: &str, provider: &str, preamble_label: &str) -> Vec<Value> {
    if text.trim().is_empty() {
        return Vec::new();
    }
    let mut sections: Vec<(String, Vec<&str>)> = Vec::new();
    let mut label = preamble_label.to_string();
    let mut buf: Vec<&str> = Vec::new();
    for line in splitlines(text) {
        if let Some(heading) = line.strip_prefix("## ") {
            if !buf.is_empty() {
                sections.push((label, std::mem::take(&mut buf)));
            }
            let heading = heading.trim();
            label = if heading.is_empty() { preamble_label.to_string() } else { heading.to_string() };
        }
        buf.push(line);
    }
    if !buf.is_empty() {
        sections.push((label, buf));
    }
    sections
        .into_iter()
        .filter_map(|(label, lines)| {
            let text = lines.join("\n");
            let tokens = count_tokens(&text, model, provider);
            (tokens > 0).then(|| json!({"label": label, "tokens": tokens, "content": text}))
        })
        .collect()
}

/// Python's `str.split()` words.
fn words(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| c.is_whitespace() || ('\x1c'..='\x1f').contains(&c)).filter(|w| !w.is_empty())
}

/// `_message_item`: one conversation row, `role #n` and the start of what it says.
pub fn message_item(message: &Value, index: usize, tokens: i64) -> Value {
    let role = message.get("role").filter(|r| truthy(r)).map(pystr).unwrap_or_else(|| "message".into());
    let role = if role.trim().is_empty() { "message".to_string() } else { role.trim().to_string() };
    let mut text = message["content"].as_str().map(|c| words(c).collect::<Vec<_>>().join(" ")).unwrap_or_default();
    if text.is_empty() {
        let call = message.get("blocks").and_then(Value::as_array).into_iter().flatten().find(|b| b.is_object() && b["type"] == "tool_call");
        if let Some(block) = call {
            text = format!("→ {}", block.get("name").filter(|n| truthy(n)).map(pystr).unwrap_or_else(|| "tool call".into()));
        }
    }
    let mut preview: String = text.chars().take(80).collect();
    if text.chars().count() > 80 {
        preview.push('…');
    }
    json!({"label": format!("{role} #{index}"), "sublabel": preview, "tokens": tokens})
}

/// One breakdown row's optional parts.
#[derive(Default)]
pub struct Extra {
    pub items: Vec<Value>,
    pub content: String,
    /// Shown, but only `active_tokens` of it is sent (a lazy tool index).
    pub gated: Option<i64>,
    pub cache_mode: String,
}

/// `_breakdown_item`. None for an id the meter does not know.
pub fn breakdown_item(id: &str, tokens: i64, extra: Extra) -> Option<Value> {
    let (_, label, color) = ROWS.iter().find(|(row, ..)| *row == id)?;
    let mut entry = Map::new();
    entry.insert("id".into(), json!(id));
    entry.insert("label".into(), json!(label));
    entry.insert("tokens".into(), json!(tokens.max(0)));
    entry.insert("color".into(), json!(color));
    if !extra.items.is_empty() {
        entry.insert("items".into(), Value::Array(extra.items));
    }
    if !extra.cache_mode.is_empty() {
        entry.insert("cache_mode".into(), json!(extra.cache_mode));
    }
    if !extra.content.trim().is_empty() {
        entry.insert("content".into(), json!(extra.content));
    }
    if let Some(active) = extra.gated {
        entry.insert("gated".into(), json!(true));
        entry.insert("active_tokens".into(), json!(active.max(0)));
    }
    Some(Value::Object(entry))
}

/// `_breakdown_used_tokens`: what a row costs the model.
pub fn breakdown_used_tokens(item: &Value) -> i64 {
    let key = if item.get("gated").is_some_and(truthy) { "active_tokens" } else { "tokens" };
    item[key].as_i64().unwrap_or(0)
}

const CONTEXT_OMIT_IDS: &[&str] = &["system", "personality", "tools", "rules", "skill", "mcp", "tool_index"];

pub fn mcp_tools_omitted(omit: &BTreeSet<String>) -> bool {
    ["mcp_tools", "tools", "mcp"].iter().any(|id| omit.contains(*id))
}

/// The chat's stored `context_omit`, normalized: tools/mcp fold into `mcp_tools`,
/// and dropping the tools also drops the tool index.
pub fn context_omit_set(stored: &Value) -> BTreeSet<String> {
    let stored: BTreeSet<String> = stored
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|x| CONTEXT_OMIT_IDS.contains(x) || *x == "mcp_tools")
        .map(str::to_string)
        .collect();
    let mut omit: BTreeSet<String> = stored.iter().filter(|x| *x != "tools" && *x != "mcp").cloned().collect();
    if mcp_tools_omitted(&stored) {
        omit.extend(["mcp_tools".to_string(), "tool_index".to_string()]);
    }
    if stored.contains("tool_index") {
        omit.insert("tool_index".into());
    }
    omit
}

pub fn breakdown_item_omitted(id: &str, omit: &BTreeSet<String>) -> bool {
    if id == "mcp_tools" { mcp_tools_omitted(omit) } else { omit.contains(id) }
}

/// How the frozen prefix is cached: `registered` is the gateway's `cache_mode`,
/// `markers_on` whether that gateway's promptCaching marker pref is on.
pub fn cache_mode(freeze_prompt_prefix: bool, registered: &str, markers_on: bool) -> Option<&'static str> {
    if !freeze_prompt_prefix {
        return None;
    }
    match registered.trim().to_lowercase().as_str() {
        "local" => Some("local"),
        "implicit" => Some("implicit"),
        "cached" if markers_on => Some("cached"),
        _ => None,
    }
}

/// Messages the meter keeps after a trim (`memory_keep_last_messages`, 1..=100, default 20).
pub fn keep_last_messages(setting: &Value) -> i64 {
    if !truthy(setting) {
        return 20;
    }
    let n = match setting {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f.trunc() as i64)),
        Value::String(s) => s.trim().parse().ok(),
        Value::Bool(b) => Some(i64::from(*b)),
        _ => None,
    };
    n.map_or(20, |n| n.clamp(1, 100))
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sections_and_lines_split_like_python() {
        assert_eq!(splitlines("a\r\nb\rc\n\nd\n"), ["a", "b", "c", "", "d"]);
        let rows = split_sections("intro\n## One\nx\n##Two\n## \ny", "", "", "Preamble");
        let labels: Vec<_> = rows.iter().map(|r| r["label"].clone()).collect();
        assert_eq!(labels, [json!("Preamble"), json!("One"), json!("Preamble")]);
        assert_eq!(rows[1]["content"], "## One\nx\n##Two");
    }

    #[test]
    fn rows_and_messages() {
        let call = json!({"role": "assistant", "content": "", "blocks": [{"type": "text"}, {"type": "tool_call", "name": "ping"}]});
        assert_eq!(message_item(&call, 3, 9), json!({"label": "assistant #3", "sublabel": "→ ping", "tokens": 9}));
        let long = json!({"role": "user", "content": format!("  a\n\tb {}", "x".repeat(90))});
        assert!(message_item(&long, 0, 1)["sublabel"].as_str().unwrap().starts_with("a b x") );
        assert_eq!(message_image_tokens(&json!({"attachments": [{"kind": " Image "}, {"kind": "file"}, 3]})), IMAGE_TOKEN_ESTIMATE);
        let gated = breakdown_item("tool_index", 500, Extra { gated: Some(40), ..Default::default() }).unwrap();
        assert_eq!(breakdown_used_tokens(&gated), 40);
        assert_eq!(gated["label"], "Tool index (lazy)");
        assert!(breakdown_item("nope", 1, Extra::default()).is_none());
        assert_eq!((tool_server("mcp__uefn__ping"), tool_server("workspace_read"), tool_server("ping")), ("uefn", "workspace", "core"));
        assert_eq!(last_user_message(&[json!({"role": "user", "content": "hi"}), json!({"role": "user", "content": " "})]), "hi");
    }

    #[test]
    fn newer_openai_models_count_with_o200k_like_tiktoken() {
        let o200k = |m: &str, p: &str| std::ptr::eq(encoding_for(m, p).unwrap(), O200K.as_ref().unwrap());
        assert!(o200k("gpt-5", "") && o200k("gpt-5-mini", "") && o200k("o4-mini", "openai") && o200k("gpt-4o", ""));
        // Like Python: with no provider, only gpt*/o1*/o3* count as OpenAI.
        assert!(!o200k("o4-mini", "") && !o200k("gpt-4", "") && !o200k("claude-x", ""));
    }
}
