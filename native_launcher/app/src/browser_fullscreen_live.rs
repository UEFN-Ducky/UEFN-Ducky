//! Live tests of a page's full screen ([`super::fullscreen`]): a real WebView2, `--ignored`.

use super::live::{devtools_on, Pc, TAB};
use super::moving_live::Window;
use super::*;

/// The monitor of these tests.
const MONITOR: (i32, i32) = (1600, 1000);
const PLACE: [f64; 4] = [100.0, 50.0, 600.0, 400.0];

/// A click anywhere puts the page in full screen, another one takes it out.
const VIDEO: &str = r#"<!doctype html><title>DONE</title><body style="margin:0"><div id="v" style="width:100vw;height:100vh"></div>
<script>onclick=()=>document.fullscreenElement?document.exitFullscreen():v.requestFullscreen()</script>"#;

thread_local! {
    /// The windows that are full screen, and the size each had.
    static FULL: RefCell<Vec<(isize, i32, i32)>> = const { RefCell::new(Vec::new()) };
}

pub(super) fn is_fullscreen(window: HWND) -> bool {
    FULL.with(|f| f.borrow().iter().any(|(h, _, _)| *h == window.0 as isize))
}

/// `window::win::set_fullscreen` shows the window: here it only gets the size.
pub(super) fn set_fullscreen(window: HWND, on: bool) {
    if is_fullscreen(window) == on {
        return;
    }
    let (w, h) = if on {
        let (w, h) = client(window);
        FULL.with(|f| f.borrow_mut().push((window.0 as isize, w, h)));
        MONITOR
    } else {
        FULL.with(|f| {
            let mut f = f.borrow_mut();
            let i = f.iter().position(|(h, _, _)| *h == window.0 as isize).unwrap();
            let (_, w, h) = f.remove(i);
            (w, h)
        })
    };
    let _ = unsafe { SetWindowPos(window, None, 0, 0, w, h, SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOMOVE) };
}

fn client(window: HWND) -> (i32, i32) {
    let mut rc = RECT::default();
    unsafe { GetClientRect(window, &mut rc) }.unwrap();
    (rc.right, rc.bottom)
}

fn window() -> HWND {
    unsafe { GetParent(with(|p| p.get(TAB).map(|x| x.host)).unwrap()) }.unwrap()
}

/// Where the page is in its window: left, top, width, height.
fn rect() -> (i32, i32, i32, i32) {
    let host = with(|p| p.get(TAB).map(|x| x.host)).unwrap();
    let (mut at, mut origin) = (RECT::default(), RECT::default());
    unsafe {
        GetWindowRect(host, &mut at).unwrap();
        GetWindowRect(window(), &mut origin).unwrap(); // a window without a frame: its client's corner
    }
    (at.left - origin.left, at.top - origin.top, at.right - at.left, at.bottom - at.top)
}

fn becomes(want: (i32, i32, i32, i32)) {
    assert!(wait_for(Duration::from_secs(10), || (rect() == want).then_some(())).is_some(), "{:?} instead of {want:?}", rect());
}

fn page_is_full() -> bool {
    let read = devtools_on(TAB, "Runtime.evaluate", json!({"expression": "!!document.fullscreenElement", "returnByValue": true}));
    read["reply"]["result"]["value"] == json!(true)
}

fn click() {
    for kind in ["mousePressed", "mouseReleased"] {
        let mouse = json!({"type": kind, "x": 50, "y": 50, "button": "left", "clickCount": 1});
        assert_eq!(devtools_on(TAB, "Input.dispatchMouseEvent", mouse)["ok"], json!(true));
    }
}

fn put(css: [f64; 4], viewport: [f64; 2], show: bool) {
    set_bounds(TAB, css, viewport, show, "", vec![[100.0, 50.0, 40.0, 40.0]]);
}

/// The page in its place in the panel.
fn video(pc: &Pc) {
    pc.site.set("/video", "", VIDEO);
    assert_eq!(pc.page(TAB, "/video", "keep"), "DONE");
    put(PLACE, [1200.0, 800.0], true);
    assert_eq!(rect(), (100, 50, 600, 400));
}

const ALL: (i32, i32, i32, i32) = (0, 0, MONITOR.0, MONITOR.1);

#[test]
#[ignore = "starts a real WebView2"]
fn live_a_video_covers_the_monitor_and_goes_back() {
    let pc = Pc::new();
    video(&pc);
    click();
    becomes(ALL);
    assert!(is_fullscreen(window()));
    // The panel around it tells new places all the while: they wait.
    put([100.0, 50.0, 1000.0, 600.0], [1600.0, 1000.0], true);
    assert_eq!(rect(), ALL);
    click();
    becomes((100, 50, 600, 400));
    assert!(!is_fullscreen(window()));
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_a_window_in_zen_stays_in_zen() {
    let pc = Pc::new();
    video(&pc);
    set_fullscreen(window(), true);
    put(PLACE, [1600.0, 1000.0], true);
    click();
    becomes(ALL);
    click();
    becomes((100, 50, 600, 400));
    assert!(is_fullscreen(window()));
}

#[test]
#[ignore = "starts a real WebView2"]
fn live_a_page_off_the_screen_gives_the_monitor_back() {
    let pc = Pc::new();
    video(&pc);
    let main = window();
    let over = || wait_for(Duration::from_secs(10), || (!page_is_full()).then_some(())).is_some();
    click();
    becomes(ALL);
    pc.hide(TAB);
    assert!(!is_fullscreen(main) && over(), "hidden");
    put(PLACE, [1200.0, 800.0], true);
    click();
    becomes(ALL);
    let _focus = Window::new("focus-1");
    assert_eq!(open(TAB, "", "focus-1", "keep")["ok"], json!(true));
    assert!(!is_fullscreen(main) && !is_fullscreen(window()) && over(), "moved");
    with(|p| p.get(TAB).map(|x| x.take_focus = false)); // never this PC's focus
    put(PLACE, [900.0, 600.0], true);
    let focus = window();
    click();
    becomes(ALL);
    close(TAB);
    assert!(!is_fullscreen(focus), "closed");
}
