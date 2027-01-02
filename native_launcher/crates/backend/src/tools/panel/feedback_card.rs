//! `ducky_feedback_card`: a bug, an idea or a note for the UEFN Ducky team, written by the
//! person's ducky and shown as a card in the chat (`ask-user/FeedbackCard.tsx`). The person
//! changes it, sends it back for a rewrite, sends it or closes it.
//!
//! The tool sends nothing: the card's Send does, through `app_services::feedback`, the form of
//! Settings → Feedback. Keys and personal data are taken out before the card shows them.

use std::collections::HashMap;

use serde_json::{json, Value};

use crate::app_services::feedback::redact;
use crate::store::pyjson::{pystr, truthy};
use crate::tools::core::{arg_bool, arg_str, text, tool_json};
use crate::tools::panel::ask;
use crate::tools::Run;

/// The card's question id (`ask-user/feedback.ts`): only the person answers it.
pub const QUESTION_ID: &str = "ducky_feedback";
/// The card's own limits on its two fields.
const MAX_TITLE: usize = 120;
const MAX_MESSAGE: usize = 7000;

pub fn tools() -> HashMap<&'static str, Run> {
    HashMap::from([("ducky_feedback_card", (|args, who| Box::pin(ducky_feedback_card(args, who))) as Run)])
}

fn cut(text: &str, chars: usize) -> String {
    text.trim().chars().take(chars).collect()
}

/// The card's question, or why there is none.
fn card(args: &Value) -> Result<Value, String> {
    let kind = arg_str(args, "kind").trim().to_lowercase();
    let kind = match kind.as_str() {
        "" => "idea",
        "idea" | "bug" | "note" => kind.as_str(),
        _ => return Err("kind is idea, bug or note".into()),
    };
    let title = cut(&redact(&arg_str(args, "title")), MAX_TITLE);
    let message = cut(&redact(&arg_str(args, "message")), MAX_MESSAGE);
    if title.is_empty() || message.is_empty() {
        return Err("Write the title and the message: the card shows them to the person, filled in.".into());
    }
    Ok(json!({
        "id": QUESTION_ID, "prompt": "Feedback for the UEFN Ducky team", "options": [], "allow_multiple": false,
        "allow_free_text": true, "required": true, "person_only": true,
        "feedback": {"kind": kind, "title": title, "message": message},
    }))
}

/// What the person did with the card, for the agent.
fn outcome(answer: &Value) -> Value {
    if truthy(&answer["error"]) || answer["ok"] == false {
        let why = if truthy(&answer["error"]) { pystr(&answer["error"]) } else { "the card closed without an answer".into() };
        return json!({"ok": false, "sent": false, "error": why});
    }
    let given = &answer["answers"][QUESTION_ID];
    let picked = |what: &str| given["selected"].as_array().is_some_and(|all| all.iter().any(|s| s == what));
    if picked("sent") {
        return json!({"ok": true, "sent": true, "feedback": given["feedback"], "next": "It is with the UEFN Ducky team. Say so in one short line and go on."});
    }
    // A message typed into the chat instead of a button is their wish too.
    let wish = arg_str(given, "text").trim().to_string();
    if picked("rewrite") || !wish.is_empty() {
        return json!({
            "ok": true, "sent": false, "rewrite": true, "wish": wish, "feedback": given["feedback"],
            "next": "Nothing was sent. Write it again as they wish (no wish: clearer and shorter), keep what they changed themselves, and call ducky_feedback_card with it.",
        });
    }
    json!({"ok": true, "sent": false, "closed": true, "next": "They closed the card: nothing was sent. Don't open it again unless they ask."})
}

async fn ducky_feedback_card(args: Value, who: Value) -> Value {
    let out = match (card(&args), crate::bridge::island_host::app()) {
        (Err(why), _) => json!({"ok": false, "error": why}),
        (_, None) => json!({"ok": false, "error": "the question broker is not in this process"}),
        (Ok(question), Some(api)) => outcome(&ask::ask(api, vec![question], "", &ask::asking_chat(&who)).await),
    };
    text(tool_json(&out, arg_bool(&args, "pretty")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_card_is_filled_in_and_only_the_persons() {
        let got = card(&json!({"kind": " Bug ", "title": " Stop does nothing ", "message": "I pressed Stop.\nIt kept running."})).unwrap();
        assert_eq!(got["feedback"], json!({"kind": "bug", "title": "Stop does nothing", "message": "I pressed Stop.\nIt kept running."}));
        assert!(ask::person_only(&got) && ask::person_only(&json!({"id": QUESTION_ID})), "a team lead never sends it for them");
        assert_eq!(card(&json!({"title": "a", "message": "b"})).unwrap()["feedback"]["kind"], "idea");
        for bad in [json!({"message": "b"}), json!({"title": "a", "message": "  "}), json!({"kind": "rant", "title": "a", "message": "b"})] {
            assert!(card(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn keys_never_reach_the_card_and_long_text_is_cut() {
        // Put together here, never a literal: a whole `name=key` reads as a real key to gitleaks.
        let got = card(&json!({"title": "x".repeat(500), "message": format!("it said api_key={} {}", "abcdef123456", "y".repeat(9000))})).unwrap();
        assert_eq!(got["feedback"]["title"].as_str().unwrap().chars().count(), MAX_TITLE);
        let message = got["feedback"]["message"].as_str().unwrap();
        assert!(message.starts_with("it said [redacted]") && message.chars().count() == MAX_MESSAGE, "{message}");
    }

    #[test]
    fn the_agent_hears_sent_rewrite_or_closed() {
        let said = |given: Value| outcome(&json!({"ok": true, "answers": {QUESTION_ID: given}}));
        let draft = json!({"kind": "idea", "title": "a", "message": "b"});
        let sent = said(json!({"selected": ["sent"], "text": "", "feedback": draft}));
        assert_eq!((&sent["sent"], &sent["feedback"]), (&json!(true), &draft));
        let again = said(json!({"selected": ["rewrite"], "text": " shorter ", "feedback": draft}));
        assert_eq!((&again["sent"], &again["rewrite"], &again["wish"]), (&json!(false), &json!(true), &json!("shorter")));
        // Typed into the chat instead of pressed on the card.
        assert_eq!(said(json!({"selected": [], "text": "mention the tab"}))["wish"], "mention the tab");
        assert_eq!(said(json!({"selected": [], "text": "", "skipped": true}))["closed"], true);
        let gone = outcome(&json!({"ok": false, "stopped": true, "error": "stopped"}));
        assert_eq!((&gone["ok"], &gone["sent"]), (&json!(false), &json!(false)));
    }

    #[test]
    fn every_mode_may_open_the_card_and_it_waits_without_a_limit() {
        use crate::mcp::{gates, limits};
        for mode in ["agent", "plan", "ask"] {
            assert_eq!(gates::mode_block_reason(mode, "ducky_feedback_card"), "", "{mode}");
        }
        assert!(gates::helper_refusal("ducky_feedback_card").is_some(), "a quick helper only reads");
        assert_eq!(gates::safe_tool_refusal(true, "ducky_feedback_card"), None);
        assert_eq!(limits::call_limit("ducky_feedback_card", false), None);
    }
}
