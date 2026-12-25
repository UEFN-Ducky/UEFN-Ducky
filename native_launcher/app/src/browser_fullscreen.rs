//! A page's own full screen (a video's button, F on YouTube) covers the monitor: the launcher
//! window goes full screen and the page lies over all of it. Until Dec 25 2026 the video filled the
//! panel only.
//!
//! A child of `browser_pane.rs`, which holds the panes; `apply` there places the page.

use webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2;
use webview2_com::{ContainsFullScreenElementChangedEventHandler, ExecuteScriptCompletedHandler};
use windows::core::HSTRING;
use windows::Win32::UI::WindowsAndMessaging::{GetParent, IsIconic, IsWindowVisible};
#[cfg(not(test))]
use window::win::{is_fullscreen, set_fullscreen};

// A test's window is never shown, so it only gets the size.
#[cfg(test)]
use super::fullscreen_live::{is_fullscreen, set_fullscreen};
use super::{apply, extension_window, later, read_bool, with, Pane};

/// What comes back when the page leaves full screen.
#[derive(Clone, Copy)]
pub(super) struct Before {
    /// The window was full screen already (zen), and stays it.
    window: bool,
    css: [f64; 4],
    viewport: [f64; 2],
}

/// A page goes into full screen (`on`) or out of it. `was`: whether the window was full already when
/// the page went in, None while it isn't in; `window`: whether it is now. What to remember, and what
/// the window does, if anything.
fn turn(on: bool, was: Option<bool>, window: bool) -> (Option<bool>, Option<bool>) {
    match (on, was) {
        (true, None) => (Some(window), (!window).then_some(true)),
        (true, Some(_)) => (was, None),
        (false, Some(was)) => (None, (!was).then_some(false)),
        (false, None) => (None, None),
    }
}

/// Follow this page into full screen and back.
pub(super) unsafe fn watch(id: &str, gen: u64, webview: &ICoreWebView2) -> windows::core::Result<()> {
    let key = id.to_string();
    let changed = ContainsFullScreenElementChangedEventHandler::create(Box::new(move |_, _| {
        // The window changes its size, and with it every WebView2 in it: not in an event of one.
        let key = key.clone();
        later(move || follow(&key, gen));
        Ok(())
    }));
    let mut token = Default::default();
    webview.add_ContainsFullScreenElementChanged(&changed, &mut token)
}

fn is_full(page: &ICoreWebView2) -> bool {
    read_bool(|b| unsafe { page.ContainsFullScreenElement(b) })
}

fn follow(id: &str, gen: u64) {
    let Some(page) = with(|p| p.live(id, gen).and_then(|x| x.webview.clone())) else { return };
    if is_full(&page) {
        enter(id, &page);
    } else {
        leave(id);
    }
}

fn enter(id: &str, page: &ICoreWebView2) {
    let Some((wid, host, shown, was)) = with(|p| p.get(id).map(|x| (x.wid.clone(), x.host, x.shown(), x.full))) else { return };
    let Ok(window) = (unsafe { GetParent(host) }) else { return };
    let seen = cfg!(test) || unsafe { IsWindowVisible(window).as_bool() && !IsIconic(window).as_bool() };
    if !shown || !seen || extension_window::is_popup(id) {
        return end_in(page); // only what the person looks at takes their screen
    }
    // One page at a time: beside this one another was still full.
    if let Some(other) = with(|p| p.list.iter().find(|x| x.id != id && x.wid == wid && x.full.is_some()).map(|x| x.id.clone())) {
        leave(&other);
    }
    let (remember, window_does) = turn(true, was.map(|b| b.window), is_fullscreen(window));
    with(|p| {
        if let Some(x) = p.get(id).filter(|x| x.full.is_none()) {
            x.full = remember.map(|window| Before { window, css: x.css, viewport: x.viewport });
        }
    });
    if let Some(on) = window_does {
        set_fullscreen(window, on);
    }
    apply(id);
}

/// The page is no longer full screen: it left by itself, or it is off the screen, moves, closes or
/// crashed. Its window is again what it was, and the page is in its place. Nothing for a page that
/// wasn't.
pub(super) fn leave(id: &str) {
    let left = with(|p| {
        let x = p.get(id)?;
        let before = x.full.take()?;
        // Places told meanwhile were for the page as large as the monitor; the new ones come once it
        // is small again.
        if !before.window && x.shown() {
            (x.css, x.viewport) = (before.css, before.viewport);
        }
        Some((before, x.host, x.webview.clone()))
    });
    let Some((before, host, page)) = left else { return };
    if let Some(page) = page.filter(is_full) {
        end_in(&page);
    }
    restore(before, host);
    apply(id);
}

/// A page that is off the list closes: its window goes back.
pub(super) fn closes(pane: &Pane) {
    if let Some(before) = pane.full {
        restore(before, pane.host);
    }
}

fn restore(before: Before, host: windows::Win32::Foundation::HWND) {
    let Ok(window) = (unsafe { GetParent(host) }) else { return };
    if let (_, Some(on)) = turn(false, Some(before.window), true) {
        set_fullscreen(window, on);
    }
}

/// Tell the page itself that it is over.
fn end_in(page: &ICoreWebView2) {
    let done = ExecuteScriptCompletedHandler::create(Box::new(|_, _| Ok(())));
    let _ = unsafe { page.ExecuteScript(&HSTRING::from("document.exitFullscreen().catch(() => {})"), &done) };
}

#[cfg(test)]
mod tests {
    use super::turn;

    #[test]
    fn the_window_follows_the_page_and_goes_back() {
        let (was, window) = turn(true, None, false);
        assert_eq!((was, window), (Some(false), Some(true)));
        // The page says it twice (another element of it went full): nothing new.
        assert_eq!(turn(true, was, true), (was, None));
        assert_eq!(turn(false, was, true), (None, Some(false)));
        assert_eq!(turn(false, None, false), (None, None), "off twice");
    }

    #[test]
    fn zen_stays_zen() {
        let (was, window) = turn(true, None, true);
        assert_eq!((was, window), (Some(true), None));
        assert_eq!(turn(false, was, true), (None, None));
    }
}
