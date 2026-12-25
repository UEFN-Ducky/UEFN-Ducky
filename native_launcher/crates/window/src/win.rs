//! The Win32 window and its WebView2, ported from `win_frameless.py`:
//! WS_OVERLAPPEDWINDOW kept (taskbar animation, Aero Snap, snap layouts), only the top
//! caption stripped in WM_NCCALCSIZE, maximized client = monitor work area, DPI-scaled
//! minimum track size, and the dark #0a0a0a background until the page paints.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::PathBuf;

use webview2_com::Microsoft::Web::WebView2::Win32::*;
use webview2_com::*;
use windows::core::{w, Interface, BOOL, HSTRING, PCWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Dwm::DwmSetWindowAttribute;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Shutdown::{ShutdownBlockReasonCreate, ShutdownBlockReasonDestroy};
use windows::Win32::UI::HiDpi::*;
use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, ReleaseCapture, VK_LBUTTON, VK_RBUTTON};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::config::{browser_env_defaults, options_browser_args};
use crate::hittest::{hit_test, min_track_size, HitConfig, HTCAPTION, HTLEFT};
use crate::recover::Slot;

const CLASS_NAME: PCWSTR = w!("DuckyLauncherWindow");
const DWMWA_WINDOW_CORNER_PREFERENCE: u32 = 33;
const DWMWCP_DEFAULT: i32 = 0;
const DWMWCP_DONOTROUND: i32 = 1;
const DWMWA_BORDER_COLOR: u32 = 34;
const DWMWA_CAPTION_COLOR: u32 = 35;
const DWMWA_COLOR_NONE: u32 = 0xFFFF_FFFE;
/// A caption drag or edge resize the page asked for: wparam = hit test | double click << 16.
/// Checked and started in one handler, so the button can't be let go in between.
const WM_DUCKY_NC_PRESS: u32 = WM_APP + 0x51;
const BG: COREWEBVIEW2_COLOR = COREWEBVIEW2_COLOR { A: 255, R: 10, G: 10, B: 10 };

pub struct WindowOptions {
    pub title: String,
    /// Logical size; the window is centred on the primary work area.
    pub width: i32,
    pub height: i32,
    /// WebView2 user data folder (`config::profile_dir`).
    pub profile_dir: PathBuf,
    /// Page to open (`config::start_url`).
    pub url: String,
    pub debug_port: Option<u16>,
    pub hit: HitConfig,
    /// The page finished its first navigation (ok = it loaded; the window it is in).
    pub on_painted: Option<Box<dyn FnOnce(bool, HWND)>>,
    /// WebView2 could not start (the launcher maps this to a start error).
    pub on_webview_error: Option<Box<dyn FnOnce(windows::core::Error)>>,
    /// Closing this window ends the message loop (the main window; not a pop-out).
    pub quit_on_close: bool,
}

struct State {
    hit: HitConfig,
    /// The live control; a new one ([`rebuild`]) makes any older one still being created stale.
    controller: Slot<ICoreWebView2Controller>,
    webview: Option<ICoreWebView2>,
    /// Kept for [`rebuild`]: the same profile and browser arguments as the first control.
    profile_dir: PathBuf,
    debug_port: Option<u16>,
    on_painted: Option<Box<dyn FnOnce(bool, HWND)>>,
    /// Last WM_SIZE kind, to re-frame only on maximize/restore changes.
    size_kind: u32,
    /// What WebView2 was last told about whether its page can be seen ([`page_can_be_seen`]).
    page_visible: bool,
    quit_on_close: bool,
    /// What the window goes back to while it is full screen ([`set_fullscreen`]).
    fullscreen: Option<Before>,
}

#[derive(Clone, Copy)]
struct Before {
    style: isize,
    rect: RECT,
    maximized: bool,
}

thread_local! {
    /// One per window on this thread, by HWND.
    static STATE: RefCell<HashMap<isize, State>> = RefCell::new(HashMap::new());
    /// Told of every window of this thread that moved on screen ([`set_move_hook`]).
    static MOVED: Cell<Option<fn(HWND)>> = const { Cell::new(None) };
    /// Told of a window of this thread that is about to close ([`set_close_hook`]).
    static CLOSES: Cell<Option<fn(HWND)>> = const { Cell::new(None) };
}

/// `hook(hwnd)` runs whenever a window of this thread moves on screen. A WebView2 only
/// learns of its own window's moves from its host, and the window's page is not the only one:
/// the launcher's browser panes are WebView2s of their own in the same window.
pub fn set_move_hook(hook: fn(HWND)) {
    MOVED.set(Some(hook));
}

/// `hook(hwnd)` runs when the person closes a window of this thread (its X, Alt+F4, the taskbar),
/// while it and its child windows are still there: what outlives it moves out.
pub fn set_close_hook(hook: fn(HWND)) {
    CLOSES.set(Some(hook));
}

fn with_state<R>(hwnd: HWND, f: impl FnOnce(&mut State) -> R) -> Option<R> {
    STATE.with(|s| s.borrow_mut().get_mut(&(hwnd.0 as isize)).map(f))
}

/// Set the env defaults `webview_app.py` sets, only where the variable is unset.
pub fn apply_browser_env_defaults() {
    for (k, v) in browser_env_defaults() {
        if std::env::var_os(k).is_none() {
            std::env::set_var(k, v);
        }
    }
}

/// Create and show the window now (dark, before WebView2 is up), then start WebView2
/// on it. Run [`run_message_loop`] on this same thread afterwards.
pub fn create(mut opts: WindowOptions) -> windows::core::Result<HWND> {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let instance: HINSTANCE = GetModuleHandleW(None)?.into();
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(wndproc),
            hInstance: instance,
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            // The EXE's icon resource 1 (app/build.rs): the taskbar button and Alt+Tab.
            hIcon: LoadIconW(Some(instance), PCWSTR(1 as _)).unwrap_or_default(),
            hbrBackground: CreateSolidBrush(COLORREF(0x000A_0A0A)),
            lpszClassName: CLASS_NAME,
            ..Default::default()
        };
        RegisterClassExW(&wc);

        let dpi = GetDpiForSystem().max(96);
        let w = crate::hittest::scale(opts.width, dpi);
        let h = crate::hittest::scale(opts.height, dpi);
        let mut work = RECT::default();
        let _ = SystemParametersInfoW(
            SPI_GETWORKAREA,
            0,
            Some(&mut work as *mut RECT as *mut _),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        );
        let x = work.left + ((work.right - work.left - w) / 2).max(0);
        let y = work.top + ((work.bottom - work.top - h) / 2).max(0);

        let title = HSTRING::from(opts.title.as_str());
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            CLASS_NAME,
            &title,
            WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
            x,
            y,
            w,
            h,
            None,
            None,
            Some(instance),
            None,
        )?;
        // Messages sent inside CreateWindowExW saw no state (default hit config).
        STATE.with(|s| {
            s.borrow_mut().insert(
                hwnd.0 as isize,
                State {
                    hit: opts.hit,
                    controller: Slot::default(),
                    webview: None,
                    profile_dir: opts.profile_dir.clone(),
                    debug_port: opts.debug_port,
                    on_painted: opts.on_painted.take(),
                    size_kind: SIZE_RESTORED,
                    page_visible: true,
                    quit_on_close: opts.quit_on_close,
                    fullscreen: None,
                },
            )
        });
        let none = DWMWA_COLOR_NONE;
        for attr in [DWMWA_BORDER_COLOR, DWMWA_CAPTION_COLOR] {
            let _ = DwmSetWindowAttribute(
                hwnd,
                windows::Win32::Graphics::Dwm::DWMWINDOWATTRIBUTE(attr as i32),
                &none as *const u32 as *const _,
                4,
            );
        }
        force_frame_changed(hwnd);
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = UpdateWindow(hwnd);

        if let Err(e) = start_webview(hwnd, opts.url.clone()) {
            if let Some(cb) = opts.on_webview_error.take() {
                cb(e.clone());
            }
            return Err(e);
        }
        Ok(hwnd)
    }
}

/// WebView2's browser process behind `hwnd` died: its control is closed for good (Reload and
/// Navigate do nothing). Close it and make a new one on the same window, profile and browser
/// arguments, loading `url`; `on_painted` runs once its first navigation finished, as
/// [`WindowOptions::on_painted`] did for the first control. The page's own handlers are the
/// caller's to add again (they were on the old control). Give the dead browser's processes
/// a moment to exit first: they still hold the profile.
pub fn rebuild(hwnd: HWND, url: &str, on_painted: Box<dyn FnOnce(bool, HWND)>) -> windows::core::Result<()> {
    with_state(hwnd, |s| s.on_painted = Some(on_painted)).ok_or_else(|| windows::core::Error::from(E_INVALIDARG))?;
    start_webview(hwnd, url.to_string())
}

/// Create the window's WebView2 (the first one, or again after [`rebuild`]): the control
/// that was live is closed, and one still being created is closed when it arrives.
fn start_webview(hwnd: HWND, url: String) -> windows::core::Result<()> {
    let (gen, old, profile_dir, debug_port) = with_state(hwnd, |s| {
        let (gen, old) = s.controller.begin();
        s.webview = None;
        (gen, old, s.profile_dir.clone(), s.debug_port)
    })
    .ok_or_else(|| windows::core::Error::from(E_INVALIDARG))?;
    if let Some(c) = old {
        unsafe {
            let _ = c.Close();
        }
    }
    apply_browser_env_defaults();
    let options = CoreWebView2EnvironmentOptions::default();
    unsafe { options.set_additional_browser_arguments(options_browser_args(debug_port)) };
    let options: ICoreWebView2EnvironmentOptions = options.into();
    let user_data = HSTRING::from(profile_dir.as_os_str());

    let env_done = CreateCoreWebView2EnvironmentCompletedHandler::create(Box::new(
        move |res: windows::core::Result<()>, env: Option<ICoreWebView2Environment>| {
            res?;
            let env = env.ok_or_else(|| windows::core::Error::from(E_POINTER))?;
            let ctrl_done = CreateCoreWebView2ControllerCompletedHandler::create(Box::new(
                move |res: windows::core::Result<()>, ctrl: Option<ICoreWebView2Controller>| {
                    res?;
                    let ctrl = ctrl.ok_or_else(|| windows::core::Error::from(E_POINTER))?;
                    attach_controller(hwnd, gen, ctrl, &url)
                },
            ));
            unsafe { env.CreateCoreWebView2Controller(hwnd, &ctrl_done) }
        },
    ));
    unsafe { CreateCoreWebView2EnvironmentWithOptions(PCWSTR::null(), &user_data, &options, &env_done) }
}

fn attach_controller(hwnd: HWND, gen: u64, ctrl: ICoreWebView2Controller, url: &str) -> windows::core::Result<()> {
    if !with_state(hwnd, |s| s.controller.is_current(gen)).unwrap_or(false) {
        // A newer control was asked for since (or the window is gone): this one never shows.
        unsafe {
            let _ = ctrl.Close();
        }
        return Ok(());
    }
    unsafe {
        if let Ok(c2) = ctrl.cast::<ICoreWebView2Controller2>() {
            let _ = c2.SetDefaultBackgroundColor(BG);
        }
        let mut rc = RECT::default();
        let _ = GetClientRect(hwnd, &mut rc);
        ctrl.SetBounds(rc)?;
        // A window minimized or hidden before its page was ready starts unseen.
        let seen = page_can_be_seen(IsWindowVisible(hwnd).as_bool(), IsIconic(hwnd).as_bool());
        with_state(hwnd, |s| s.page_visible = seen);
        ctrl.SetIsVisible(seen)?;
        // The window stays at 100%: no Ctrl +/-/0, Ctrl+wheel or pinch page zoom (pywebview's
        // zoomable=False). Panels zoom themselves; the page still gets Ctrl+wheel events.
        let _ = ctrl.SetZoomFactor(1.0);
        let webview = ctrl.CoreWebView2()?;
        if let Ok(settings) = webview.Settings() {
            let _ = settings.SetIsZoomControlEnabled(false);
            if let Ok(s5) = settings.cast::<ICoreWebView2Settings5>() {
                let _ = s5.SetIsPinchZoomEnabled(false);
            }
        }
        let nav = NavigationCompletedEventHandler::create(Box::new(
            move |_sender, args: Option<ICoreWebView2NavigationCompletedEventArgs>| {
                let mut ok = BOOL::default();
                if let Some(a) = args {
                    let _ = a.IsSuccess(&mut ok);
                }
                if let Some(Some(cb)) = with_state(hwnd, |s| s.on_painted.take()) {
                    cb(ok.as_bool(), hwnd);
                }
                // A page that loaded (again) knows nothing of its window yet.
                tell_page(hwnd);
                Ok(())
            },
        ));
        let mut token = Default::default();
        webview.add_NavigationCompleted(&nav, &mut token)?;
        webview.Navigate(&HSTRING::from(url))?;
        let stale = with_state(hwnd, |s| match s.controller.attach(gen, ctrl) {
            Ok(()) => {
                s.webview = Some(webview);
                None
            }
            Err(c) => Some(c),
        })
        .flatten();
        if let Some(c) = stale {
            let _ = c.Close();
        }
    }
    Ok(())
}

/// Pump messages until the window closes. Returns the WM_QUIT code.
pub fn run_message_loop() -> i32 {
    let mut msg = MSG::default();
    unsafe {
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    msg.wParam.0 as i32
}

/// The WebView2 of `hwnd`, once created (for the bridge and ExecuteScript).
pub fn webview(hwnd: HWND) -> Option<ICoreWebView2> {
    with_state(hwnd, |s| s.webview.clone()).flatten()
}

/// The control of that WebView2 (its keys and its focus are there, not on the page).
pub fn control(hwnd: HWND) -> Option<ICoreWebView2Controller> {
    with_state(hwnd, |s| s.controller.get().cloned()).flatten()
}

/// The keyboard to the window's own page. A window the launcher brings to the front has it on its
/// frame. Not on every WM_SETFOCUS: a click into a website of the window would lose it again.
pub fn focus_page(hwnd: HWND) {
    if let Some(c) = control(hwnd) {
        let _ = unsafe { c.MoveFocus(COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC) };
    }
}

/// Change the hit-test regions of `hwnd` (e.g. the page reports its caption / max button).
pub fn set_hit_config(hwnd: HWND, hit: HitConfig) {
    with_state(hwnd, |s| s.hit = hit);
}

/// Hand a caption drag to the OS (`begin_native_drag` in `win_frameless.py`).
pub fn begin_drag(hwnd: HWND) -> bool {
    post_nc_press(hwnd, HTCAPTION, false)
}

/// The caption's system menu at the cursor (`show_native_window_menu`): DefWindowProc
/// opens it on WM_NCRBUTTONUP over HTCAPTION; posted so its modal loop never blocks.
pub fn show_menu(hwnd: HWND) -> bool {
    unsafe {
        let mut pt = POINT::default();
        if GetCursorPos(&mut pt).is_err() {
            return false;
        }
        PostMessageW(Some(hwnd), WM_NCRBUTTONUP, WPARAM(HTCAPTION as usize), point_lparam(pt)).is_ok()
    }
}

/// Hand an edge resize to the OS; `edge` is n/s/e/w/nw/ne/sw/se. A double click on the
/// edge does what a native border double click does (e.g. top: fill the height).
pub fn begin_resize(hwnd: HWND, edge: &str, double_click: bool) -> bool {
    let wmsz = match edge.to_ascii_lowercase().as_str() {
        "w" => 1,
        "e" => 2,
        "n" => 3,
        "nw" => 4,
        "ne" => 5,
        "s" => 6,
        "sw" => 7,
        "se" => 8,
        _ => return false,
    };
    if unsafe { IsZoomed(hwnd).as_bool() } {
        return false;
    }
    post_nc_press(hwnd, HTLEFT + wmsz - 1, double_click)
}

/// The page draws the title bar: it shows Restore or Maximize, and its full screen look, by
/// these classes on `<html>`.
fn page_state(maximized: bool, fullscreen: bool) -> String {
    format!(
        "(function(c){{c.toggle(\"window-maximized\",{maximized});c.toggle(\"window-fullscreen\",{fullscreen})}})(document.documentElement.classList)"
    )
}

fn tell_page(hwnd: HWND) {
    let Some((Some(page), fullscreen)) = with_state(hwnd, |s| (s.webview.clone(), s.fullscreen.is_some())) else {
        return;
    };
    let script = page_state(unsafe { IsZoomed(hwnd) }.as_bool(), fullscreen);
    let done = ExecuteScriptCompletedHandler::create(Box::new(|_, _| Ok(())));
    unsafe {
        let _ = page.ExecuteScript(&HSTRING::from(script), &done);
    }
}

fn monitor(hwnd: HWND) -> Option<MONITORINFO> {
    let mut info = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
    unsafe { GetMonitorInfoW(MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST), &mut info) }.as_bool().then_some(info)
}

fn corners(hwnd: HWND, preference: i32) {
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            windows::Win32::Graphics::Dwm::DWMWINDOWATTRIBUTE(DWMWA_WINDOW_CORNER_PREFERENCE as i32),
            &preference as *const i32 as *const _,
            4,
        );
    }
}

fn window_rect(hwnd: HWND) -> Option<RECT> {
    let mut rect = RECT::default();
    unsafe { GetWindowRect(hwnd, &mut rect) }.is_ok().then_some(rect)
}

/// Borderless over the whole monitor the window is on (the taskbar too), or back to where it
/// was (`set_window_fullscreen` in `win_frameless.py`).
pub fn set_fullscreen(hwnd: HWND, on: bool) {
    let before = with_state(hwnd, |s| s.fullscreen).flatten();
    match (on, before) {
        (true, None) => enter_fullscreen(hwnd),
        (false, Some(before)) => leave_fullscreen(hwnd, before),
        _ => {}
    }
    tell_page(hwnd);
}

/// The window covers its monitor now ([`set_fullscreen`]).
pub fn is_fullscreen(hwnd: HWND) -> bool {
    with_state(hwnd, |s| s.fullscreen.is_some()).unwrap_or(false)
}

fn enter_fullscreen(hwnd: HWND) {
    unsafe {
        let maximized = IsZoomed(hwnd).as_bool();
        if maximized {
            // Restored first: the style of a maximized window would bring it back "maximized"
            // at whatever size it has.
            let _ = ShowWindow(hwnd, SW_RESTORE);
        }
        let (Some(rect), Some(on)) = (window_rect(hwnd), monitor(hwnd)) else { return };
        let style = GetWindowLongPtrW(hwnd, GWL_STYLE);
        with_state(hwnd, |s| s.fullscreen = Some(Before { style, rect, maximized }));
        // No frame at all: the client is the whole window, so the whole monitor.
        SetWindowLongPtrW(hwnd, GWL_STYLE, style & !((WS_CAPTION | WS_THICKFRAME).0 as isize));
        corners(hwnd, DWMWCP_DONOTROUND);
        let r = on.rcMonitor;
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_TOP),
            r.left,
            r.top,
            r.right - r.left,
            r.bottom - r.top,
            SWP_FRAMECHANGED | SWP_NOOWNERZORDER | SWP_SHOWWINDOW,
        );
    }
}

fn leave_fullscreen(hwnd: HWND, before: Before) {
    with_state(hwnd, |s| s.fullscreen = None);
    let r = before.rect;
    unsafe {
        SetWindowLongPtrW(hwnd, GWL_STYLE, before.style);
        corners(hwnd, DWMWCP_DEFAULT);
        let _ = SetWindowPos(
            hwnd,
            None,
            r.left,
            r.top,
            r.right - r.left,
            r.bottom - r.top,
            SWP_FRAMECHANGED | SWP_NOZORDER | SWP_NOOWNERZORDER,
        );
        if before.maximized {
            let _ = ShowWindow(hwnd, SW_MAXIMIZE);
        }
    }
}

/// Window bounds (x, y, width, height), centred on `work`, whose client shows `picture` as
/// large as it fits plus `pad` of page around it. `frame`: the window's size minus its
/// client's. Physical px (`fit_picture_bounds`).
fn fit_bounds(work: RECT, frame: (i32, i32), pad: (f64, f64), picture: (f64, f64)) -> (i32, i32, i32, i32) {
    let (room_w, room_h) = (work.right - work.left, work.bottom - work.top);
    let around = (frame.0 + pad.0.round() as i32, frame.1 + pad.1.round() as i32);
    let (w, h) = (picture.0.max(1.0), picture.1.max(1.0));
    let scale = (f64::from(room_w - around.0) / w).min(f64::from(room_h - around.1) / h).max(0.05);
    let (width, height) = ((w * scale).round() as i32 + around.0, (h * scale).round() as i32 + around.1);
    (work.left + (room_w - width) / 2, work.top + (room_h - height) / 2, width, height)
}

/// Size the window so a picture fills it, as large as the monitor's work area allows. Not in
/// full screen.
pub fn fit_picture(hwnd: HWND, picture: (f64, f64), pad: (f64, f64)) {
    if picture.0 <= 0.0 || picture.1 <= 0.0 || with_state(hwnd, |s| s.fullscreen.is_some()) != Some(false) {
        return;
    }
    unsafe {
        if IsZoomed(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_RESTORE);
        }
        let mut client = RECT::default();
        let (Some(outer), Some(on)) = (window_rect(hwnd), monitor(hwnd)) else { return };
        if GetClientRect(hwnd, &mut client).is_err() {
            return;
        }
        let frame = (outer.right - outer.left - client.right, outer.bottom - outer.top - client.bottom);
        let (x, y, w, h) = fit_bounds(on.rcWork, frame, pad, picture);
        let _ = SetWindowPos(hwnd, None, x, y, w, h, SWP_NOZORDER | SWP_NOACTIVATE);
    }
}

/// The primary mouse button (the right one when the buttons are swapped) is held now.
fn primary_button_down() -> bool {
    unsafe {
        let vk = if GetSystemMetrics(SM_SWAPBUTTON) != 0 { VK_RBUTTON } else { VK_LBUTTON };
        GetAsyncKeyState(i32::from(vk.0)) as u16 & 0x8000 != 0
    }
}

fn point_lparam(pt: POINT) -> LPARAM {
    LPARAM(((((pt.y as u32) & 0xFFFF) << 16) | ((pt.x as u32) & 0xFFFF)) as isize)
}

/// A move/size loop started with the button already up never ends on its own: it pins the
/// person's cursor to the window corner until a click or Alt-Tab. So the button is checked
/// here and again in `wndproc` right before the loop starts.
fn post_nc_press(hwnd: HWND, ht: u32, double_click: bool) -> bool {
    if !primary_button_down() {
        return false;
    }
    unsafe {
        let mut pt = POINT::default();
        if GetCursorPos(&mut pt).is_err() {
            return false;
        }
        let _ = ReleaseCapture();
        let wparam = ht as usize | (usize::from(double_click) << 16);
        PostMessageW(Some(hwnd), WM_DUCKY_NC_PRESS, WPARAM(wparam), point_lparam(pt)).is_ok()
    }
}

fn force_frame_changed(hwnd: HWND) {
    unsafe {
        let _ = SetWindowPos(
            hwnd,
            None,
            0,
            0,
            0,
            0,
            SWP_FRAMECHANGED | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER,
        );
    }
}

/// Whether a window's page can be seen: not while the window is minimized or hidden (in the
/// tray). WebView2 does not find this out by itself: until it is told, the page of a minimized
/// window stays `visible` to its own script and is drawn at every screen refresh (100 frames
/// a second, traced Dec 2026), and nothing the page does when hidden (no animations, slower
/// timers) starts.
pub fn page_can_be_seen(window_visible: bool, minimized: bool) -> bool {
    window_visible && !minimized
}

/// Tell WebView2, once per change.
fn set_page_visible(hwnd: HWND, visible: bool) {
    with_state(hwnd, |s| {
        if s.page_visible == visible {
            return;
        }
        s.page_visible = visible;
        if let Some(c) = s.controller.get() {
            unsafe {
                let _ = c.SetIsVisible(visible);
            }
        }
    });
}

/// At a shutdown, ask Windows for a moment and say why (`why`, shown under the app's name),
/// or give the moment back (None). Windows still ends the program if the person insists.
pub fn hold_shutdown(hwnd: HWND, why: Option<&str>) {
    unsafe {
        let _ = match why {
            Some(why) => ShutdownBlockReasonCreate(hwnd, &HSTRING::from(why)),
            None => ShutdownBlockReasonDestroy(hwnd),
        };
    }
}

fn dpi_of(hwnd: HWND) -> u32 {
    unsafe { GetDpiForWindow(hwnd) }.max(96)
}

fn resize_webview(hwnd: HWND) {
    let mut rc = RECT::default();
    unsafe {
        let _ = GetClientRect(hwnd, &mut rc);
    }
    with_state(hwnd, |s| {
        if let Some(c) = s.controller.get() {
            unsafe {
                let _ = c.SetBounds(rc);
            }
        }
    });
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if msg == WM_WINDOWPOSCHANGED {
        // Sent after every show, hide, minimize and restore, with the new state already in place.
        set_page_visible(hwnd, page_can_be_seen(IsWindowVisible(hwnd).as_bool(), IsIconic(hwnd).as_bool()));
    }
    match msg {
        WM_DUCKY_NC_PRESS => {
            if !primary_button_down() {
                return LRESULT(0);
            }
            let _ = ReleaseCapture();
            let nc = if wparam.0 >> 16 != 0 { WM_NCLBUTTONDBLCLK } else { WM_NCLBUTTONDOWN };
            return DefWindowProcW(hwnd, nc, WPARAM(wparam.0 & 0xFFFF), lparam);
        }
        WM_NCCALCSIZE if lparam.0 != 0 => {
            // Both forms start with the proposed RECT; strip only the top caption.
            let rect = &mut *(lparam.0 as *mut RECT);
            if IsZoomed(hwnd).as_bool() {
                let hmon = MonitorFromRect(rect, MONITOR_DEFAULTTONEAREST);
                let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
                if GetMonitorInfoW(hmon, &mut mi).as_bool() {
                    *rect = mi.rcWork;
                    return LRESULT(0);
                }
            } else {
                let top = rect.top;
                DefWindowProcW(hwnd, msg, wparam, lparam);
                rect.top = top;
                return LRESULT(0);
            }
        }
        WM_NCHITTEST => {
            let sx = (lparam.0 & 0xFFFF) as i16 as i32;
            let sy = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
            let mut wr = RECT::default();
            if GetWindowRect(hwnd, &mut wr).is_ok() {
                let (mut hit, fullscreen) = with_state(hwnd, |s| (s.hit, s.fullscreen.is_some())).unwrap_or_default();
                hit.dpi = dpi_of(hwnd);
                // No edge to pull on a window that fills the screen.
                hit.maximized = fullscreen || IsZoomed(hwnd).as_bool();
                let ht = hit_test(sx - wr.left, sy - wr.top, wr.right - wr.left, wr.bottom - wr.top, &hit);
                return LRESULT(ht as isize);
            }
        }
        WM_GETMINMAXINFO => {
            let r = DefWindowProcW(hwnd, msg, wparam, lparam);
            let info = &mut *(lparam.0 as *mut MINMAXINFO);
            let (w, h) = min_track_size(dpi_of(hwnd));
            info.ptMinTrackSize.x = w;
            info.ptMinTrackSize.y = h;
            return r;
        }
        WM_DPICHANGED => {
            let r = &*(lparam.0 as *const RECT);
            let _ = SetWindowPos(
                hwnd,
                None,
                r.left,
                r.top,
                r.right - r.left,
                r.bottom - r.top,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
            return LRESULT(0);
        }
        WM_NCACTIVATE => {
            // Keep DWM from repainting a caption we no longer have (same as pywebview).
            return DefWindowProcW(hwnd, msg, wparam, LPARAM(-1));
        }
        WM_SIZE => {
            if wparam.0 as u32 != SIZE_MINIMIZED {
                resize_webview(hwnd);
            }
            let kind = wparam.0 as u32;
            let prev = with_state(hwnd, |s| std::mem::replace(&mut s.size_kind, kind)).unwrap_or(kind);
            if prev != kind && (kind == SIZE_MAXIMIZED || kind == SIZE_RESTORED) {
                // Re-run WM_NCCALCSIZE after maximize/restore.
                force_frame_changed(hwnd);
                tell_page(hwnd);
            }
            return LRESULT(0);
        }
        WM_MOVE | WM_MOVING => {
            with_state(hwnd, |s| {
                if let Some(c) = s.controller.get() {
                    let _ = c.NotifyParentWindowPositionChanged();
                }
            });
            if let Some(hook) = MOVED.get() {
                hook(hwnd);
            }
        }
        WM_CLOSE => {
            if let Some(hook) = CLOSES.get() {
                hook(hwnd);
            }
        }
        WM_DESTROY => {
            let state = STATE.with(|s| s.borrow_mut().remove(&(hwnd.0 as isize)));
            if let Some(c) = state.as_ref().and_then(|s| s.controller.get()) {
                let _ = c.Close();
            }
            if state.is_none_or(|s| s.quit_on_close) {
                PostQuitMessage(0);
            }
            return LRESULT(0);
        }
        _ => {}
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

#[cfg(test)]
mod tests {
    use super::{begin_drag, begin_resize, fit_bounds, page_can_be_seen, page_state};
    use windows::Win32::Foundation::{HWND, RECT};

    #[test]
    fn the_page_hears_when_its_window_is_maximized_or_full_screen() {
        let js = page_state(true, false);
        assert!(js.contains("c.toggle(\"window-maximized\",true)") && js.contains("c.toggle(\"window-fullscreen\",false)"), "{js}");
        // Both moments: the window changed, and a page that loaded after the change.
        let source = include_str!("win.rs");
        let code = &source[..source.find("\nmod tests {").expect("the tests")];
        let after = |start: &str, end: &str| {
            let rest = &code[code.find(start).unwrap_or_else(|| panic!("{start}"))..];
            rest[..rest.find(end).expect("its end")].to_string()
        };
        assert!(after("        WM_SIZE => {", "return LRESULT(0);").contains("tell_page(hwnd);"));
        assert!(after("NavigationCompletedEventHandler::create(", "add_NavigationCompleted").contains("tell_page(hwnd);"));
        assert!(after("pub fn set_fullscreen(", "\n}\n").contains("tell_page(hwnd);"));
    }

    #[test]
    fn a_window_fits_a_picture_as_large_as_the_screen_allows() {
        let work = RECT { left: 0, top: 0, right: 2560, bottom: 1400 };
        // A 16:9 picture under a 41 px bar in a 16x9 px frame: the height is the limit.
        let (x, y, w, h) = fit_bounds(work, (16, 9), (0.0, 41.0), (1920.0, 1080.0));
        assert_eq!((y, h), (0, 1400));
        assert_eq!((w - 16) * 1080 / 1920, h - 9 - 41, "the picture keeps its shape");
        assert_eq!(x, (2560 - w) / 2, "centred");
        // A wide one on a second screen: the width is the limit, and it stays on that screen.
        let second = RECT { left: -1920, top: 0, right: 0, bottom: 1040 };
        let (x, y, w, h) = fit_bounds(second, (0, 0), (0.0, 0.0), (3840.0, 1080.0));
        assert_eq!((x, y, w, h), (-1920, 250, 1920, 540));
    }

    #[test]
    fn what_outlives_a_window_hears_before_it_is_destroyed() {
        let source = include_str!("win.rs");
        let arm = &source[source.find("        WM_CLOSE => {").expect("the close")..];
        let arm = &arm[..arm.find("        WM_DESTROY => {").expect("its end")];
        // The hook, then DefWindowProc, which destroys the window.
        assert!(arm.contains("hook(hwnd);") && !arm.contains("return"), "{arm}");
    }

    // Assumes nobody holds the left mouse button while the tests run. Without the guard a
    // post to a null HWND lands in this thread's queue and returns true.
    #[test]
    fn no_move_or_resize_loop_without_the_left_button_down() {
        assert!(!begin_drag(HWND::default()));
        assert!(!begin_resize(HWND::default(), "nw", false));
        assert!(!begin_resize(HWND::default(), "se", true));
    }

    #[test]
    fn a_minimized_or_hidden_window_is_not_seen() {
        assert!(page_can_be_seen(true, false));
        assert!(!page_can_be_seen(true, true)); // minimized
        assert!(!page_can_be_seen(false, false)); // hidden in the tray
        assert!(!page_can_be_seen(false, true));
    }
}
