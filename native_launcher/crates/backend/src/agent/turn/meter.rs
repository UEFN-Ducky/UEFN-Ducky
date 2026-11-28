//! The context meter's conversation rows (`frontend/ui_web/context_tokens.py`
//! `_conversation_report`, `_apply_stale_clear_for_meter`; `backend/agent/context_trim.py`;
//! `context_memory.build_compacted_messages`): what the next call sends of the history,
//! with the same stale tool results stubbed that the runner stubs.
//!
//! ponytail: a cleared stub is written in `UEFN_DUCKY_TOOL_FORMAT` (else TOON), as Python's
//! meter process does with no run's format override set.

use serde_json::{json, Value};

use super::context::{breakdown_item, count_tokens, message_image_tokens, message_item, message_text, Extra};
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

/// `_conversation_report(apply_stale_clear=True)`; `high_water` is `token_high_water` for
/// the turn's model.
pub fn conversation_report(history: &History, model: &str, provider: &str, fmt: Fmt, high_water: i64) -> Conversation {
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
    for (i, message) in stale_clear(tail, fmt, history.conv_id, high_water).iter().enumerate() {
        let tokens = count_tokens(&message_text(message, fmt), model, provider) + message_image_tokens(message);
        out.conversation += tokens;
        if tokens > 0 {
            out.conversation_items.push(message_item(message, i + 1, tokens));
        }
    }
    out
}

/// The breakdown's history rows, in the meter's order: summarized (when it costs
/// something), conversation (always), draft (when there is one).
pub fn conversation_rows(report: &Conversation, draft_tokens: i64) -> Vec<Value> {
    let rows = [
        ("summarized", report.summarized, report.summarized_items.clone()),
        ("conversation", report.conversation, report.conversation_items.clone()),
        ("draft", draft_tokens, Vec::new()),
    ];
    rows.into_iter()
        .filter(|(id, tokens, _)| *tokens > 0 || *id == "conversation")
        .filter_map(|(id, tokens, items)| breakdown_item(id, tokens, Extra { items, ..Extra::default() }))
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
        let kept = conversation_report(&history, "", "", Fmt::Json, 1_000_000);
        let cleared = conversation_report(&history, "", "", Fmt::Json, 2000);
        assert_eq!(kept.conversation_items.len(), 8);
        assert!(cleared.conversation < kept.conversation, "{cleared:?}");
        let out = stale_clear(rows.clone(), Fmt::Json, "c1", 2000);
        let stub = out[0]["blocks"][0]["llm_content"].as_str().unwrap_or_default();
        assert!(stub.contains(CLEARED_MARKER) && stub.contains("ducky_read_chat('c1')"), "{stub}");
        assert!(out[7]["blocks"][0].get("llm_content").is_none(), "the newest five stay");
        let rows = conversation_rows(&cleared, 0);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["id"], "conversation");
    }
}
