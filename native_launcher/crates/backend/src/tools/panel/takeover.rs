//! Before an agent takes the person's screen (a Show me, a tour) or their mouse and keyboard (a
//! click in UEFN, a popup's button, a step in Fortnite), a card in the chat asks if that is OK,
//! always and also with "Allow everything". While it has them the monitor glows ([`glow`]), so
//! everyone sees the computer is taken.
//!
//! One yes holds for the turn it was given in and for that kind only: a yes to a Show me is none
//! to the mouse. A no holds as long. No card, a stop or an answer that is neither is no yes.
//!
//! Asked where an agent's call comes in (`mcp::server`, `mcp::dispatch`), never for the person's
//! own Show me button or a workflow they or a trigger started.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};

use crate::agent::turn::state::RUNS;
use crate::api::Api;
use crate::store::pyjson::{pystr, truthy};
use crate::tools::core::{arg_bool, arg_int, arg_str, text, tool_json};
use crate::tools::panel::{ask, ui};
use crate::tools::Called;
use crate::workflows::grants;

/// The card's question: only the person answers it (`ask::person_only`).
pub const QUESTION_ID: &str = "screen_takeover";
const YES: &str = "ok";
const NO: &str = "deny";
/// An agent outside Ducky has no turn Ducky knows: its answer holds this long.
const NO_TURN: Duration = Duration::from_secs(600);

/// What is taken.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Takes {
    Screen,
    Mouse,
}

/// The tools that show something on the person's screen.
const SCREEN: [&str; 4] = ["ducky_ui_show", "ducky_walkthrough_run", "tour_workflow", "show_workflow"];
/// The tools that use the real mouse or keyboard, and what the card says they do.
const MOUSE: [(&str, &str); 6] = [
    ("uefn_window_click", "click in UEFN"),
    ("uefn_window_key", "press a key in UEFN"),
    ("uefn_popup_press", "press a button in a UEFN popup"),
    ("dismiss_uefn_modal", "answer UEFN's Save window"),
    ("ducky_app_popup_press", "press a button in another program's popup"),
    ("fortnite_client_move", "move your player in Fortnite"),
];

/// Every tool that may wait for this card (`mcp::limits` gives them no time limit).
pub const TOOLS: [&str; 11] = [
    "ducky_ui_show", "ducky_walkthrough_run", "tour_workflow", "show_workflow", "uefn_window_click", "uefn_window_key",
    "uefn_popup_press", "dismiss_uefn_modal", "ducky_app_popup_press", "fortnite_client_move", "ducky_app_popups",
];

fn cut(text: &str) -> String {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.chars().count() <= 80 { text } else { format!("{}…", text.chars().take(79).collect::<String>()) }
}

/// The first title the person would read: the call's own, else its first step's.
fn shown_title(args: &Value) -> String {
    let of = |v: &Value| ["title", "body", "label", "note"].iter().map(|k| arg_str(v, k)).find(|t| !t.trim().is_empty()).map(|t| cut(&t));
    of(args).or_else(|| args["steps"].as_array().and_then(|steps| steps.iter().find_map(of))).unwrap_or_default()
}

/// What this call takes and how the card asks for it; None when it takes nothing (another tool,
/// a call that is refused anyway, a look at popups that presses none).
fn takes(tool: &str, args: &Value) -> Option<(Takes, String)> {
    if SCREEN.contains(&tool) {
        if tool == "ducky_ui_show" && ui::show_refusal(args).is_some() {
            return None;
        }
        let title = shown_title(args);
        let what = match tool {
            "ducky_ui_show" | "show_workflow" => "show you",
            _ => "take you on a tour of",
        };
        let what = if title.is_empty() { "show you something".to_string() } else { format!("{what} “{title}”") };
        return Some((Takes::Screen, format!("Ducky wants to {what} on your screen. OK?")));
    }
    let does = match tool {
        "ducky_app_popups" if arg_bool(args, "press_lone_ok") => "press OK in another program's popup",
        _ => MOUSE.iter().find(|(name, _)| *name == tool)?.1,
    };
    Some((Takes::Mouse, format!("Ducky wants to use your mouse and keyboard to {does}. OK?")))
}

// ------------------------------------------------------------------ the answers of a turn

struct Said {
    turn: String,
    at: Instant,
    yes: bool,
    note: String,
}

static SAID: LazyLock<Mutex<HashMap<(String, Takes), Said>>> = LazyLock::new(Mutex::default);
type Gates = HashMap<String, Arc<tokio::sync::Mutex<()>>>;
/// One card at a time per chat: a second call waits for the first one's answer and takes it.
static GATES: LazyLock<Mutex<Gates>> = LazyLock::new(Mutex::default);

/// The answer given in this turn, if any: `Ok(())`, or why not.
fn said(chat: &str, takes: Takes, turn: &str) -> Option<Result<(), String>> {
    let mut all = SAID.lock().unwrap_or_else(PoisonError::into_inner);
    let key = (chat.to_string(), takes);
    let found = all.get(&key)?;
    if found.turn != turn || (turn.is_empty() && found.at.elapsed() > NO_TURN) {
        all.remove(&key);
        return None;
    }
    Some(if found.yes { Ok(()) } else { Err(refused(takes, &found.note)) })
}

fn keep(chat: &str, takes: Takes, turn: &str, yes: bool, note: &str) {
    let mut all = SAID.lock().unwrap_or_else(PoisonError::into_inner);
    // An answer of a turn that is over says nothing any more.
    all.retain(|(c, _), s| c == chat || s.at.elapsed() < Duration::from_secs(86_400));
    all.insert((chat.to_string(), takes), Said { turn: turn.into(), at: Instant::now(), yes, note: note.into() });
}

fn refused(takes: Takes, note: &str) -> String {
    let (what, instead) = match takes {
        Takes::Screen => ("their screen", "Tell them in the chat where it is instead; the card's Show me button is there when they want it."),
        Takes::Mouse => ("their mouse and keyboard", "Go on with what needs no mouse, and tell them what is left to press."),
    };
    let wrote = if note.is_empty() { String::new() } else { format!(" They wrote: {note}") };
    format!("The person said not now: nothing touched {what}.{wrote} Don't ask again in this answer. {instead}")
}

/// The card as the chat shows it.
fn card(takes: Takes, prompt: &str) -> (Value, &'static str) {
    let (title, yes, no) = match takes {
        Takes::Screen => ("Ducky wants your screen", "Your monitor glows while Ducky shows it. Close it whenever you like.", "Nothing moves. The Show me button stays in the chat."),
        Takes::Mouse => ("Ducky wants your mouse", "Your monitor glows while Ducky uses it. OK for the rest of this answer.", "Ducky keeps its hands off."),
    };
    let question = json!([{
        "id": QUESTION_ID, "prompt": prompt, "allow_multiple": false, "allow_free_text": true, "person_only": true,
        "options": [{"id": YES, "label": "OK, go ahead", "description": yes}, {"id": NO, "label": "Not now", "description": no}],
    }]);
    (question, title)
}

/// What the person answered: yes, or no with their words; Err when they were not asked or left.
fn read(answer: &Value) -> Result<(bool, String), String> {
    let given = &answer["answers"][QUESTION_ID];
    let picked: Vec<String> = given["selected"].as_array().into_iter().flatten().map(pystr).collect();
    let note = cut(&arg_str(given, "text"));
    if picked == [YES] {
        return Ok((true, String::new()));
    }
    if picked.iter().any(|p| p == NO) || !note.is_empty() {
        return Ok((false, note));
    }
    let why = [&answer["error"], &json!("nobody answered")].into_iter().find(|v| truthy(v)).map(pystr).unwrap_or_default();
    Err(format!("Nothing was shown or pressed: {why}"))
}

/// "Let Ducky show me things" is off: the window shows nothing by itself, so nothing is asked.
async fn shows_nothing(tool: &str) -> bool {
    let Some(api) = crate::bridge::island_host::app().filter(|_| tool == "ducky_ui_show") else { return false };
    crate::api::settings::load(api).await.is_ok_and(|s| *s.get("show_me_autoplay") == Value::Bool(false))
}

/// The person's yes for this call of `who`, an agent; at once when it needs none.
async fn approve(who: &Value, tool: &str, args: &Value) -> Result<(), String> {
    let Some((takes, prompt)) = takes(tool, args) else { return Ok(()) };
    let step = grants::in_workflow(who);
    let who = if step { grants::caller(who).await } else { who.clone() };
    if (step && who.is_null()) || shows_nothing(tool).await {
        return Ok(());
    }
    let chat = arg_str(&who, "conv_id").trim().to_string();
    let gate = Arc::clone(GATES.lock().unwrap_or_else(PoisonError::into_inner).entry(chat.clone()).or_default());
    let _one = gate.lock().await;
    let turn = RUNS.run_id(&chat).unwrap_or_default();
    if let Some(answer) = said(&chat, takes, &turn) {
        return answer;
    }
    let kept = (chat, turn);
    ask::on_card(&who, move |show| {
        let (question, title) = card(takes, &prompt);
        let (yes, note) = read(&show(question, title))?;
        keep(&kept.0, takes, &kept.1, yes, &note);
        if yes { Ok(()) } else { Err(refused(takes, &note)) }
    })
    .await
}

/// `crate::tools::run` for a call an agent makes: it asks first when the call takes the screen
/// or the mouse, and the monitor glows while it has the mouse.
pub fn run(name: &str, args: &Value, identity: &Value) -> Option<Called> {
    let work = crate::tools::run(name, args, identity)?;
    let Some((takes, _)) = takes(name, args) else { return Some(work) };
    let (name, args, who) = (name.to_string(), args.clone(), identity.clone());
    Some(Box::pin(async move {
        if let Err(why) = approve(&who, &name, &args).await {
            let shown = if takes == Takes::Screen { json!({"ok": false, "shown": false, "declined": true, "reason": why}) } else { json!({"ok": false, "declined": true, "error": why}) };
            return text(tool_json(&shown, arg_bool(&args, "pretty")));
        }
        let _glow = (takes == Takes::Mouse).then(|| MouseGlow::start(arg_int(&args, "hwnd").unwrap_or(0)));
        work.await
    }))
}

// ------------------------------------------------------------------ the glow

/// How long the window keeps the page's glow without hearing from it (it says so every 4 s).
const GLOW_MS: u64 = 10_000;
/// A press is over in a moment: the glow stays this long after it, and through the next one.
const AFTER_MS: u64 = 3_000;

/// The window's `screen_glow` event. `by`: what holds it, each its own; `ms`: how long it lasts
/// unless said again (0 = off now); `hwnd`: the window whose monitor it is (0 = Ducky's own).
fn glow_event(by: &str, ms: u64, hwnd: i64, says: &str) -> Value {
    json!({"by": by, "ms": ms, "hwnd": hwnd, "text": says})
}

fn glow(event: Value) {
    crate::launcher_event("screen_glow", event);
}

/// The glow of one mouse action, a moment longer than the action.
struct MouseGlow(i64);

impl MouseGlow {
    fn start(hwnd: i64) -> MouseGlow {
        glow(glow_event("mouse", 60_000, hwnd, "Ducky is using your mouse"));
        MouseGlow(hwnd)
    }
}

impl Drop for MouseGlow {
    fn drop(&mut self) {
        glow(glow_event("mouse", AFTER_MS, self.0, "Ducky is using your mouse"));
    }
}

/// `screen_glow(on)`: the page has the screen (a Show me, a tour). `drawn`: this system's window
/// glows around the monitor; false and the page glows at its own edge.
pub async fn screen_glow(_api: Arc<Api>, args: Map<String, Value>) -> Result<Value, String> {
    let on = args.get("on").is_some_and(truthy);
    let drawn = cfg!(windows) && crate::launcher_attached();
    if drawn {
        glow(glow_event("page", if on { GLOW_MS } else { 0 }, 0, "Ducky is showing you something"));
    }
    Ok(json!({"ok": true, "drawn": drawn}))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHOW: &str = r#"{"target": "settings.tab.audio", "title": "Audio settings"}"#;

    fn show() -> Value {
        serde_json::from_str(SHOW).unwrap()
    }

    #[test]
    fn what_takes_the_screen_or_the_mouse_asks_and_nothing_else_does() {
        for tool in SCREEN {
            assert_eq!(takes(tool, &show()).map(|(t, _)| t), Some(Takes::Screen), "{tool}");
        }
        for (tool, _) in MOUSE {
            assert_eq!(takes(tool, &json!({})).map(|(t, _)| t), Some(Takes::Mouse), "{tool}");
        }
        assert!(takes("ducky_app_popups", &json!({"press_lone_ok": true})).is_some());
        for tool in ["ducky_app_popups", "uefn_popups", "uefn_window_capture", "uefn_window_list", "ducky_ui_list_targets", "ducky_ui_navigate", "fortnite_client_capture", "workspace_read_file"] {
            assert_eq!(takes(tool, &show()), None, "{tool}");
        }
        // A call that is refused anyway asks nobody.
        assert_eq!(takes("ducky_ui_show", &json!({"title": "Nothing to point at"})), None);
        assert_eq!(takes("ducky_ui_show", &json!({"target": "x"})), None);
    }

    #[test]
    fn every_tool_that_may_ask_waits_as_long_as_the_person_needs() {
        let asks: Vec<&str> = SCREEN.into_iter().chain(MOUSE.into_iter().map(|(name, _)| name)).chain(["ducky_app_popups"]).collect();
        assert!(asks.iter().all(|tool| TOOLS.contains(tool)) && asks.len() == TOOLS.len());
        for tool in TOOLS {
            assert!(crate::mcp::limits::WAITS_BY_DESIGN.contains(&tool), "{tool}");
        }
        assert!(ask::person_only(&json!({"id": QUESTION_ID})));
    }

    #[test]
    fn the_card_says_what_it_is_about() {
        let says = |tool: &str, args: Value| takes(tool, &args).unwrap().1;
        assert_eq!(says("ducky_ui_show", show()), "Ducky wants to show you “Audio settings” on your screen. OK?");
        assert_eq!(says("ducky_ui_show", json!({"steps": [{"target": "a", "title": "1. Install\nit"}]})), "Ducky wants to show you “1. Install it” on your screen. OK?");
        assert_eq!(says("uefn_window_click", json!({"hwnd": 5})), "Ducky wants to use your mouse and keyboard to click in UEFN. OK?");
        let (question, title) = card(Takes::Mouse, "OK?");
        let cleaned = ask::normalize(&question).unwrap();
        assert_eq!((title, cleaned[0]["options"].as_array().unwrap().len()), ("Ducky wants your mouse", 2));
        assert!(ask::person_only(&cleaned[0]));
    }

    #[test]
    fn only_the_yes_is_a_yes() {
        let picked = |ids: &[&str], text: &str| json!({"ok": true, "answers": {QUESTION_ID: {"selected": ids, "text": text}}});
        assert_eq!(read(&picked(&["ok"], "")), Ok((true, String::new())));
        assert_eq!(read(&picked(&["deny"], "")), Ok((false, String::new())));
        assert_eq!(read(&picked(&["ok", "deny"], "")), Ok((false, String::new())));
        assert_eq!(read(&picked(&[], "tell me here")), Ok((false, "tell me here".into())));
        for none in [json!({"error": "panel not open"}), json!({"ok": false, "stopped": true, "error": "Stopped by the person."}), picked(&[], ""), Value::Null] {
            assert!(read(&none).is_err(), "{none}");
        }
    }

    #[test]
    fn an_answer_holds_for_its_turn_and_its_kind() {
        let chat = "takeover-turn";
        keep(chat, Takes::Screen, "run-1", true, "");
        assert_eq!(said(chat, Takes::Screen, "run-1"), Some(Ok(())));
        assert_eq!(said(chat, Takes::Mouse, "run-1"), None, "a yes to a Show me is none to the mouse");
        assert_eq!(said(chat, Takes::Screen, "run-2"), None, "the next answer asks again");
        keep(chat, Takes::Mouse, "run-2", false, "later");
        let no = said(chat, Takes::Mouse, "run-2").unwrap().unwrap_err();
        assert!(no.contains("said not now") && no.contains("They wrote: later"), "{no}");
    }

    /// No window can show a card in a unit test: that is a no, never a yes.
    #[tokio::test]
    async fn no_card_means_nothing_is_taken() {
        let click = run("uefn_window_click", &json!({"hwnd": 1, "nx": 0.5, "ny": 0.5}), &json!({"conv_id": "takeover-none"})).unwrap().await;
        let said: Value = serde_json::from_str(click["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!((&said["ok"], &said["declined"]), (&json!(false), &json!(true)));
        let shown = run("ducky_ui_show", &show(), &json!({"conv_id": "takeover-none"})).unwrap().await;
        assert!(shown["content"][0]["text"].as_str().unwrap().contains("\"shown\":false"), "{shown}");
    }

    /// Every door an agent's call comes through asks.
    #[test]
    fn both_doors_ask() {
        for (source, from) in [(include_str!("../../mcp/server.rs"), "async fn call_here("), (include_str!("../../mcp/dispatch.rs"), "async fn call_with(")] {
            let body = &source[source.find(from).unwrap()..];
            assert!(body.contains("takeover::run(") && !body[..body.find("takeover::run(").unwrap()].contains("crate::tools::run("), "{from}");
        }
    }

    #[test]
    fn a_glow_says_who_holds_it_and_how_long() {
        assert_eq!(glow_event("page", 0, 0, ""), json!({"by": "page", "ms": 0, "hwnd": 0, "text": ""}));
        const { assert!(GLOW_MS > 2 * 4_000, "the page says it every 4 s (screenGlow.ts)") };
    }
}
