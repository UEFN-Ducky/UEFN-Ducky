//! Why an editor call ran out of time (`call_limits.stall_reason`): a UEFN popup holds it,
//! UEFN is busy, or nothing says. Looked at once, after a call has waited its whole limit:
//! nothing here polls UEFN, and the call's work in the editor goes on.

use std::time::Duration;

use serde_json::{json, Value};

use super::limits;
use crate::app_services::uefn_events;
use crate::bridge::listener::{listener, BridgeError};
use crate::store::pyjson::pystr;
use crate::tools_window::{guard, popups::hwnd_of};

/// How long finding out may take (the window list, the listener's health, one ping).
const LOOK: Duration = Duration::from_secs(10);
/// How long the ping waits for the listener's turn before the editor counts as busy.
const PING: Duration = Duration::from_secs(5);
/// A command that has sat inside a window it opened this long is held by that window.
const IN_WINDOW_S: f64 = 3.0;

/// What holds the editor.
enum Held {
    /// A popup that disabled the editor's main window.
    Popup { hwnd: i64, title: String },
    /// UEFN's own dialogs leave the main window enabled: the listener says which command of
    /// Ducky's sits inside one, and for how long.
    Window { command: String, seconds: f64 },
    Busy,
    Unknown,
}

async fn look() -> Held {
    let up = tokio::task::spawn_blocking(guard::popups).await.unwrap_or_default();
    if let Some(popup) = up.iter().find(|popup| popup.get("blocking") == Some(&json!(true))) {
        return Held::Popup { hwnd: hwnd_of(popup), title: popup.get("title").map(pystr).unwrap_or_default() };
    }
    let health = listener().health(0.5).await.unwrap_or_default();
    let seconds = health["in_window_sec"].as_f64().unwrap_or(0.0);
    if seconds >= IN_WINDOW_S {
        return Held::Window { command: health["current_command"].as_str().unwrap_or_default().to_string(), seconds };
    }
    match tokio::time::timeout(PING, listener().send("", "ping", &json!({}), PING.as_secs_f64())).await {
        // No listener says nothing about the editor: a PC may use Epic's MCP alone.
        Ok(Ok(_) | Err(BridgeError::Offline(_))) => Held::Unknown,
        _ => Held::Busy,
    }
}

/// The answer an agent gets for `held`: the reason and its next step.
fn said(op: &str, limit: f64, held: &Held) -> Value {
    const PRESS: &str = "call uefn_popups, then uefn_popup_press(hwnd, n).";
    match held {
        Held::Popup { hwnd, title } => {
            json!({"ok": false, "reason": "popup", "hwnd": format!("{hwnd:#x}"), "title": title, "message": format!("{op} is held by a UEFN popup: {PRESS}")})
        }
        Held::Window { command, seconds } => {
            let what = if command.is_empty() { "an editor command".to_string() } else { format!("`{command}`") };
            json!({"ok": false, "reason": "popup", "command": command,
                   "message": format!("{op} waits behind {what}, which has sat inside a UEFN window for {seconds:.0} s. Do not wait: {PRESS}")})
        }
        Held::Busy => json!({"ok": false, "reason": "editor_busy", "message": format!(
            "{op} did not answer in {limit:.0} s and UEFN's game thread is busy: its work goes on. Call uefn_popups first; if none is up, wait, then \
             check its result before calling again."
        )}),
        Held::Unknown => json!({"ok": false, "reason": "no_answer", "message": limits::no_answer_message(op, limit)}),
    }
}

/// `{ok: false, reason: popup | editor_busy | no_answer, message, ...}` for `op`, which has not
/// answered within `limit` seconds.
pub async fn stall_reason(op: &str, limit: f64) -> Value {
    // A test never looks at the UEFN open on this PC.
    let tested = cfg!(test) || std::env::var_os("DUCKY_TESTS_ISOLATED_APPDATA").is_some();
    let held = if tested { Held::Unknown } else { tokio::time::timeout(LOOK, look()).await.unwrap_or(Held::Unknown) };
    if let Held::Popup { title: window, .. } | Held::Window { command: window, .. } = &held {
        uefn_events::send(uefn_events::popup(window, "call"));
    }
    let mut out = said(op, limit, &held);
    // A push to the play session holds UEFN for minutes: named, so nobody looks for a fault.
    if let Some(running) = super::pushes::running_line().filter(|_| out["reason"] != "popup") {
        out["message"] = json!(format!("{} {running}", pystr(&out["message"])));
    }
    out
}

/// `call_limits.timed_out_message`: what an agent hears when a call is no longer waited for.
/// An editor call says what holds it.
pub async fn timed_out_message(inner: &str, limit: f64) -> String {
    if limits::drives_the_editor(inner) {
        return pystr(&stall_reason(inner, limit).await["message"]);
    }
    limits::timed_out_message(inner, limit)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_agent_hears_what_holds_its_call_and_the_next_step() {
        let popup = said("unreal__call_tool", 120.0, &Held::Popup { hwnd: 0x2a, title: "Unable to Refresh".into() });
        assert_eq!((&popup["reason"], &popup["hwnd"], &popup["title"]), (&json!("popup"), &json!("0x2a"), &json!("Unable to Refresh")));
        assert_eq!(popup["message"], "unreal__call_tool is held by a UEFN popup: call uefn_popups, then uefn_popup_press(hwnd, n).");
        let window = said("unreal__call_tool", 120.0, &Held::Window { command: "import_asset".into(), seconds: 64.4 });
        assert!(pystr(&window["message"]).contains("waits behind `import_asset`, which has sat inside a UEFN window for 64 s"), "{window}");
        let busy = said("execute_python", 300.0, &Held::Busy);
        assert!(busy["reason"] == "editor_busy" && pystr(&busy["message"]).contains("did not answer in 300 s and UEFN's game thread is busy"));
        let unknown = said("unreal__call_tool", 120.0, &Held::Unknown);
        assert_eq!((&unknown["reason"], pystr(&unknown["message"])), (&json!("no_answer"), limits::no_answer_message("unreal__call_tool", 120.0)));
        for held in [popup, busy, unknown] {
            assert!(crate::api::usage::knows("epic.deadline", "reason", &pystr(&held["reason"])), "{held} is counted by its reason");
        }
    }
}
