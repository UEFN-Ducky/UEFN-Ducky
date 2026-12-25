//! Live tests of a page that moves ([`super::moving`]): a real WebView2, `--ignored`.

use std::collections::HashMap;

use windows::Win32::UI::Input::KeyboardAndMouse::{GetFocus, SetActiveWindow};

use super::fullscreen_live::shown;
use super::live::{click_and_type, devtools_on, Pc, TAB};
use super::*;

const OTHER_TAB: &str = "plugin:browser:browser::t2";
const FOCUS: &str = "focus-1";

thread_local! {
    static WINDOWS: RefCell<HashMap<String, HWND>> = RefCell::default();
}

/// A test's own launcher window ([`super::window_of`]).
pub(super) fn window(wid: &str) -> Option<HWND> {
    WINDOWS.with(|w| w.borrow().get(wid).copied())
}

/// Another of Ducky's windows, which nobody sees. It goes with the test.
pub(super) struct Window(pub(super) HWND);

impl Window {
    pub(super) fn new(wid: &str) -> Window {
        let hwnd = unsafe {
            CreateWindowExW(WS_EX_NOACTIVATE, w!("STATIC"), PCWSTR::null(), WS_POPUP, 0, 0, 900, 600, None, None, None, None).unwrap()
        };
        WINDOWS.with(|w| w.borrow_mut().insert(wid.to_string(), hwnd));
        Window(hwnd)
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        WINDOWS.with(|w| w.borrow_mut().retain(|_, h| *h != self.0));
        let _ = unsafe { DestroyWindow(self.0) };
    }
}

/// The tab shows up in the window `wid`, as its page tells the launcher.
fn show_in(tab: &str, wid: &str, url: &str) {
    let answer = open(tab, url, wid, "keep");
    assert_eq!((&answer["ok"], &answer["wid"]), (&json!(true), &json!(wid)), "{answer}");
    let wants_keys = with(|p| p.get(tab).map(|x| std::mem::take(&mut x.take_focus))); // never this PC's focus
    assert_eq!(wants_keys, Some(true), "the keyboard goes with the page");
    set_bounds(tab, [0.0, 0.0, 900.0, 600.0], [900.0, 600.0], true, "", Vec::new());
}

fn parent_of(tab: &str) -> Option<HWND> {
    let host = with(|p| p.get(tab).map(|x| x.host))?;
    unsafe { GetParent(host) }.ok()
}

/// What is typed into `/button`.
fn typed(tab: &str) -> Value {
    let read = devtools_on(tab, "Runtime.evaluate", json!({"expression": "document.getElementById('i').value", "returnByValue": true}));
    read["reply"]["result"]["value"].clone()
}

fn loads(pc: &Pc) -> usize {
    pc.site.asked().iter().filter(|hit| hit.ends_with(" /button")).count()
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_a_page_moves_as_it_is() {
    let pc = Pc::new();
    let focus = Window::new(FOCUS);
    assert_eq!(pc.page(OTHER_TAB, "/", "keep"), "DONE");
    assert_eq!(pc.page(TAB, "/button", "keep"), "DONE ready");
    click_and_type(TAB, "duck");
    let before = loads(&pc);
    // The tab remembers an older address than the page's: the page stays all the same.
    show_in(TAB, FOCUS, &pc.url("/old"));
    assert_eq!((parent_of(TAB), parent_of(OTHER_TAB)), (Some(focus.0), Some(focus.0)), "its other page tabs came along");
    assert_eq!(typed(TAB), json!("duck"));
    // It still draws and takes the keyboard there.
    let shot = devtools_on(TAB, "Page.captureScreenshot", json!({"format": "png"}));
    assert!(shot["reply"]["data"].as_str().is_some_and(|png| png.len() > 1000), "{shot}");
    assert_eq!(devtools_on(TAB, "Input.insertText", json!({"text": "ling"}))["ok"], json!(true));
    assert!(wait_for(Duration::from_secs(5), || (typed(TAB) == json!("duckling")).then_some(())).is_some(), "{}", typed(TAB));
    // And back.
    show_in(TAB, "main", "");
    assert_eq!(typed(TAB), json!("duckling"));
    assert_eq!(loads(&pc), before, "nothing was loaded again");
    assert!(!pc.site.was_asked("/old"));
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_a_page_takes_the_keyboard_only_in_the_window_the_person_is_in() {
    let pc = Pc::new();
    let (main, _) = window_of("main").unwrap();
    let focus = Window::new(FOCUS);
    let place = |show| set_bounds(TAB, [0.0, 0.0, 900.0, 600.0], [900.0, 600.0], show, "", Vec::new());
    let has_it = || with(|p| p.get(TAB).map(|x| x.host)).is_some_and(|host| unsafe { IsChild(host, GetFocus()) }.as_bool());
    shown(main);
    shown(focus.0);
    let _ = unsafe { SetActiveWindow(focus.0) }; // answers the one before it, here none
    // The person is in the focus window while an agent opens this one in the main window.
    assert_eq!(open(TAB, &pc.url("/"), "main", "keep")["ok"], json!(true));
    place(true);
    assert_eq!(pc.answer(TAB), "DONE");
    assert!(wait_for(Duration::from_secs(1), || has_it().then_some(())).is_none());
    assert_eq!(unsafe { GetActiveWindow() }, focus.0);
    // They go to the main window: it doesn't take the keyboard late, but does when they come back to its tab.
    let _ = unsafe { SetActiveWindow(main) };
    place(true);
    assert!(wait_for(Duration::from_secs(1), || has_it().then_some(())).is_none());
    place(false);
    place(true);
    assert!(wait_for(Duration::from_secs(5), || has_it().then_some(())).is_some());
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_a_page_outlives_its_window() {
    let pc = Pc::new();
    assert_eq!(pc.page(TAB, "/button", "keep"), "DONE ready");
    click_and_type(TAB, "duck");
    let before = loads(&pc);
    let focus = Window::new(FOCUS);
    show_in(TAB, FOCUS, "");
    // The person closes that window: Alt+F4.
    moving::closes(focus.0);
    drop(focus);
    assert_eq!(with(|p| p.get(TAB).map(|x| (x.wid.clone(), x.waits, x.shown()))), Some(("main".to_string(), true, false)));
    let next = Window::new("focus-2");
    show_in(TAB, "focus-2", "");
    assert_eq!(parent_of(TAB), Some(next.0));
    // Its time to wait is over, and it is still there.
    assert!(wait_for(Duration::from_secs(3), || with(|p| p.get(TAB).is_none()).then_some(())).is_none());
    assert_eq!((typed(TAB), loads(&pc)), (json!("duck"), before));
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_a_page_no_window_opens_again_closes() {
    let pc = Pc::new();
    let focus = Window::new(FOCUS);
    assert_eq!(pc.page(TAB, "/", "keep"), "DONE");
    show_in(TAB, FOCUS, "");
    window_closing(FOCUS); // the backend's `window_close`
    drop(focus);
    assert!(wait_for(Duration::from_secs(10), || with(|p| p.get(TAB).is_none()).then_some(())).is_some());
}
