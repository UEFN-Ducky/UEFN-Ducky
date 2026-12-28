//! What a turn's events show in its chat (`frontend/ui_web/agent_turns/run.py`): each
//! [`AgentEvent`] as the push event the panel draws, sent through `Api::publish`.

use serde_json::{json, Map, Value};

use super::run::{AgentEvent, ToolRecord};
use crate::store::pyjson::{dumps, pystr, truthy};

pub const UI_TOOL_RESULT_MAX: usize = 16_384;

/// `_tool_line`: `name({args})`, and its status and time once done.
pub fn tool_line(name: &str, args: &Value, status: &str, ms: i64) -> String {
    let mut short = dumps(args);
    if short.chars().count() > 120 {
        short = short.chars().take(117).collect::<String>() + "...";
    }
    let base = format!("{name}({short})");
    if !status.is_empty() && ms != 0 {
        format!("{base} · {status} · {ms}ms")
    } else {
        base
    }
}

/// `_tool_result_text`: the data, else the error, else the whole result.
fn result_text(result: &Map<String, Value>) -> String {
    if result.is_empty() {
        return String::new();
    }
    for key in ["data", "error"] {
        if let Some(v) = result.get(key).filter(|v| truthy(v)) {
            return pystr(v);
        }
    }
    dumps(&Value::Object(result.clone()))
}

fn cap(text: String) -> String {
    match text.char_indices().nth(UI_TOOL_RESULT_MAX) {
        Some((at, _)) => format!("{}\n… [truncated — ducky_read_tool_spill]", &text[..at]),
        None => text,
    }
}

fn args_of(rec: &ToolRecord) -> Value {
    Value::Object(rec.arguments.as_object().cloned().unwrap_or_default())
}

/// `_push_tool_done`: a finished call, with its result capped for the panel.
pub fn tool_done(conv_id: &str, rec: &ToolRecord, file_edit: Option<Value>) -> Value {
    let args = args_of(rec);
    let status = rec.status.as_str();
    let raw = rec.result.as_object().cloned().unwrap_or_default();
    let mut tool = json!({
        "id": rec.id, "name": rec.name, "arguments": args, "status": status, "durationMs": rec.duration_ms,
        "result": cap(result_text(&raw)), "hint": raw.get("hint").filter(|v| truthy(v)).map(pystr).unwrap_or_default(),
    });
    if rec.llm_tokens != 0 {
        tool["llmTokens"] = json!(rec.llm_tokens);
    }
    if let Some(edit) = file_edit.filter(truthy) {
        tool["fileEdit"] = edit;
    }
    let text = format!("⚙ {}", tool_line(&rec.name, &args, status, rec.duration_ms));
    json!({"type": "tool_done", "text": text, "success": status == "success", "conv_id": conv_id, "tool": tool})
}

/// The push for one event, None when the panel shows nothing for it. `file_edit` is the
/// finished call's editor metadata (`Tools::file_edit`).
///
/// ponytail: `usage_step` pushes nothing here; its `usage` event needs the chat's token
/// report, which the turn's caller sends after it records the call.
pub fn to_push(conv_id: &str, run_id: &str, event: &AgentEvent, file_edit: Option<Value>) -> Option<Value> {
    match (event.kind.as_str(), &event.tool) {
        ("tool_start", Some(rec)) => {
            let args = args_of(rec);
            Some(json!({
                "type": "tool", "text": format!("⚙ {}", tool_line(&rec.name, &args, "", 0)), "conv_id": conv_id,
                "tool": {"id": rec.id, "name": rec.name, "arguments": args, "status": "pending"},
            }))
        }
        ("tool_end", Some(rec)) => Some(tool_done(conv_id, rec, file_edit)),
        ("status", _) => {
            let mut out = json!({"type": "status", "text": event.text, "conv_id": conv_id});
            if let Some(percent) = event.percent {
                out["percent"] = json!(percent);
            }
            if !event.routed_model.is_empty() {
                out["routed_model"] = json!(event.routed_model);
            }
            Some(out)
        }
        (kind @ ("text_delta" | "thinking"), _) => Some(json!({"type": kind, "text": event.text, "conv_id": conv_id})),
        ("error", _) if event.text != "Cancelled" => {
            let text = if event.text.is_empty() { "LLM error" } else { &event.text };
            let kept = event.partial_message.as_ref().is_some_and(truthy);
            Some(json!({"type": "error", "text": text, "conv_id": conv_id, "run_id": run_id, "kept_partial": kept}))
        }
        ("done", _) if event.assistant_message.is_some() => Some(json!({"type": "assistant_done", "conv_id": conv_id})),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(result: Value) -> ToolRecord {
        ToolRecord {
            id: "t1".into(), name: "ping".into(), arguments: json!({"a": 1}), started: 0.0, duration_ms: 12,
            result, status: "success".into(), llm_content: String::new(), llm_tokens: 3, steered: Vec::new(),
        }
    }

    #[test]
    fn tool_events_look_like_python() {
        let done = tool_done("c", &rec(json!({"ok": true, "data": {"x": None::<i32>}})), None);
        assert_eq!(done["text"], "⚙ ping({\"a\": 1}) · success · 12ms");
        assert_eq!(done["tool"]["result"], "{'x': None}");
        assert_eq!(done["tool"]["llmTokens"], 3);
        let long = "x".repeat(UI_TOOL_RESULT_MAX + 5);
        assert!(tool_done("c", &rec(json!({"data": long})), None)["tool"]["result"].as_str().unwrap().ends_with("ducky_read_tool_spill]"));
        assert_eq!(tool_line("n", &json!({"k": "é".repeat(200)}), "", 0).chars().count(), "n()".len() + 120);
    }

    #[test]
    fn errors_and_done() {
        let mut e = AgentEvent { kind: "error".into(), ..Default::default() };
        assert_eq!(to_push("c", "r", &e, None).unwrap()["text"], "LLM error");
        e.text = "Cancelled".into();
        assert!(to_push("c", "r", &e, None).is_none());
        let done = AgentEvent { kind: "done".into(), assistant_message: Some(json!({})), ..Default::default() };
        assert_eq!(to_push("c", "r", &done, None).unwrap()["type"], "assistant_done");
    }
}
