//! The words core uses about a shared space's ledger answers (`uefn_plugins/ledger.py`).
//!
//! ponytail: the ledger backend itself (push, pull, locks, presence) is a provider
//! plugin's code and runs in the sidecar with the version engine; only the helpers core
//! shows to the person live here: units, why a call failed, who someone is.

use std::sync::OnceLock;

use regex::Regex;
use serde_json::Value;

pub const KINDS: [&str; 3] = ["doc", "asset", "tree"];
pub const OPS: [&str; 2] = ["put", "del"];
pub const LOCK_MODES: [&str; 2] = ["atomic", "best"];
pub const CAPABILITIES: [&str; 6] = ["locks", "ask", "presence", "history", "revert", "resync"];
pub const TEAMMATE: &str = "a teammate";

/// The unit of an `api.data` item: `doc:<key>` / `asset:<path>`.
pub fn unit_of(kind: &str, key: &str) -> String {
    format!("{kind}:{key}")
}

/// A ledger answer that says the call didn't go through (`Missing` is a push answer
/// with words of its own but is not a failure, as in Python).
#[derive(Debug, Clone, PartialEq)]
pub enum Answer {
    Offline(String),
    Error(String),
    Paused,
    Importing(f64),
    Retry(f64),
    Missing,
}

impl Answer {
    /// `failed(result)`.
    pub fn failed(&self) -> bool {
        !matches!(self, Answer::Missing)
    }

    /// `reason_of(result)`: words for the bar.
    pub fn reason(&self) -> String {
        match self {
            Answer::Offline(reason) if reason.is_empty() => "offline".into(),
            Answer::Offline(reason) => format!("offline: {reason}"),
            Answer::Error(reason) if reason.is_empty() => "the server said no".into(),
            Answer::Error(reason) => reason.clone(),
            Answer::Paused => "paused".into(),
            Answer::Importing(pct) => format!("moving to the new sync ({}%)", pct.trunc() as i64),
            Answer::Retry(after) => format!("busy, retry in {} s", after.trunc() as i64),
            Answer::Missing => "an upload didn't arrive".into(),
        }
    }
}

fn user_id() -> &'static Regex {
    static ID: OnceLock<Regex> = OnceLock::new();
    // Python's `([0-9a-f]{8})(-?)...\1` back-reference: all dashes or none.
    ID.get_or_init(|| Regex::new(r"(?i)^(?:[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}|[0-9a-f]{32})$").expect("a valid pattern"))
}

/// `person(*names, fallback)`: the first name that reads as a name; a bare user id
/// (uuid-shaped) never shows.
pub fn person(names: &[Value], fallback: &str) -> String {
    for name in names {
        let text = match name {
            Value::Null => String::new(),
            Value::String(text) => text.clone(),
            Value::Bool(false) => String::new(),
            Value::Number(n) if n.as_f64() == Some(0.0) => String::new(),
            other => crate::store::pyjson::pystr(other),
        };
        let text = text.trim();
        if !text.is_empty() && !user_id().is_match(text) {
            return text.to_string();
        }
    }
    fallback.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn reasons_read_as_pythons() {
        assert_eq!(Answer::Offline(String::new()).reason(), "offline");
        assert_eq!(Answer::Offline("timeout".into()).reason(), "offline: timeout");
        assert_eq!(Answer::Error(String::new()).reason(), "the server said no");
        assert_eq!(Answer::Importing(42.9).reason(), "moving to the new sync (42%)");
        assert_eq!(Answer::Retry(30.0).reason(), "busy, retry in 30 s");
        assert!(Answer::Paused.failed() && !Answer::Missing.failed());
        assert_eq!(unit_of("doc", "notes/a"), "doc:notes/a");
    }

    #[test]
    fn a_user_id_never_shows_as_a_name() {
        let id = "0f8fad5b-d9cb-469f-a165-70867728950e";
        assert_eq!(person(&[json!(""), json!(id), json!("  Sam ")], TEAMMATE), "Sam");
        assert_eq!(person(&[json!(id.replace('-', ""))], TEAMMATE), TEAMMATE);
        assert_eq!(person(&[json!("0f8fad5b-d9cb469f-a165-70867728950e")], TEAMMATE), "0f8fad5b-d9cb469f-a165-70867728950e");
        assert_eq!(person(&[Value::Null], "nobody"), "nobody");
    }
}
