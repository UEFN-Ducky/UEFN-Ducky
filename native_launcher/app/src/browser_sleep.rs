//! Whether a page in a background tab may be put to sleep (unloaded until its tab is shown
//! again). Never one the person or an agent still needs: a half-written post, a call, music.
//!
//! A child of `browser_pane.rs`, which holds the panes.

use std::cell::RefCell;
use std::collections::HashSet;
use std::time::Duration;

use serde_json::{json, Value};
use webview2_com::Microsoft::Web::WebView2::Win32::*;
use windows::core::Interface;

use super::{read_bool, session, with};

/// A page that hasn't answered by then is busy (a long script, a frozen tab): it stays.
const PAGE_WAIT: Duration = Duration::from_secs(2);

pub(super) const ON_SCREEN: &str = "It's on screen.";
pub(super) const AGENT: &str = "An agent is using it.";
pub(super) const PRIVATE: &str = "It's a private page: it would forget its logins.";
pub(super) const LOADING: &str = "It's still loading.";
pub(super) const SOUND: &str = "It's playing sound.";
pub(super) const TYPED: &str = "You typed something in it.";
pub(super) const ASKS: &str = "It asks before you leave it.";
pub(super) const MEDIA: &str = "It uses the camera or microphone.";
pub(super) const NO_ANSWER: &str = "It didn't answer.";

/// One fixed check in the page. Through DevTools rather than `ExecuteScript`: only there does
/// a promise get awaited (the permission check) and `getEventListeners` exist, the one way to
/// see a `beforeunload` handler added with `addEventListener`. A live camera track has no
/// trace a script can find, so a camera or microphone this site is allowed counts as in use.
const CHECK: &str = r#"(async () => {
  const docs = [document];
  for (const f of document.querySelectorAll('iframe')) { try { if (f.contentDocument) docs.push(f.contentDocument); } catch (e) {} }
  const changed = e => {
    if (e.disabled) return false;
    if (e.tagName === 'SELECT') {
      if (e.multiple) return [...e.options].some(o => o.selected !== o.defaultSelected);
      const first = [...e.options].findIndex(o => o.defaultSelected);
      return e.selectedIndex !== (first >= 0 ? first : e.size > 1 ? -1 : 0);
    }
    if (e.type === 'checkbox' || e.type === 'radio') return e.checked !== e.defaultChecked;
    if (e.type === 'file') return e.files.length > 0;
    return e.value !== e.defaultValue;
  };
  for (const d of docs) {
    if ([...d.querySelectorAll('input,textarea,select')].some(changed)) return 'typed';
    const a = d.activeElement;
    if (a && (a.isContentEditable || d.designMode === 'on') && a.textContent.trim()) return 'typed';
    if ([...d.querySelectorAll('video,audio')].some(m => m.srcObject && m.srcObject.active)) return 'media';
  }
  const leave = typeof getEventListeners === 'function' ? getEventListeners(window).beforeunload || [] : [];
  if (window.onbeforeunload || leave.length) return 'asks';
  for (const name of ['camera', 'microphone']) {
    try { if ((await navigator.permissions.query({ name })).state === 'granted') return 'media'; } catch (e) {}
  }
  return '';
})()"#;

thread_local! {
    /// Calls the page hasn't answered yet: the page's answer or the time limit, whichever
    /// comes first, answers the call.
    static WAITING: RefCell<HashSet<String>> = RefCell::default();
}

fn verdict(busy: Option<&str>) -> Value {
    json!({"ok": true, "sleep": busy.is_none(), "why": busy.unwrap_or("")})
}

/// Why the page must stay, as far as the app alone can tell.
fn app_says(shown: bool, behind: bool, private: bool, loading: bool) -> Option<&'static str> {
    let reasons = [(shown, ON_SCREEN), (behind, AGENT), (private, PRIVATE), (loading, LOADING)];
    reasons.into_iter().find_map(|(yes, why)| yes.then_some(why))
}

/// `{ok, sleep, why}`: may `pane_id` be put to sleep now? None: answered once the page has.
pub(super) fn can_sleep(call_id: &str, pane_id: &str) -> Option<Value> {
    let found = with(|p| {
        let x = p.get(pane_id)?;
        let busy = app_says(x.shown(), x.behind(), x.private, x.loading || !x.ready || x.webview.is_none());
        Some((busy, x.webview.clone()))
    });
    let Some((busy, page)) = found else {
        return Some(json!({"ok": false, "error": "pane not open"}));
    };
    let Some(page) = page.filter(|_| busy.is_none()) else {
        return Some(verdict(busy));
    };
    let sound = page.cast::<ICoreWebView2_8>().is_ok_and(|w8| read_bool(|b| unsafe { w8.IsDocumentPlayingAudio(b) }));
    if sound {
        return Some(verdict(Some(SOUND)));
    }
    ask_page(call_id, &page);
    None
}

fn ask_page(call_id: &str, page: &ICoreWebView2) {
    WAITING.with(|w| w.borrow_mut().insert(call_id.to_string()));
    let params = json!({"expression": CHECK, "awaitPromise": true, "returnByValue": true, "includeCommandLineAPI": true});
    let key = call_id.to_string();
    session::ask(page, "Runtime.evaluate", params, move |reply| finish(&key, page_says(&reply.unwrap_or_default())));
    let (key, wake) = (call_id.to_string(), super::super::wake_hwnd());
    std::thread::spawn(move || {
        std::thread::sleep(PAGE_WAIT);
        super::super::capture::on_ui_from(wake, move || finish(&key, Some(NO_ANSWER)));
    });
}

fn finish(key: &str, busy: Option<&'static str>) {
    if WAITING.with(|w| w.borrow_mut().remove(key)) {
        super::super::answer(key, Ok(verdict(busy)));
    }
}

/// What [`CHECK`] found, from the DevTools reply. Anything unexpected keeps the page.
fn page_says(reply: &Value) -> Option<&'static str> {
    if reply.get("exceptionDetails").is_some() {
        return Some(NO_ANSWER);
    }
    match reply["result"]["value"].as_str() {
        Some("") => None,
        Some("typed") => Some(TYPED),
        Some("asks") => Some(ASKS),
        Some("media") => Some(MEDIA),
        _ => Some(NO_ANSWER),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_app_keeps_what_it_can_see_is_needed() {
        assert_eq!(app_says(true, true, true, true), Some(ON_SCREEN));
        assert_eq!(app_says(false, true, false, false), Some(AGENT));
        assert_eq!(app_says(false, false, true, false), Some(PRIVATE));
        assert_eq!(app_says(false, false, false, true), Some(LOADING));
        assert_eq!(app_says(false, false, false, false), None);
    }

    #[test]
    fn only_a_page_that_says_nothing_may_sleep() {
        let said = |value: &str| page_says(&json!({"result": {"type": "string", "value": value}}));
        assert_eq!([said(""), said("typed"), said("asks"), said("media")], [None, Some(TYPED), Some(ASKS), Some(MEDIA)]);
        let thrown = json!({"result": {"type": "object"}, "exceptionDetails": {"text": "Uncaught"}});
        assert_eq!(page_says(&thrown), Some(NO_ANSWER));
        assert_eq!(page_says(&json!({"result": {"type": "undefined"}})), Some(NO_ANSWER));
        assert_eq!(page_says(&Value::Null), Some(NO_ANSWER), "no answer came");
        assert_eq!(verdict(None), json!({"ok": true, "sleep": true, "why": ""}));
        assert_eq!(verdict(Some(TYPED))["sleep"], json!(false));
    }
}
