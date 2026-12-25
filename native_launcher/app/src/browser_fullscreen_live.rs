//! Live tests of a page's full screen ([`super::fullscreen`]): a real WebView2, `--ignored`.

use super::live::{devtools_on, Pc, TAB};
use super::moving_live::Window;
use super::*;

/// The monitor of these tests.
const MONITOR: (i32, i32) = (1600, 1000);
const PLACE: [f64; 4] = [100.0, 50.0, 600.0, 400.0];

/// A click anywhere puts the page in full screen, another one takes it out. It shows a word: the
/// engine drops the mouse on a page that has drawn nothing yet.
const VIDEO: &str = r#"<!doctype html><title>DONE</title><body style="margin:0"><div id="v" style="width:100vw;height:100vh">Play</div>
<script>let said='no click';onclick=()=>{(document.fullscreenElement?document.exitFullscreen():v.requestFullscreen()).then(()=>said='done',(e)=>said=String(e))}</script>"#;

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

/// The window is up, far off every monitor, and takes no focus.
pub(super) fn shown(window: HWND) {
    let how = SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_SHOWWINDOW;
    unsafe { SetWindowPos(window, None, -20_000, -20_000, 0, 0, how) }.unwrap();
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
    let there = wait_for(Duration::from_secs(10), || (rect() == want).then_some(())).is_some();
    assert!(there, "{:?} instead of {want:?}, the page: {}", rect(), page_says("[said,document.hasFocus(),innerWidth].join()"));
}

fn page_says(js: &str) -> Value {
    devtools_on(TAB, "Runtime.evaluate", json!({"expression": js, "returnByValue": true}))["reply"]["result"]["value"].clone()
}

fn page_is_full() -> bool {
    page_says("!!document.fullscreenElement") == json!(true)
}

/// The left button as Windows sends it. The engine gives full screen only to a page that has the
/// keyboard, and a click over DevTools brings it none. The person's window keeps theirs: this one is
/// never in front.
fn click() {
    unsafe extern "system" fn look(child: HWND, found: LPARAM) -> BOOL {
        let mut name = [0u16; 32];
        let long = GetClassNameW(child, &mut name) as usize;
        let is = String::from_utf16_lossy(&name[..long]) == "Chrome_WidgetWin_1";
        if is {
            *(found.0 as *mut HWND) = child;
        }
        (!is).into()
    }
    let host = with(|p| p.get(TAB).map(|x| x.host)).unwrap();
    let mut engine = HWND::default();
    let _ = unsafe { EnumChildWindows(Some(host), Some(look), LPARAM(&mut engine as *mut HWND as isize)) };
    assert!(!engine.is_invalid(), "the engine's window");
    for (message, keys) in [(WM_MOUSEMOVE, 0), (WM_LBUTTONDOWN, 1), (WM_LBUTTONUP, 0)] {
        unsafe { PostMessageW(Some(engine), message, WPARAM(keys), LPARAM(100 << 16 | 100)) }.unwrap();
        wait_for(Duration::from_millis(50), || None::<()>);
    }
}

fn put(css: [f64; 4], viewport: [f64; 2], show: bool) {
    set_bounds(TAB, css, viewport, show, "", vec![[100.0, 50.0, 40.0, 40.0]]);
}

/// The page in its place in the panel.
fn video(pc: &Pc) {
    pc.site.set("/video", "", VIDEO);
    assert_eq!(pc.page(TAB, "/video", "keep"), "DONE");
    shown(window());
    put(PLACE, [1200.0, 800.0], true);
    assert_eq!(rect(), (100, 50, 600, 400));
    let drawn = || (page_says("performance.getEntriesByType('paint').length > 0") == json!(true)).then_some(());
    assert!(wait_for(Duration::from_secs(10), drawn).is_some(), "never drawn");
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
    assert!(!is_fullscreen(main), "hidden");
    put(PLACE, [1200.0, 800.0], true);
    assert!(over(), "the page takes only its place again");
    click();
    becomes(ALL);
    let _focus = Window::new("focus-1");
    assert_eq!(open(TAB, "", "focus-1", "keep")["ok"], json!(true));
    let focus = window();
    assert!(!is_fullscreen(main) && !is_fullscreen(focus), "moved");
    with(|p| p.get(TAB).map(|x| x.take_focus = false)); // never this PC's focus
    shown(focus);
    put(PLACE, [900.0, 600.0], true);
    assert!(over(), "the page takes only its place there");
    assert_eq!(rect(), (100, 50, 600, 400));
    click();
    becomes(ALL);
    close(TAB);
    assert!(!is_fullscreen(focus), "closed");
}
