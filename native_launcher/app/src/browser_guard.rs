//! What a page in the Browser may load and reach: http(s) and about: only and never Ducky's
//! own UI, no host objects or web messages, no saved passwords or autofill ([`lock_down`]);
//! and the one DevTools channel Ducky's own backend has to a page ([`devtools`]).
//!
//! A child of `browser_pane.rs`, which holds the panes.

use serde_json::{json, Value};
use webview2_com::Microsoft::Web::WebView2::Win32::*;
use webview2_com::{AddScriptToExecuteOnDocumentCreatedCompletedHandler, CallDevToolsProtocolMethodCompletedHandler};
use windows::core::{w, Interface, HSTRING};

use super::url_parts;

pub(super) const SELF_EMBED: &str = "Cannot navigate to the app's own UI (self-embed blocked)";
const VITE_PORT: u16 = 5173;

/// `url` is Ducky's own UI (`ui_port`, or the Vite dev server): a pane showing it would
/// show the app inside itself.
pub(super) fn is_app_ui_url(url: &str, ui_port: u16) -> bool {
    match url_parts(url) {
        Some((_, host, port)) => {
            matches!(host.as_str(), "127.0.0.1" | "localhost" | "::1") && (port == ui_port || port == VITE_PORT)
        }
        None => false,
    }
}

/// Only http(s) and about:, never Ducky's own UI: a hostile page can't reach local content.
pub(super) fn is_allowed_url(url: &str, ui_port: u16) -> bool {
    let low = url.trim().to_ascii_lowercase();
    (low.starts_with("http://") || low.starts_with("https://") || low.starts_with("about:")) && !is_app_ui_url(url, ui_port)
}

/// What every page gets, before its first document: no path into Ducky, nothing filled in or
/// saved, SmartScreen on.
pub(super) unsafe fn lock_down(webview: &ICoreWebView2) -> windows::core::Result<()> {
    let settings = webview.Settings()?;
    settings.SetAreHostObjectsAllowed(false)?;
    settings.SetIsWebMessageEnabled(false)?;
    // WebView2 gives this page chrome.webview too, so a Ducky page shown here (a sandbox test
    // copy) took itself for the desktop window and waited forever for its bridge (Dec 13 2026).
    let marked = AddScriptToExecuteOnDocumentCreatedCompletedHandler::create(Box::new(|_, _| Ok(())));
    let _ = webview.AddScriptToExecuteOnDocumentCreated(w!("window.__duckyBrowserTab = true;"), &marked);
    if let Ok(s4) = settings.cast::<ICoreWebView2Settings4>() {
        let _ = s4.SetIsPasswordAutosaveEnabled(false);
        let _ = s4.SetIsGeneralAutofillEnabled(false);
    }
    if let Ok(s8) = settings.cast::<ICoreWebView2Settings8>() {
        let _ = s8.SetIsReputationCheckingRequired(true);
    }
    Ok(())
}

/// One DevTools method on the pane's page (`{method, params}`), over the control's own
/// channel, so remote debugging stays off. The caller (`launcher_panes.py`) lets only fixed
/// methods through, on pages agents may use. None: answered when the page has.
pub(super) fn devtools(call_id: &str, wv: &ICoreWebView2, arg: Option<&Value>) -> Option<Value> {
    let method = arg.and_then(|a| a.get("method")).and_then(Value::as_str).unwrap_or_default();
    if method.is_empty() {
        return Some(json!({"ok": false, "error": "devtools needs {method, params}"}));
    }
    let params = arg.and_then(|a| a.get("params")).filter(|p| p.is_object()).map_or_else(|| "{}".to_string(), |p| p.to_string());
    let key = call_id.to_string();
    let done = CallDevToolsProtocolMethodCompletedHandler::create(Box::new(move |res: windows::core::Result<()>, reply: String| {
        let answer = match res {
            Err(e) => json!({"ok": false, "error": e.message()}),
            Ok(()) => match serde_json::from_str::<Value>(&reply) {
                Ok(v) if v.is_object() => json!({"ok": true, "reply": v}),
                _ => json!({"ok": false, "error": "the page sent back something that isn't JSON"}),
            },
        };
        super::super::answer(&key, Ok(answer));
        Ok(())
    }));
    match unsafe { wv.CallDevToolsProtocolMethod(&HSTRING::from(method), &HSTRING::from(params), &done) } {
        Ok(()) => None,
        Err(e) => Some(json!({"ok": false, "error": format!("could not start {method}: {}", e.message())})),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ducky_own_ui_is_never_shown_in_a_pane() {
        assert!(is_app_ui_url("http://127.0.0.1:4199/", 4199));
        assert!(is_app_ui_url("http://localhost:5173/x", 4199));
        assert!(is_app_ui_url("http://[::1]:4199", 4199));
        assert!(is_app_ui_url("http://user@LOCALHOST:4199", 4199));
        assert!(!is_app_ui_url("http://127.0.0.1:8080/", 4199));
        assert!(!is_app_ui_url("https://example.com:4199/", 4199));
        assert!(!is_app_ui_url("http://127.0.0.1:99999/", 4199));
        assert!(!is_app_ui_url("about:blank", 4199));
        assert!(is_app_ui_url("http://127.0.0.1/", 80));
    }

    #[test]
    fn only_web_and_about_pages_are_allowed() {
        assert!(is_allowed_url("https://example.com", 4199));
        assert!(is_allowed_url("about:blank", 4199));
        assert!(!is_allowed_url("file:///C:/x", 4199));
        assert!(!is_allowed_url("javascript:alert(1)", 4199));
        assert!(!is_allowed_url("http://localhost:4199/", 4199));
    }
}
