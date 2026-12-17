//! A saved chat replayed as the messages a provider is sent (`AgentRunner._history_to_provider`).

use serde::Serialize;
use serde_json::{Map, Value};

use super::format::{self, Fmt};
use crate::store::pyjson::{pystr, truthy};

/// One call the model asked for (`providers.base.ToolCallRequest`).
#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: Value,
}

/// One message to the provider (`providers.base.ProviderMessage`), with its fields in the
/// order `dataclasses.asdict` gives them.
#[derive(Clone, Debug, Default, Serialize, PartialEq)]
pub struct ProviderMessage {
    pub role: String,
    pub content: String,
    pub tool_call_id: String,
    pub tool_calls: Vec<ToolCall>,
    pub attachments: Vec<Value>,
    pub thinking: String,
    pub thinking_blocks: Vec<Value>,
}

impl ProviderMessage {
    pub fn new(role: &str, content: impl Into<String>) -> ProviderMessage {
        ProviderMessage { role: role.into(), content: content.into(), ..Default::default() }
    }

    pub fn tool(id: &str, content: impl Into<String>) -> ProviderMessage {
        ProviderMessage { tool_call_id: id.into(), ..ProviderMessage::new("tool", content) }
    }
}

/// What the model reads for a tool already in the system prompt.
fn stub(name: &str) -> String {
    format!("{{\"ok\":true,\"tool\":\"{name}\",\"data\":\"(content already present in the system prompt — see the operator skill section)\"}}")
}

/// `str(value or "")`.
fn text_of(value: Option<&Value>) -> String {
    value.filter(|v| truthy(v)).map(pystr).unwrap_or_default()
}

/// One saved turn as assistant → tool results → assistant.
fn assistant_turn(message: &Map<String, Value>, stub_tools: &[&str], fmt: Fmt) -> Vec<ProviderMessage> {
    let blocks: Vec<&Map<String, Value>> =
        message.get("blocks").and_then(Value::as_array).map(|blocks| blocks.iter().filter_map(Value::as_object).collect()).unwrap_or_default();
    let final_text = message.get("content").filter(|v| truthy(v)).or_else(|| message.get("text")).filter(|v| truthy(v)).map(pystr).unwrap_or_default();
    let mut turn = Replay { out: Vec::new(), text_parts: Vec::new(), batch: Vec::new(), thinking: String::new(), stub_tools, fmt };
    for &block in &blocks {
        let text = text_of(block.get("text"));
        match text_of(block.get("type")).as_str() {
            "thinking" if !text.trim().is_empty() => turn.thinking = text,
            "text" if !text.trim().is_empty() => {
                turn.flush();
                turn.text_parts.push(text.trim().to_string());
            }
            "tool_call" => turn.batch.push(block),
            _ => {}
        }
    }
    turn.flush();
    let Replay { mut out, text_parts, thinking, .. } = turn;

    let own_thinking = text_of(message.get("thinking"));
    let thinking = if own_thinking.is_empty() { thinking } else { own_thinking };
    if !final_text.trim().is_empty() {
        out.push(ProviderMessage { thinking, ..ProviderMessage::new("assistant", final_text) });
    } else if out.is_empty() {
        out.push(ProviderMessage { thinking, ..ProviderMessage::new("assistant", text_parts.join("\n")) });
    }
    out
}

struct Replay<'a> {
    out: Vec<ProviderMessage>,
    text_parts: Vec<String>,
    batch: Vec<&'a Map<String, Value>>,
    thinking: String,
    stub_tools: &'a [&'a str],
    fmt: Fmt,
}

impl Replay<'_> {
    /// The calls gathered so far as one assistant message and their results.
    fn flush(&mut self) {
        if self.batch.is_empty() {
            return;
        }
        let mut calls: Vec<ToolCall> = Vec::new();
        let mut kept = Vec::new();
        for block in std::mem::take(&mut self.batch) {
            let name = text_of(block.get("name"));
            if name.is_empty() {
                continue;
            }
            let id = text_of(block.get("id")).trim().to_string();
            let id = if id.is_empty() { crate::api::uuid4() } else { id };
            if calls.iter().any(|call: &ToolCall| call.id == id) {
                continue;
            }
            let arguments = match block.get("arguments") {
                Some(Value::Object(args)) => Value::Object(args.clone()),
                _ => Value::Object(Map::new()),
            };
            calls.push(ToolCall { id, name, arguments });
            kept.push(block);
        }
        if calls.is_empty() {
            return;
        }
        let results: Vec<ProviderMessage> = calls
            .iter()
            .zip(&kept)
            .map(|(call, block)| {
                let content = if self.stub_tools.contains(&call.name.as_str()) { stub(&call.name) } else { format::tool_block(&Value::Object((*block).clone()), self.fmt) };
                ProviderMessage::tool(&call.id, content)
            })
            .collect();
        let text = self.text_parts.join("\n");
        self.out.push(ProviderMessage { tool_calls: calls, thinking: std::mem::take(&mut self.thinking), ..ProviderMessage::new("assistant", text) });
        self.out.extend(results);
        self.text_parts.clear();
    }
}

/// `_history_to_provider(messages, stub_tools=...)`.
/// ponytail: a user message's attachments stay with Python's `media_attachments` until the
/// video and attachment port; here they are passed as saved.
pub fn to_provider(messages: &[Value], stub_tools: &[&str], fmt: Fmt) -> Vec<ProviderMessage> {
    let mut out = Vec::new();
    for message in messages.iter().filter_map(Value::as_object) {
        match message.get("role").and_then(Value::as_str).unwrap_or("user") {
            "assistant" => out.extend(assistant_turn(message, stub_tools, fmt)),
            "tool" => {
                let content = message.get("content").map(pystr).unwrap_or_default();
                let id = message.get("tool_call_id").map(pystr).unwrap_or_default();
                out.push(ProviderMessage::tool(&id, content));
            }
            "user" => {
                let content = message.get("content").filter(|v| truthy(v)).or_else(|| message.get("text")).filter(|v| truthy(v)).map(pystr).unwrap_or_default();
                let attachments = message.get("attachments").and_then(Value::as_array).cloned().unwrap_or_default();
                out.push(ProviderMessage { attachments, ..ProviderMessage::new("user", content) });
            }
            // Error rows and notices are Ducky's own: never replayed as the person's words.
            _ => {}
        }
    }
    out
}

/// `clear_last_interrupt`: drop a stopped turn's footer before it resumes. An empty
/// interrupted row (or a standalone error row) goes; otherwise its text stays. True = changed.
pub fn clear_last_interrupt(messages: &mut Vec<Value>) -> bool {
    let Some(last) = messages.last_mut().and_then(Value::as_object_mut) else { return false };
    let error_row = last.get("role").is_some_and(|r| r == "error");
    if !(last.get("incomplete").is_some_and(truthy) || error_row) {
        return false;
    }
    let said = |key: &str| last.get(key).filter(|v| truthy(v)).map(pystr).unwrap_or_default();
    let content = if last.get("content").is_some_and(truthy) { said("content") } else { said("text") };
    let empty = content.trim().is_empty() && said("thinking").trim().is_empty() && !last.get("blocks").is_some_and(truthy);
    if empty || error_row {
        messages.pop();
    } else {
        last.remove("incomplete");
        last.remove("error");
    }
    true
}

/// `last_user_payload`: the newest user row's `(text, content, attachments)`.
pub fn last_user_payload(messages: &[Value]) -> Option<(String, Value, Vec<Value>)> {
    let m = messages.iter().rev().find(|m| m.is_object() && m["role"] == "user")?;
    let text = m.get("text").filter(|v| truthy(v)).map(pystr).unwrap_or_default();
    let content = match m.get("content") {
        None | Some(Value::Null) => Value::String(text.clone()),
        Some(Value::String(s)) if s.is_empty() => Value::String(text.clone()),
        Some(c) => c.clone(),
    };
    let atts = m["attachments"].as_array().cloned().unwrap_or_default();
    Some((text, content, atts))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn error_rows_are_not_sent_as_the_persons_words() {
        let history = vec![json!({"role": "user", "content": "hi"}), json!({"role": "error", "content": "BOOM 529"}), json!({"content": "no role is the person"})];
        let sent = to_provider(&history, &[], Fmt::Json);
        assert_eq!(sent.len(), 2);
        assert!(sent.iter().all(|m| m.role == "user" && !m.content.contains("BOOM")));
    }

    #[test]
    fn a_saved_turn_replays_as_calls_then_the_reply() {
        let history = vec![
            json!({"role": "user", "content": "hi"}),
            json!({"role": "assistant", "content": "done", "blocks": [
                {"type": "thinking", "text": "plan"},
                {"type": "text", "text": " looking "},
                {"type": "tool_call", "id": "t1", "name": "ping", "arguments": {"a": 1}, "status": "success", "llm_content": "ok: true"},
                {"type": "tool_call", "id": "t1", "name": "ping"},
                {"type": "tool_call", "id": "t2", "name": "uefn_skill", "status": "success"},
            ]}),
        ];
        let out = to_provider(&history, &["uefn_skill"], Fmt::Json);
        assert_eq!(out.len(), 5);
        assert_eq!((out[1].content.as_str(), out[1].thinking.as_str(), out[1].tool_calls.len()), ("looking", "plan", 2));
        assert_eq!((out[2].tool_call_id.as_str(), out[2].content.as_str()), ("t1", "ok: true"));
        assert!(out[3].content.contains("already present in the system prompt"));
        assert_eq!((out[4].content.as_str(), out[4].thinking.as_str()), ("done", ""));
    }
}
