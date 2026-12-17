//! `agent_turns/errors.py`'s turn-error choices the Rust turn lacks (`agent/turn/chat.rs`
//! has the crash row): one automatic Continue 60 s after a service hiccup, and the switch to
//! Claude Code when the Ducky AI plan limit is hit.
//!
//! Both end in a resumed turn: `agent/turn/chat.rs` resumes after [`AUTO_RESUME_DELAY_S`]
//! when [`still_due`] holds, and on a plan limit applies [`quota_fallback`], pushes
//! [`QUOTA_SWITCHED`] and resumes, or pushes [`QUOTA_NO_FALLBACK`] when Claude Code is not
//! ready ([`fallback_ready`]).

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

use serde_json::{json, Map, Value};

pub const AUTO_RESUME_DELAY_S: f64 = 60.0;
/// ponytail: once per chat per 10 min, so a resumed turn that dies again waits for Resume.
const ONCE_PER_S: f64 = 600.0;

pub const QUOTA_FALLBACK_AGENT: &str = "claude_code";
pub const QUOTA_FALLBACK_MODEL: &str = "claude-opus-5-5";
pub const QUOTA_SWITCHED: &str = "Ducky AI limit reached, continuing on Claude Code Opus 5.5";
pub const QUOTA_NO_FALLBACK: &str =
    "Ducky AI limit reached, and Claude Code is not installed or signed in, so this turn stops here. Sign in to Claude Code to keep working.";

/// When each chat was last resumed by itself.
#[derive(Default)]
pub struct Resumes(HashMap<String, f64>);

pub static RESUMES: LazyLock<Mutex<Resumes>> = LazyLock::new(Mutex::default);

impl Resumes {
    /// `_schedule_auto_resume`'s gate: true when this chat may resume by itself now (and
    /// counts it).
    pub fn schedule(&mut self, conv: &str, now: f64) -> bool {
        if now - self.0.get(conv).copied().unwrap_or(0.0) < ONCE_PER_S {
            return false;
        }
        self.0.insert(conv.to_string(), now);
        true
    }
}

/// A service hiccup, worth the one automatic Continue.
pub fn is_transient(error: &str) -> bool {
    crate::agent::providers::wrapper::is_transient(error)
}

/// The timer's check: the chat's last row is still this crash (nobody sent, resumed or
/// stopped meanwhile).
pub fn still_due(doc: &Value, error: &str) -> bool {
    let last = doc["messages"].as_array().and_then(|rows| rows.last());
    last.is_some_and(|row| row.is_object() && crate::store::pyjson::truthy(&row["incomplete"]) && row["error"] == json!(error))
}

/// The chat's fields once it carries on with Claude Code, Opus 5.5 only.
pub fn quota_fallback(chat: &mut Map<String, Value>) {
    chat.insert("coding_agent".into(), json!(QUOTA_FALLBACK_AGENT));
    chat.insert("model".into(), json!(QUOTA_FALLBACK_MODEL));
    chat.insert("provider".into(), json!(""));
}

/// `_continue_on_claude_code`'s check, on this PC's last saved detect answers: Claude Code
/// is enabled, found and not signed out.
pub fn fallback_ready(detect: &Value) -> bool {
    let ready = |a: &Value| a["id"] == QUOTA_FALLBACK_AGENT && a["enabled"] != false && a["available"] == true && a["logged_in"] != false;
    detect["agents"].as_array().is_some_and(|agents| agents.iter().any(ready))
}

/// The parity probe: `steps` (`{conv, at}`) through a fresh gate.
pub fn replay(steps: &Value) -> Vec<bool> {
    let mut gate = Resumes::default();
    steps.as_array().into_iter().flatten().map(|s| gate.schedule(s["conv"].as_str().unwrap_or_default(), s["at"].as_f64().unwrap_or(0.0))).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_chat_resumes_by_itself_once_per_ten_minutes() {
        let mut gate = Resumes::default();
        assert!(gate.schedule("c", 1000.0) && !gate.schedule("c", 1500.0) && gate.schedule("c", 1600.0));
        assert!(still_due(&json!({"messages": [{"incomplete": true, "error": "busy"}]}), "busy"));
        assert!(!still_due(&json!({"messages": [{"incomplete": true, "error": "busy"}, {"role": "user"}]}), "busy"));
        assert!(is_transient("503 Service Unavailable"));
    }

    #[test]
    fn the_quota_fallback_needs_claude_code_ready() {
        let detect = |row: Value| json!({"agents": [{"id": "ducky", "available": true}, row]});
        assert!(fallback_ready(&detect(json!({"id": "claude_code", "enabled": true, "available": true, "logged_in": true}))));
        assert!(!fallback_ready(&detect(json!({"id": "claude_code", "enabled": true, "available": true, "logged_in": false}))));
        assert!(!fallback_ready(&detect(json!({"id": "claude_code", "enabled": false, "available": true}))));
        assert!(!fallback_ready(&detect(json!({"id": "claude_code", "available": false}))));
        assert!(!fallback_ready(&Value::Null));
        let mut chat = Map::new();
        quota_fallback(&mut chat);
        assert_eq!((&chat["coding_agent"], &chat["model"]), (&json!(QUOTA_FALLBACK_AGENT), &json!(QUOTA_FALLBACK_MODEL)));
    }
}
