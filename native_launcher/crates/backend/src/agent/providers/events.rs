//! One step of a model's streamed reply (`backend/agent/providers/base.py`: `StreamEvent`),
//! in the JSON form `dataclasses.asdict` gives it, so both backends hand the runner the
//! same events.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Status,
    TextDelta,
    Thinking,
    ToolCalls,
    Done,
    Error,
}

impl Kind {
    /// The model has started answering (`_OUTPUT_KINDS`): a retry or an account switch
    /// would show the person the start of the reply twice.
    pub fn is_output(self) -> bool {
        matches!(self, Kind::TextDelta | Kind::ToolCalls | Kind::Thinking)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub arguments: Map<String, Value>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Event {
    pub kind: Kind,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub tool_calls: Vec<ToolCall>,
    #[serde(default)]
    pub stop_reason: String,
    #[serde(default)]
    pub usage: Map<String, Value>,
    #[serde(default)]
    pub error: String,
    #[serde(default)]
    pub thinking_blocks: Vec<Value>,
    /// 0–100 for a status that shows progress (a local model reading the prompt).
    #[serde(default)]
    pub percent: Option<f64>,
    /// A router gateway's `gateway:model` running this step.
    #[serde(default)]
    pub routed_model: String,
}

impl Event {
    pub fn new(kind: Kind) -> Event {
        Event {
            kind,
            text: String::new(),
            tool_calls: Vec::new(),
            stop_reason: String::new(),
            usage: Map::new(),
            error: String::new(),
            thinking_blocks: Vec::new(),
            percent: None,
            routed_model: String::new(),
        }
    }

    pub fn status(text: &str) -> Event {
        Event { text: text.to_string(), ..Event::new(Kind::Status) }
    }

    pub fn error(error: &str) -> Event {
        Event { error: error.to_string(), ..Event::new(Kind::Error) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_event_reads_and_writes_as_python_writes_it() {
        let python = r#"{"kind": "tool_calls", "text": "", "tool_calls": [{"id": "t1", "name": "read", "arguments": {"path": "a"}}], "stop_reason": "", "usage": {}, "error": "", "thinking_blocks": [], "percent": null, "routed_model": ""}"#;
        let event: Event = serde_json::from_str(python).unwrap();
        assert_eq!(event.kind, Kind::ToolCalls);
        assert_eq!(event.tool_calls[0].arguments["path"], "a");
        let back: Value = serde_json::to_value(&event).unwrap();
        assert_eq!(back, serde_json::from_str::<Value>(python).unwrap());
        // A short form (what a fixture writes) fills the rest in.
        let short: Event = serde_json::from_str(r#"{"kind": "text_delta", "text": "hi"}"#).unwrap();
        assert_eq!(short, Event { text: "hi".into(), ..Event::new(Kind::TextDelta) });
    }
}
