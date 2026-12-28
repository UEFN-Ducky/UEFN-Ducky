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

/// A message the person sent into a turn, as the turn's saved block: `after` is the call whose
/// result took it in (a coding agent's: `cli::runner::checkpoint`).
pub fn person_block(text: &str, after: &str) -> Value {
    serde_json::json!({"type": "user", "text": text, "after": after})
}

/// Whether the tool result a model reads still ends with the person's `words`. They are added at
/// its end (`gates::with_steer`), which is what a result too long for the model loses.
pub fn carries(result: &str, words: &str) -> bool {
    let end = |text: &str| text.trim_end_matches(['"', '}']).to_string();
    let quoted = serde_json::to_string(words).unwrap_or_default();
    let quoted = quoted.strip_prefix('"').and_then(|text| text.strip_suffix('"')).unwrap_or_default();
    let result = end(result);
    [end(words), end(quoted)].iter().any(|words| !words.is_empty() && result.ends_with(words.as_str()))
}

/// One saved turn as assistant → tool results → assistant.
fn assistant_turn(message: &Map<String, Value>, stub_tools: &[&str], fmt: Fmt) -> Vec<ProviderMessage> {
    let blocks: Vec<&Map<String, Value>> =
        message.get("blocks").and_then(Value::as_array).map(|blocks| blocks.iter().filter_map(Value::as_object).collect()).unwrap_or_default();
    let final_text = message.get("content").filter(|v| truthy(v)).or_else(|| message.get("text")).filter(|v| truthy(v)).map(pystr).unwrap_or_default();
    let mut turn = Replay { out: Vec::new(), text_parts: Vec::new(), batch: Vec::new(), said: Vec::new(), thinking: String::new(), stub_tools, fmt };
    for &block in &blocks {
        let text = text_of(block.get("text"));
        let kind = text_of(block.get("type"));
        if kind != "user" {
            turn.person();
        }
        match kind.as_str() {
            "user" if !text.trim().is_empty() => turn.said.push(text),
            "thinking" if !text.trim().is_empty() => turn.thinking = text,
            "text" if !text.trim().is_empty() => {
                turn.flush();
                turn.text_parts.push(text.trim().to_string());
            }
            "tool_call" => turn.batch.push(block),
            _ => {}
        }
    }
    turn.person();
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
    /// The person's messages the last call took in.
    said: Vec<String>,
    thinking: String,
    stub_tools: &'a [&'a str],
    fmt: Fmt,
}

impl Replay<'_> {
    /// What the model reads of a call's result.
    fn result(&self, name: &str, block: &Map<String, Value>) -> String {
        if self.stub_tools.contains(&name) { stub(name) } else { format::tool_block(&Value::Object(block.clone()), self.fmt) }
    }

    /// The person's messages gathered so far: their own user message, unless the result of the
    /// call that took them in still says them.
    fn person(&mut self) {
        if self.said.is_empty() {
            return;
        }
        let words = std::mem::take(&mut self.said).join("\n\n");
        if self.batch.last().is_some_and(|block| carries(&self.result(&text_of(block.get("name")), block), &words)) {
            return;
        }
        self.flush();
        if !self.text_parts.is_empty() {
            let text = std::mem::take(&mut self.text_parts).join("\n");
            self.out.push(ProviderMessage { thinking: std::mem::take(&mut self.thinking), ..ProviderMessage::new("assistant", text) });
        }
        self.out.push(ProviderMessage::new("user", words));
    }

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
            .map(|(call, block)| ProviderMessage::tool(&call.id, self.result(&call.name, block)))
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
    fn a_message_sent_into_a_turn_is_replayed_once_and_as_the_persons() {
        let words = "use \"blue\"\nand C:\\art";
        let turn = |result: &str, fmt: Fmt| {
            let sent = format::tool_result("ping", &json!({"ok": true, "tool": "ping", "data": result}).to_string(), fmt);
            json!({"role": "assistant", "content": "Blue it is.", "blocks": [
                {"type": "tool_call", "id": "t1", "name": "ping", "status": "success", "llm_content": sent},
                person_block(words, "t1"),
                {"type": "tool_call", "id": "t2", "name": "ping", "status": "success", "llm_content": "ok"},
            ]})
        };
        let roles = |out: &[ProviderMessage]| out.iter().map(|m| m.role.clone()).collect::<Vec<_>>();
        for fmt in [Fmt::Json, Fmt::Toon] {
            // The result says it: nothing is added, and both calls stay one step.
            let out = to_provider(&[turn(&format!("online\n[note]\n{words}"), fmt)], &[], fmt);
            assert_eq!(roles(&out), ["assistant", "tool", "tool", "assistant"], "{fmt:?}");
            // Cut off it, or never in it (a stopped call, another agent's turn): its own message.
            for result in [format!("{}\n[note]\n{words}", "y".repeat(20_000)), "online".to_string()] {
                let out = to_provider(&[turn(&result, fmt)], &[], fmt);
                assert_eq!(roles(&out), ["assistant", "tool", "user", "assistant", "tool", "assistant"], "{fmt:?}");
                assert_eq!(out[2].content, words);
            }
        }
        // What the agent said before it stays before it.
        let said = json!({"role": "assistant", "content": "Done.", "blocks": [{"type": "text", "text": "Looking."}, person_block("eta?", ""), person_block("use B", "")]});
        let out = to_provider(&[said], &[], Fmt::Json);
        assert_eq!(out.iter().map(|m| m.content.as_str()).collect::<Vec<_>>(), ["Looking.", "eta?\n\nuse B", "Done."]);
        assert!(!carries("ok", "") && !carries("{\"data\":\"stop it\"}", "stop"));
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
