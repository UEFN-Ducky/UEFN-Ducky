//! A page moves to another of Ducky's windows with its tab: the same control, nothing loads again.
//! Until Dec 25 2026 it was closed and its address loaded anew: scroll, video and typed text were
//! gone.
//!
//! One thread has all of Ducky's windows, so the page's host window only gets another parent. When
//! the tab's window closes before the next one opens it, the page waits, hidden, under the main
//! window.
//!
//! A child of `browser_pane.rs`, which holds the panes.

use windows::Win32::Foundation::HWND;
use windows::Win32::UI::WindowsAndMessaging::{GetParent, IsWindow, KillTimer, SetParent, SetTimer, ShowWindow, SW_HIDE};

use super::{apply, close, fullscreen, is_browsers, later, owned, popup, push_state, window_of, with, WAIT_TIMER};

const MAIN: &str = "main";
/// A page whose window closed waits this long for the next one.
const WAIT_MS: u32 = if cfg!(test) { 1500 } else { 15_000 };

/// `other` goes where `pid` goes: a page tab of the same editor tab.
fn goes_along(pid: &str, other: &str) -> bool {
    owned(popup::window_part(pid), other)
}

/// The window `wid` opens `pid`: from wherever its editor tab's pages are, they come, and none waits
/// any more. True: `pid` itself came from another window or had waited, so it shows what the person
/// left, whatever address its tab remembers.
pub(super) fn arrives(pid: &str, wid: &str) -> bool {
    let waited = with(|p| {
        let mut waited = Vec::new();
        for x in p.list.iter_mut().filter(|x| goes_along(pid, &x.id)) {
            if std::mem::take(&mut x.waits) {
                waited.push((x.id.clone(), x.host));
            }
        }
        waited
    });
    for (_, host) in &waited {
        let _ = unsafe { KillTimer(Some(*host), WAIT_TIMER) };
    }
    to_window(pid, wid) || waited.iter().any(|(id, _)| id == pid)
}

/// Bring the pages of `pid`'s editor tab to the window `wid`. True when `pid` itself moved.
pub(super) fn to_window(pid: &str, wid: &str) -> bool {
    let ids: Vec<String> = with(|p| p.list.iter().filter(|x| x.wid != wid && goes_along(pid, &x.id)).map(|x| x.id.clone()).collect());
    if ids.is_empty() {
        return false;
    }
    let Some((parent, _)) = window_of(wid) else { return false };
    rehost(ids, wid, parent).iter().any(|id| id == pid)
}

/// Put these pages, off the screen until they get a place, in another window. The ones that moved:
/// a page whose host window is dead can't.
fn rehost(ids: Vec<String>, wid: &str, parent: HWND) -> Vec<String> {
    let mut moved = Vec::new();
    for id in ids {
        fullscreen::leave(&id); // the window it was in goes back first
        let Some((host, control)) = with(|p| p.get(&id).map(|x| (x.host, x.controller.clone()))) else { continue };
        unsafe {
            if !IsWindow(Some(host)).as_bool() {
                continue;
            }
            let _ = ShowWindow(host, SW_HIDE);
            if SetParent(host, Some(parent)).is_err() {
                continue;
            }
        }
        with(|p| {
            if let Some(x) = p.get(&id) {
                x.wid = wid.to_string();
                (x.css, x.viewport, x.visible) = ([0.0; 4], [0.0; 2], true);
                x.holes.clear();
                x.hidden_why.clear();
                x.take_focus = true; // the keyboard goes with it
            }
        });
        if let Some(control) = control {
            let _ = unsafe { control.NotifyParentWindowPositionChanged() };
        }
        apply(&id);
        push_state(&id);
        moved.push(id);
    }
    moved
}

/// The window `wid` is about to go. Its pages wait, hidden, under the main window for the window
/// their tab opens in next.
pub(super) fn window_closing(wid: &str) {
    if wid == MAIN {
        return;
    }
    let Some((main, _)) = window_of(MAIN) else { return };
    let ids: Vec<String> = with(|p| p.list.iter().filter(|x| x.wid == wid && is_browsers(&x.id)).map(|x| x.id.clone()).collect());
    for id in rehost(ids, MAIN, main) {
        let host = with(|p| {
            let x = p.get(&id)?;
            x.waits = true;
            Some(x.host)
        });
        if let Some(host) = host {
            unsafe { SetTimer(Some(host), WAIT_TIMER, WAIT_MS, None) };
        }
    }
}

/// `window` is about to close by itself: Alt+F4, its X, the taskbar (`window::win::set_close_hook`).
/// No `window_close` of the backend comes before those.
pub(super) fn closes(window: HWND) {
    let hosts: Vec<(String, HWND)> = with(|p| p.list.iter().map(|x| (x.wid.clone(), x.host)).collect());
    let here = hosts.into_iter().find(|(_, host)| unsafe { GetParent(*host) }.ok() == Some(window));
    if let Some((wid, _)) = here {
        window_closing(&wid);
    }
}

/// No window opened the page in time: its tab is gone.
pub(super) fn waited(id: &str) {
    let id = id.to_string();
    later(move || {
        if with(|p| p.get(&id).is_some_and(|x| x.waits)) {
            close(&id);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_editor_tabs_pages_move_together() {
        let tab = "plugin:browser:browser~2::t1";
        for along in [tab, "plugin:browser:browser~2::t2", "plugin:browser:browser~2::xpopup"] {
            assert!(goes_along(tab, along), "{along}");
        }
        for other in ["plugin:browser:browser::t1", "plugin:browser:browser~20::t1", "plugin:maps:map"] {
            assert!(!goes_along(tab, other), "{other}");
        }
    }
}
