//! The live voice quick-reply lane (`backend/voice/lane.py`) and the spoken-summary prompt
//! (`backend/voice/summary.py`).
//!
//! A live turn goes to a fast voice model first with a compact context; it answers on its
//! own or says in one line that it hands the turn to the chat's agent. The model call is the
//! caller's (`complete`): the agent providers own which model and key it uses.

use std::future::Future;

use serde_json::{json, Value};

pub const HANDOFF_TAG: &str = "HANDOFF:";
const RECENT_MAX: usize = 6;
const ROW_CHARS: usize = 600;
const SUMMARY_CHARS: usize = 2000;
const VERBATIM_MAX: usize = 200;

pub fn normalize_reply_length(raw: &str) -> &'static str {
    match raw.trim().to_lowercase().as_str() {
        "normal" => "normal",
        "detailed" => "detailed",
        _ => "short",
    }
}

pub fn sentence_cap(reply_length: &str) -> usize {
    match normalize_reply_length(reply_length) {
        "normal" => 4,
        "detailed" => 6,
        _ => 2,
    }
}

pub fn build_lane_system(reply_length: &str) -> String {
    let cap = match normalize_reply_length(reply_length) {
        "normal" => "Normal: 3-4 sentences at most",
        "detailed" => "Detailed: up to 6 sentences",
        _ => "Short: 1-2 sentences, never more than 2",
    };
    format!(
        "You are the live spoken voice of the assistant, talking with the user while the coding agent of this chat keeps working in the background. \
         Reply length: {cap}. Speak plainly: no code, no file paths, no markdown, no lists. \
         Answer from the context below when you can: what is happening, progress, a quick question, small talk. \
         If the user asks for real work (change, fix, build, create, run, edit, look something up, anything that needs tools or files), do not do it yourself: \
         start your reply with {HANDOFF_TAG} and then one short spoken line saying you are on it."
    )
}

fn chars(text: &str, n: usize) -> String {
    text.chars().take(n).collect()
}

pub fn build_lane_user(text: &str, summary: &str, recent: &[(String, String)], work_status: &str, agent_running: bool) -> String {
    let mut parts = Vec::new();
    if !summary.trim().is_empty() {
        parts.push(format!("Chat so far (summary):\n{}", chars(summary.trim(), SUMMARY_CHARS)));
    }
    let rows: Vec<&(String, String)> = recent.iter().filter(|(_, body)| !body.trim().is_empty()).collect();
    let rows = &rows[rows.len().saturating_sub(RECENT_MAX)..];
    if !rows.is_empty() {
        let lines: Vec<String> = rows.iter().map(|(role, body)| format!("{role}: {}", chars(&body.split_whitespace().collect::<Vec<_>>().join(" "), ROW_CHARS))).collect();
        parts.push(format!("Last messages:\n{}", lines.join("\n")));
    }
    let state = if agent_running { "working" } else { "idle" };
    let status = work_status.trim();
    parts.push(format!("Agent right now: {state}{}", if status.is_empty() { String::new() } else { format!(" ({status})") }));
    parts.push(format!("User just said: {}", text.trim()));
    parts.join("\n\n")
}

/// At most `cap` sentences, whitespace folded.
pub fn cap_sentences(text: &str, cap: usize) -> String {
    let words: Vec<&str> = text.split_whitespace().collect();
    let (mut out, mut sentences) = (Vec::new(), 0);
    for word in words {
        out.push(word);
        if word.ends_with(['.', '!', '?']) {
            sentences += 1;
            if sentences >= cap.max(1) {
                break;
            }
        }
    }
    out.join(" ")
}

/// (action, spoken): action is "answer" or "agent".
pub fn parse_lane_reply(raw: &str, reply_length: &str) -> (&'static str, String) {
    let mut text = raw.trim().trim_matches('"').trim();
    let mut action = "answer";
    if text.get(..HANDOFF_TAG.len()).is_some_and(|head| head.eq_ignore_ascii_case(HANDOFF_TAG)) {
        action = "agent";
        text = text[HANDOFF_TAG.len()..].trim();
    }
    let cap = if action == "agent" { 1 } else { sentence_cap(reply_length) };
    (action, cap_sentences(text, cap))
}

/// One live turn through the voice model; `complete(system, user)` gives `{ok, text, model}`
/// or `{ok: false, error}`. A failed call hands the turn to the agent with nothing spoken.
pub async fn run_voice_lane<F, Fut>(text: &str, reply_length: &str, summary: &str, recent: &[(String, String)], work_status: &str, agent_running: bool, complete: F) -> Value
where
    F: FnOnce(String, String) -> Fut,
    Fut: Future<Output = Value>,
{
    let said = text.trim();
    if said.is_empty() {
        return json!({"ok": false, "action": "none", "text": "", "error": "empty turn"});
    }
    let out = complete(build_lane_system(reply_length), build_lane_user(said, summary, recent, work_status, agent_running)).await;
    if out["ok"] != true {
        let error = out.get("error").filter(|e| crate::store::pyjson::truthy(e)).map_or_else(|| "voice model failed".to_string(), crate::store::pyjson::pystr);
        return json!({"ok": false, "action": "agent", "text": "", "error": error});
    }
    let (action, spoken) = parse_lane_reply(out["text"].as_str().unwrap_or_default(), reply_length);
    if action == "answer" && spoken.is_empty() {
        return json!({"ok": false, "action": "agent", "text": "", "error": "empty voice reply"});
    }
    json!({"ok": true, "action": action, "text": spoken, "model": out.get("model").cloned().unwrap_or(json!(""))})
}

const SUMMARY_SYSTEM: &str = "You are the spoken voice of the assistant. Answer conversationally in 1-4 plain sentences. \
NEVER read code, file paths, or symbols aloud — instead say in plain words what was done or what it means. \
No markdown, no bullet lists, no quotes around the whole answer.";

/// (system, user) to turn a reply into speech; None when it is short and plain enough to read as is.
pub fn build_spoken_summary_prompt(assistant_text: &str) -> Option<(String, String)> {
    let text = assistant_text.trim();
    if text.is_empty() {
        return None;
    }
    let codey = text.contains("```") || ["def ", "class ", "function ", "import ", "from ", "const ", "let ", "#include"].iter().any(|p| text.starts_with(p));
    if text.chars().count() <= VERBATIM_MAX && !codey {
        return None;
    }
    let user = format!("Turn the following assistant reply into a short spoken response (1-4 conversational sentences, no code):\n\n{}", chars(text, 12000));
    Some((SUMMARY_SYSTEM.to_string(), user))
}

/// `summarize_for_speech`: what to speak for a reply. Short plain replies pass through; the
/// rest go to the voice model through `complete(system, user)`.
pub async fn summarize_for_speech<F, Fut>(assistant_text: &str, complete: F) -> Value
where
    F: FnOnce(String, String) -> Fut,
    Fut: Future<Output = Value>,
{
    let text = assistant_text.trim();
    if text.is_empty() {
        return json!({"ok": false, "error": "empty reply"});
    }
    let Some((system, user)) = build_spoken_summary_prompt(text) else { return json!({"ok": true, "text": text, "verbatim": true}) };
    let mut out = complete(system, user).await;
    if out["ok"] != true {
        if out["error"] == "empty voice reply" {
            return json!({"ok": false, "error": "empty spoken summary"});
        }
        return out;
    }
    out["verbatim"] = json!(false);
    out
}

/// `_recent_rows`: a chat's user and assistant rows with text, in order.
pub fn recent_rows(rows: &[Value]) -> Vec<(String, String)> {
    use crate::store::pyjson::{pystr, truthy};
    rows.iter()
        .filter_map(|row| {
            let role = row.get("role").filter(|r| truthy(r)).map(pystr).unwrap_or_default();
            if role != "user" && role != "assistant" {
                return None;
            }
            let body = ["text", "content"].iter().find_map(|key| row.get(*key).filter(|v| truthy(v))).map(pystr).unwrap_or_default();
            let body = body.trim();
            (!body.is_empty()).then(|| (role, body.to_string()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_summary_passes_short_replies_and_keeps_model_errors() {
        let never = |_: String, _: String| async { json!({"ok": true, "text": "unused"}) };
        assert_eq!(summarize_for_speech("  ", never).await, json!({"ok": false, "error": "empty reply"}));
        assert_eq!(summarize_for_speech(" Done. ", never).await, json!({"ok": true, "text": "Done.", "verbatim": true}));
        let empty = |_: String, _: String| async { json!({"ok": false, "error": "empty voice reply"}) };
        assert_eq!(summarize_for_speech("def x(): pass", empty).await, json!({"ok": false, "error": "empty spoken summary"}));
        let failed = |_: String, _: String| async { json!({"ok": false, "error": "no gateway"}) };
        assert_eq!(summarize_for_speech("def x(): pass", failed).await, json!({"ok": false, "error": "no gateway"}));
        let said = |_: String, _: String| async { json!({"ok": true, "text": "It defines x.", "model": "m"}) };
        assert_eq!(summarize_for_speech("def x(): pass", said).await, json!({"ok": true, "text": "It defines x.", "model": "m", "verbatim": false}));
    }

    #[test]
    fn recent_rows_keep_only_spoken_roles_with_text() {
        let rows = [json!({"role": "user", "text": " hi "}), json!({"role": "tool", "text": "x"}), json!({"role": "assistant", "text": "", "content": "yo"}), json!({"role": "assistant", "text": "  "})];
        assert_eq!(recent_rows(&rows), vec![("user".to_string(), "hi".to_string()), ("assistant".to_string(), "yo".to_string())]);
    }

    #[test]
    fn replies_are_capped_and_handoffs_found() {
        assert_eq!(cap_sentences("One.  Two!\nThree? Four.", 2), "One. Two!");
        assert_eq!(parse_lane_reply("\"handoff: On it. Then more.\"", "short"), ("agent", "On it.".to_string()));
        assert_eq!(parse_lane_reply("Sure. A. B. C. D.", "normal"), ("answer", "Sure. A. B. C.".to_string()));
    }

    #[test]
    fn the_user_part_keeps_the_last_rows() {
        let recent: Vec<(String, String)> = (0..8).map(|i| ("user".to_string(), format!("m{i}"))).collect();
        let user = build_lane_user(" hi ", "", &recent, "", true);
        assert!(user.starts_with("Last messages:\nuser: m2\n"));
        assert!(user.ends_with("Agent right now: working\n\nUser just said: hi"));
    }

    #[test]
    fn short_plain_replies_are_read_as_they_are() {
        assert!(build_spoken_summary_prompt("Done, the build passed.").is_none());
        assert!(build_spoken_summary_prompt("def x(): pass").is_some());
        assert!(build_spoken_summary_prompt(&"a".repeat(201)).is_some());
    }

    #[tokio::test]
    async fn a_failed_model_call_hands_the_turn_over() {
        let out = run_voice_lane("fix it", "short", "", &[], "", false, |_, _| async { json!({"ok": false}) }).await;
        assert_eq!(out, json!({"ok": false, "action": "agent", "text": "", "error": "voice model failed"}));
    }
}
