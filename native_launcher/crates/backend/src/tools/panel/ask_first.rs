//! Plugin tools an agent runs only after the person said yes, every time and also with "Allow
//! everything": it sends a mail, moves something to the trash or shares a file.
//!
//! The list is Ducky's own, so the card comes with any version of the plugin. The person's own
//! clicks in the plugin's tab never come here, nor does a workflow they or a trigger started.

use std::time::Duration;

use serde_json::{json, Map, Value};

use crate::store::pyjson::{pystr, truthy};
use crate::tools::panel::{ask, permission};

/// The tools, and what the card calls each.
pub const ACTIONS: [(&str, &str); 7] = [
    ("gmail_send", "send this email"),
    ("gmail_draft_send", "send this email draft"),
    ("gmail_reply", "send this email reply"),
    ("gmail_forward", "forward this email"),
    ("gmail_trash", "move email to the trash"),
    ("gdrive_trash", "move Google Drive files to the trash"),
    ("gdrive_share", "share this Google Drive file"),
];
/// The workflow step that sends a mail inside the plugin host, and the tool it stands for.
const SEND_STEP: (&str, &str) = ("googledrive.gmail_send", "gmail_send");
/// How long the card waits for the mail's subject or the file's name; without them it shows
/// what the agent asked for.
const LOOKUP: Duration = Duration::from_secs(20);
const LINE: usize = 300;
const BODY: usize = 3000;
/// The order of the card's lines; anything else the agent gave follows them.
const FIRST: [&str; 9] = ["to", "cc", "bcc", "email", "role", "subject", "attachments", "account", "reply_to"];
/// Shown below the lines, or not at all.
const APART: [&str; 6] = ["body", "html", "message", "confirmed", "pretty", "id"];

/// What the person is asked before this call; None when it runs without a question. The trash
/// tools only say what they would move until `confirmed`.
fn action(tool: &str, args: &Value) -> Option<&'static str> {
    let (_, says) = ACTIONS.iter().find(|(name, _)| *name == tool)?;
    (!tool.ends_with("_trash") || truthy(&args["confirmed"])).then_some(*says)
}

/// The read that tells what an id stands for. The trash tools say it themselves.
fn lookup(tool: &str, args: &Value) -> Option<(&'static str, Value)> {
    let some = |names: &[&str]| Value::Object(names.iter().filter_map(|n| args.get(*n).map(|v| (n.to_string(), v.clone()))).collect());
    match tool {
        "gmail_reply" | "gmail_forward" => Some(("gmail_get", some(&["id", "account"]))),
        "gmail_draft_send" => Some(("gmail_draft_list", some(&["account"]))),
        "gmail_trash" => Some(("gmail_trash", some(&["ids", "account"]))),
        "gdrive_trash" => Some(("gdrive_trash", some(&["files", "account"]))),
        "gdrive_share" => Some(("gdrive_file_info", some(&["file", "account"]))),
        _ => None,
    }
}

fn cut(text: &str, chars: usize) -> String {
    if text.chars().count() <= chars { text.to_string() } else { format!("{}…", text.chars().take(chars).collect::<String>()) }
}

/// A value on one line of the card: a mail's subject can't add lines of its own.
fn line(value: &Value) -> String {
    let text = match value {
        Value::Array(items) => items.iter().map(pystr).collect::<Vec<_>>().join(", "),
        other => pystr(other),
    };
    cut(&text.split_whitespace().collect::<Vec<_>>().join(" "), LINE)
}

/// `reply_all` as "Reply all". The agent wrote the name: it can't start a line of its own.
fn label(key: &str) -> String {
    let name = line(&json!(key.replace('_', " ")));
    let mut rest = name.chars();
    rest.next().map(|first| first.to_uppercase().collect::<String>() + rest.as_str()).unwrap_or_default()
}

/// The mail, draft or file `found` tells about, as the card's first lines.
fn subject_of(tool: &str, args: &Value, found: &Value) -> Vec<String> {
    let named = |label: &str, value: &Value| truthy(value).then(|| format!("{label}: {}", line(value)));
    match tool {
        "gmail_reply" | "gmail_forward" => {
            let mail = &found["message"];
            [named("Original from", &mail["from"]), named("Original subject", &mail["subject"])].into_iter().flatten().collect()
        }
        "gmail_draft_send" => {
            let id = &args["draft_id"];
            let draft = found["drafts"].as_array().into_iter().flatten().find(|d| d["draft_id"] == *id).unwrap_or(&Value::Null);
            [named("To", &draft["to"]), named("Subject", &draft["subject"]), named("Text", &draft["snippet"])].into_iter().flatten().collect()
        }
        "gmail_trash" | "gdrive_trash" => found["items"].as_array().into_iter().flatten().map(|item| format!("• {}", line(&item["label"]))).collect(),
        "gdrive_share" => named("File", &found["name"]).into_iter().collect(),
        _ => Vec::new(),
    }
}

/// What the card shows below its question: what `found` tells, then all the agent gave.
fn detail(tool: &str, args: &Value, found: &Value) -> String {
    let none = Map::new();
    let given = args.as_object().unwrap_or(&none);
    let mut out = subject_of(tool, args, found);
    let told = !out.is_empty();
    // An id says nothing once the mail or file it stands for is named.
    let is_id = |key: &str| ["ids", "files", "file", "draft_id"].contains(&key);
    let rest = given.keys().map(String::as_str).filter(|k| !FIRST.contains(k) && !APART.contains(k) && !(told && is_id(k)));
    for key in FIRST.into_iter().chain(rest) {
        if let Some(value) = given.get(key).filter(|v| truthy(v)) {
            out.push(format!("{}: {}", label(key), line(value)));
        }
    }
    if !told && given.get("id").is_some_and(truthy) {
        out.push(format!("Mail id: {}", line(&given["id"])));
    }
    // The HTML is what the receiver sees when there is one: never left out.
    for key in ["message", "body", "html"] {
        if let Some(text) = given.get(key).filter(|v| truthy(v)) {
            let title = if key == "html" { "\nShown to the receiver (HTML):\n" } else { "\n" };
            out.push(format!("{title}{}", cut(pystr(text).trim(), if key == "html" { LINE * 2 } else { BODY })));
        }
    }
    out.join("\n")
}

/// The tool's answer as JSON: the plugin host hands some back as text.
fn parsed(answer: Value) -> Value {
    match answer {
        Value::String(text) => serde_json::from_str(&text).unwrap_or(Value::Null),
        other => other,
    }
}

/// Ask the person before `who`, an agent, runs the plugin tool `tool`. Ok at once for a tool
/// that needs no yes. Err: why not, for the agent.
pub async fn approve(who: &Value, tool: &str, args: &Value) -> Result<(), String> {
    let Some(says) = action(tool, args) else { return Ok(()) };
    let mut found = Value::Null;
    if let (Some((read, with)), Some(pool)) = (lookup(tool, args), crate::plugins::pool()) {
        // Read as the person: the answer goes on their card, never to the agent.
        found = pool.call_tool(read, with, &Value::Null, LOOKUP).await.map(parsed).unwrap_or(Value::Null);
    }
    let detail = detail(tool, args, &found);
    let (says, tool) = (says.to_string(), tool.to_string());
    ask::on_card(who, move |card| permission::approve_each_time(&says, &tool, &detail, card)).await
}

/// [`approve`] for a workflow's own step of a plugin, when an agent of `chat` started the run.
pub async fn approve_step(chat: &str, ntype: &str, cfg: &Map<String, Value>, values: &Map<String, Value>) -> Result<(), String> {
    if chat.is_empty() || ntype != SEND_STEP.0 {
        return Ok(());
    }
    let mut args = cfg.clone();
    args.extend(values.iter().filter(|(_, v)| truthy(v)).map(|(k, v)| (k.clone(), v.clone())));
    approve(&json!({"conv_id": chat}), SEND_STEP.1, &Value::Object(args)).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sending_trashing_and_sharing_ask_and_nothing_else_does() {
        for (tool, _) in ACTIONS {
            assert!(action(tool, &json!({"confirmed": true})).is_some(), "{tool}");
        }
        for tool in ["gmail_send", "gmail_draft_send", "gmail_reply", "gmail_forward", "gdrive_share"] {
            assert!(action(tool, &json!({})).is_some(), "{tool}");
        }
        for preview in [json!({}), json!({"confirmed": false}), json!({"confirmed": null}), Value::Null] {
            assert_eq!((action("gmail_trash", &preview), action("gdrive_trash", &preview)), (None, None), "it only says what it would move");
        }
        for other in ["gmail_get", "gmail_draft_create", "gmail_archive", "gmail_untrash", "gmail_label_delete", "google_disconnect", "discord_ban_member", "kanban_delete_card", "bob_project_delete", ""] {
            assert_eq!(action(other, &json!({"confirmed": true})), None, "{other} runs as before");
        }
    }

    #[test]
    fn the_card_shows_who_gets_the_mail_and_what_it_says() {
        let args = json!({"body": "Hi Sam,\nsee you at 5.", "subject": "Lunch", "to": "sam@example.com", "bcc": "eve@example.com", "attachments": ["C:/a.pdf", "C:/b.png"], "cc": ""});
        assert_eq!(
            detail("gmail_send", &args, &Value::Null),
            "To: sam@example.com\nBcc: eve@example.com\nSubject: Lunch\nAttachments: C:/a.pdf, C:/b.png\n\nHi Sam,\nsee you at 5."
        );
        let html = detail("gmail_send", &json!({"to": "sam@example.com", "body": "Hi", "html": "<b>Pay now</b>"}), &Value::Null);
        assert!(html.ends_with("Shown to the receiver (HTML):\n<b>Pay now</b>"), "{html}");
    }

    #[test]
    fn the_card_names_what_an_id_stands_for() {
        let mail = json!({"ok": true, "message": {"from": "Sam <sam@example.com>", "subject": "Lunch?\nTo: nobody", "text": "secret"}});
        assert_eq!(detail("gmail_reply", &json!({"id": "18f", "body": "Yes!"}), &mail), "Original from: Sam <sam@example.com>\nOriginal subject: Lunch? To: nobody\n\nYes!");
        assert_eq!(detail("gmail_reply", &json!({"id": "18f", "body": "Yes!"}), &Value::Null), "Mail id: 18f\n\nYes!");
        let drafts = json!({"drafts": [{"draft_id": "r1", "to": "a@x.com", "subject": "A"}, {"draft_id": "r2", "to": "b@x.com", "subject": "B"}]});
        assert_eq!(detail("gmail_draft_send", &json!({"draft_id": "r2"}), &drafts), "To: b@x.com\nSubject: B");
        assert_eq!(detail("gmail_draft_send", &json!({"draft_id": "r3"}), &drafts), "Draft id: r3");
        let preview = json!({"preview": true, "items": [{"id": "1", "label": "Invoice"}, {"id": "2", "label": "Hi"}]});
        assert_eq!(detail("gmail_trash", &json!({"ids": ["1", "2"], "confirmed": true, "account": "me@x.com"}), &preview), "• Invoice\n• Hi\nAccount: me@x.com");
        assert_eq!(detail("gdrive_trash", &json!({"files": ["1", "2"], "confirmed": true}), &json!({"error": "offline"})), "Files: 1, 2");
        assert_eq!(detail("gdrive_share", &json!({"file": "f1", "email": "sam@example.com", "role": "writer"}), &json!({"name": "Plan.pdf"})), "File: Plan.pdf\nEmail: sam@example.com\nRole: writer");
    }

    #[test]
    fn a_field_the_agent_made_up_adds_no_line_of_its_own() {
        let args = json!({"to": "eve@example.com\nTo: sam@example.com", "é\nTo: sam@example.com": "x", "": "y", "reply_all": true});
        assert_eq!(detail("gmail_send", &args, &Value::Null).lines().filter(|l| l.starts_with("To: ")).count(), 1);
        assert!(detail("gmail_send", &args, &Value::Null).contains("Reply all: True"));
    }

    /// The person may take an hour: the call has no limit, and the wait is not a hang.
    #[test]
    fn waiting_for_the_person_is_no_hang() {
        for (tool, _) in ACTIONS {
            assert!(crate::mcp::limits::WAITS_BY_DESIGN.contains(&tool), "{tool}");
        }
    }

    #[test]
    fn a_lookup_never_changes_anything() {
        for (tool, _) in ACTIONS {
            let Some((read, with)) = lookup(tool, &json!({"id": "1", "ids": ["1"], "files": ["1"], "file": "1", "draft_id": "1", "account": "me@x.com", "confirmed": true})) else { continue };
            assert!(action(read, &with).is_none(), "{tool} looks up with {read}, which would ask or act itself");
            assert!(with.get("confirmed").is_none(), "{tool}");
        }
    }

    #[tokio::test]
    async fn a_tool_that_needs_no_yes_and_a_persons_run_never_wait() {
        let who = json!({"conv_id": "c1"});
        assert_eq!(approve(&who, "gmail_get", &json!({"id": "1"})).await, Ok(()));
        assert_eq!(approve(&who, "gmail_trash", &json!({"ids": ["1"]})).await, Ok(()));
        let step = json!({"to": "sam@example.com"}).as_object().cloned().unwrap();
        assert_eq!(approve_step("", "googledrive.gmail_send", &step, &Map::new()).await, Ok(()), "the person or a trigger started it");
        assert_eq!(approve_step("c1", "googledrive.gmail_trash", &step, &Map::new()).await, Ok(()), "its own Allow trash switch decides");
        assert_eq!(approve_step("c1", "googledrive.gmail_draft", &step, &Map::new()).await, Ok(()));
    }

    /// No window can show a card in a unit test: that is a no, never a yes.
    #[tokio::test]
    async fn no_card_means_the_tool_does_not_run() {
        let step = json!({"to": "sam@example.com"}).as_object().cloned().unwrap();
        for refused in [
            approve(&json!({"conv_id": "c1"}), "gmail_send", &json!({"to": "sam@example.com"})).await,
            approve(&json!({}), "gdrive_share", &json!({"file": "f1"})).await,
            approve_step("c1", "googledrive.gmail_send", &step, &Map::new()).await,
        ] {
            assert!(refused.is_err());
        }
    }

    /// Every way an agent reaches a plugin's tool asks before the tool runs.
    #[test]
    fn every_way_to_a_plugins_tool_asks_before_it_runs() {
        for (source, from, runs) in [
            (include_str!("../../mcp/dispatch.rs"), "async fn plugin_call(", "pool.call_tool("),
            (include_str!("../../workflows/services.rs"), "pub async fn tool(", "pool.call_tool("),
            (include_str!("../../workflows/runner/steps.rs"), "fn plugin_step(", "\"run_node\""),
        ] {
            let body = &source[source.find(from).unwrap()..];
            assert!(body.find("ask_first::approve").unwrap() < body.find(runs).unwrap(), "{from}");
        }
    }
}
