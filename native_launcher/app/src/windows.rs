//! The launcher's own windows: the main window and its splash, the wake window, the
//! backend's pop-out windows (`window_open` / `window_close` / `window_raise`), and the
//! native window ops the page asks for, and the right-click menu over typed text. A child
//! of `ui` (it reads the UI state).

use std::cell::{Cell, RefCell};
use std::collections::HashMap;

use serde_json::{json, Value};
use shim::{Chrome, NativeOp};
use webview2_com::Microsoft::Web::WebView2::Win32::*;
use webview2_com::{
    take_pwstr, AcceleratorKeyPressedEventHandler, ContextMenuRequestedEventHandler, ExecuteScriptCompletedHandler, WebMessageReceivedEventHandler,
    WebResourceRequestedEventHandler,
};
use windows::core::{w, Interface, BOOL, HSTRING, PCWSTR, PWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, GetLastInputInfo, LASTINPUTINFO, VK_CONTROL, VK_F11, VK_MENU, VK_SHIFT};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::start::shows_other_ducky;
use crate::{spell, trim};

use super::{drain_backend, hook_page, ms_since, note_hidden, on_page_host, with, TITLE, WM_WAKE};

/// A pop-out window the backend opened.
pub(super) struct Extra {
    pub(super) hwnd: HWND,
    /// Set once its about:blank loaded and the shim is in.
    pub(super) webview: Option<ICoreWebView2>,
    /// The page it shows: loaded again when its WebView2 is rebuilt.
    pub(super) url: String,
    /// This window's own reloads after its page died or hung: another window's crashes
    /// never use them up.
    pub(super) reloads: window::recover::ReloadBudget,
    pub(super) seen: Seen,
}

/// Left, top, width, height on the desktop.
type Place = (i32, i32, i32, i32);

/// How much of a pop-out the person sees. `window_open` asks for less than all of it with
/// `hidden` (loaded ahead, for a tab still to come) or `unseen` (its tab is being drawn).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Seen {
    /// Not shown at all: no taskbar button, no focus, and its page draws nothing.
    Hidden,
    /// Shown beside the monitors, because a page draws only in a window that is shown. It
    /// goes to this place at `window_raise`.
    Drawing(Place),
    Shown,
}

impl Seen {
    /// After `window_open`: only a hidden window is placed, any other keeps its own place.
    fn opened(self, hidden: bool, unseen: bool, place: Place) -> Seen {
        match self {
            Seen::Hidden if hidden => Seen::Hidden,
            Seen::Hidden if unseen => Seen::Drawing(place),
            Seen::Hidden => Seen::Shown,
            seen => seen,
        }
    }

    /// After `window_raise`: a window with no tab yet stays hidden.
    fn raised(self) -> Seen {
        match self {
            Seen::Hidden => Seen::Hidden,
            _ => Seen::Shown,
        }
    }
}

/// The pop-out windows by the backend's window id.
#[derive(Default)]
pub(super) struct Registry {
    by_wid: HashMap<String, Extra>,
}

impl Registry {
    /// Does `window_open` for `wid` need a new window? No while its window is `alive`; a
    /// window the person closed (Alt+F4) is forgotten and made again.
    fn wants_new(&mut self, wid: &str, alive: impl Fn(&Extra) -> bool) -> bool {
        match self.by_wid.get(wid) {
            Some(e) if alive(e) => false,
            Some(_) => {
                self.by_wid.remove(wid);
                true
            }
            None => true,
        }
    }

    fn insert(&mut self, wid: &str, e: Extra) {
        self.by_wid.insert(wid.to_string(), e);
    }

    fn remove(&mut self, wid: &str) -> Option<Extra> {
        self.by_wid.remove(wid)
    }

    pub(super) fn get(&self, wid: &str) -> Option<&Extra> {
        self.by_wid.get(wid)
    }

    pub(super) fn is_empty(&self) -> bool {
        self.by_wid.is_empty()
    }
}

/// The pop-out whose window is `hwnd`.
pub(super) fn wid_of(hwnd: HWND) -> Option<String> {
    with(|u| u.extras.by_wid.iter().find(|(_, e)| e.hwnd == hwnd).map(|(wid, _)| wid.clone())).flatten()
}

/// The backend started again and knows nothing of its windows: one loaded ahead goes, one that
/// was about to show does.
pub(super) fn settle_unseen() {
    let all: Vec<(String, HWND, Seen)> =
        with(|u| u.extras.by_wid.iter().map(|(wid, e)| (wid.clone(), e.hwnd, e.seen)).collect()).unwrap_or_default();
    for (wid, hwnd, seen) in all {
        match seen {
            Seen::Hidden => {
                with(|u| u.extras.remove(&wid));
                unsafe {
                    let _ = DestroyWindow(hwnd);
                }
            }
            Seen::Drawing(_) => raise_extra(&wid),
            Seen::Shown => {}
        }
    }
}

/// May pop-out `wid`'s page reload now (its own `ReloadBudget`)? No for a window gone.
pub(super) fn extra_reload_due(wid: &str) -> bool {
    let now = std::time::Instant::now();
    with(|u| u.extras.by_wid.get_mut(wid).map(|e| e.reloads.allow(now))).flatten().unwrap_or(false)
}

/// Every pop-out by id, and whether its window is still open.
pub(super) fn popouts() -> Vec<(String, bool)> {
    let all: Vec<(String, HWND)> =
        with(|u| u.extras.by_wid.iter().map(|(w, e)| (w.clone(), e.hwnd)).collect()).unwrap_or_default();
    all.into_iter().map(|(w, h)| (w, unsafe { IsWindow(Some(h)).as_bool() })).collect()
}

/// WebView2's browser died: pop-out `wid` gets a new control on its page, hooked as its
/// first one was ([`hook_extra`]). Never shows the window: a hidden one stays hidden.
pub(super) fn rebuild_extra(wid: &str) -> bool {
    let Some((hwnd, url)) = with(|u| {
        u.extras.by_wid.get_mut(wid).map(|e| {
            e.webview = None;
            (e.hwnd, e.url.clone())
        })
    })
    .flatten() else {
        return false;
    };
    let key = wid.to_string();
    window::win::rebuild(hwnd, "about:blank", Box::new(move |_ok, hwnd| hook_extra(&key, url, hwnd))).is_ok()
}

/// What the page of another Ducky's window asks of this one (`remote/directTransport.ts`).
const LINK_CALL: &str = "/__panel_api/ducky_link_rtc_connect";

/// A pop-out's control finished about:blank: the secret, the shim and page calls (with the
/// crash handler), file drops, F11, then its page.
fn hook_extra(wid: &str, url: String, hwnd: HWND) {
    if let Some(wv) = window::win::webview(hwnd) {
        let _ = send_local_secret(&wv, shows_other_ducky(wid).then_some(LINK_CALL));
        let _ = hook_page(&wv, Some(wid.to_string()));
        let _ = hook_drops(&wv, Some(wid.to_string()));
        if let Some(control) = window::win::control(hwnd) {
            let own = wid.to_string();
            let _ = hook_f11(&control, move || Some(own.clone()));
        }
        with(|u| u.extras.by_wid.get_mut(wid).map(|e| e.webview = Some(wv.clone())));
        unsafe {
            let _ = wv.Navigate(&HSTRING::from(url));
        }
    }
}

/// F11 as if it was pressed in the window's own page (`utils/zen.ts`).
const PRESS_F11: &str = "window.dispatchEvent(new KeyboardEvent('keydown', {key: 'F11', bubbles: true, cancelable: true}))";

/// F11 switches a focus window's zen mode wherever the keyboard is in it: a website and a plugin's
/// panel keep their keys to themselves, so its page would not hear of this one. `whose`: the window
/// `control` is in now, None while its page needs the key itself.
pub(super) fn hook_f11(control: &ICoreWebView2Controller, whose: impl Fn() -> Option<String> + 'static) -> windows::core::Result<()> {
    let pressed = AcceleratorKeyPressedEventHandler::create(Box::new(move |_, args: Option<ICoreWebView2AcceleratorKeyPressedEventArgs>| unsafe {
        let Some(a) = args else { return Ok(()) };
        let mut key = 0;
        a.VirtualKey(&mut key)?;
        if key != u32::from(VK_F11.0) || [VK_CONTROL, VK_SHIFT, VK_MENU].iter().any(|held| GetKeyState(i32::from(held.0)) < 0) {
            return Ok(());
        }
        let Some(wid) = whose().filter(|wid| wid.starts_with("focus-")) else { return Ok(()) };
        a.SetHandled(true)?;
        let mut kind = COREWEBVIEW2_KEY_EVENT_KIND::default();
        a.KeyEventKind(&mut kind)?;
        let mut keys = COREWEBVIEW2_PHYSICAL_KEY_STATUS::default();
        a.PhysicalKeyStatus(&mut keys)?;
        if kind == COREWEBVIEW2_KEY_EVENT_KIND_KEY_DOWN && !keys.WasKeyDown.as_bool() {
            // WebView2 waits for this event to end and takes no call meanwhile.
            super::capture::on_ui_from(super::wake_hwnd(), move || run_js(&wid, PRESS_F11));
        }
        Ok(())
    }));
    unsafe { control.add_AcceleratorKeyPressed(&pressed, &mut Default::default()) }
}

/// A script for the page of window `wid` ("main": the main one).
fn run_js(wid: &str, js: &str) {
    if let Some((_, Some(page))) = super::window_of(wid).filter(|_| !js.is_empty()) {
        let done = ExecuteScriptCompletedHandler::create(Box::new(|_, _| Ok(())));
        unsafe {
            let _ = page.ExecuteScript(&HSTRING::from(js), &done);
        }
    }
}

/// `window_open` / `window_close` / `window_raise` / `window_js` from the backend.
pub(super) fn on_window_event(name: &str, data: &Value) {
    let Some(wid) = data.get("wid").and_then(Value::as_str).filter(|w| !w.is_empty()) else {
        return;
    };
    match name {
        "window_open" => open_extra(wid, data),
        "window_close" => {
            super::panes::window_closing(wid);
            if let Some(e) = with(|u| u.extras.remove(wid)).flatten() {
                unsafe {
                    let _ = DestroyWindow(e.hwnd);
                }
            }
        }
        "window_js" => run_js(wid, data.get("js").and_then(Value::as_str).unwrap_or_default()),
        _ => raise_extra(wid),
    }
}

thread_local! {
    /// The window being made by [`create_hidden`] and the window procedure it came with.
    static HELD: Cell<Option<(isize, isize)>> = const { Cell::new(None) };
}

/// The window class of `window::win`.
const WINDOW_CLASS: &str = "DuckyLauncherWindow";

/// `window::win::create` shows its window and gives it the focus. This one makes it and shows
/// nothing: a tab is being dragged, and the window that has the focus keeps it. Without the
/// hook it shows for a moment, as any other.
fn create_hidden(opts: window::win::WindowOptions) -> windows::core::Result<HWND> {
    unsafe {
        let thread = with(|u| GetWindowThreadProcessId(u.msg_hwnd, None)).unwrap_or(0);
        // Thread 0 would mean every program's windows.
        let hook = if thread == 0 { None } else { SetWindowsHookExW(WH_CBT, Some(hold_window), None, thread).ok() };
        let made = window::win::create(opts);
        if let Some(hook) = hook {
            let _ = UnhookWindowsHookEx(hook);
        } else if let Ok(hwnd) = &made {
            let _ = ShowWindow(*hwnd, SW_HIDE);
        }
        if let Some((hwnd, before)) = HELD.take() {
            SetWindowLongPtrW(HWND(hwnd as _), GWLP_WNDPROC, before);
        }
        made
    }
}

/// Hears of the new window before it is there: its messages go through [`held_proc`], and it
/// is not activated.
unsafe extern "system" fn hold_window(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let hwnd = HWND(wp.0 as _);
    if code == HCBT_CREATEWND as i32 && HELD.get().is_none() {
        let mut class = [0u16; 64];
        let len = GetClassNameW(hwnd, &mut class).max(0) as usize;
        if String::from_utf16_lossy(&class[..len]) == WINDOW_CLASS {
            let before = GetWindowLongPtrW(hwnd, GWLP_WNDPROC);
            HELD.set(Some((wp.0 as isize, before)));
            SetWindowLongPtrW(hwnd, GWLP_WNDPROC, held_proc as *const () as isize);
        }
    }
    if code == HCBT_ACTIVATE as i32 && HELD.get().is_some_and(|(held, _)| held == wp.0 as isize) {
        return LRESULT(1);
    }
    CallNextHookEx(None, code, wp, lp)
}

/// The window's own procedure, but a show only changes nothing.
unsafe extern "system" fn held_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == WM_WINDOWPOSCHANGING && lp.0 != 0 {
        let pos = &mut *(lp.0 as *mut WINDOWPOS);
        if pos.flags.0 & SWP_SHOWWINDOW.0 != 0 {
            pos.flags = SET_WINDOW_POS_FLAGS((pos.flags.0 & !SWP_SHOWWINDOW.0) | SWP_NOACTIVATE.0 | SWP_NOZORDER.0);
        }
    }
    let before = HELD.get().map_or(0, |(_, before)| before);
    // SAFETY: `before` is the window crate's WNDPROC the class came with (0: none, and Windows'
    // own procedure takes it).
    match std::mem::transmute::<isize, WNDPROC>(before) {
        None => DefWindowProcW(hwnd, msg, wp, lp),
        before => CallWindowProcW(before, hwnd, msg, wp, lp),
    }
}

/// So much of a window's width and height stays on the monitor it opens on.
const KEPT_ON: (i32, i32) = (120, 40);

/// `place`, moved so that its tab row can be reached on the monitor with this work area.
fn kept_on(work: RECT, (x, y, w, h): Place) -> Place {
    let x = x.min(work.right - KEPT_ON.0).max(work.left - w + KEPT_ON.0);
    let y = y.min(work.bottom - KEPT_ON.1).max(work.top);
    (x, y, w, h)
}

fn work_area_at(x: i32, y: i32) -> Option<RECT> {
    let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
    unsafe { GetMonitorInfoW(MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST), &mut mi).as_bool() }.then_some(mi.rcWork)
}

/// Where `window_open` wants `hwnd`; what it doesn't say stays as it is.
fn place_for(hwnd: HWND, data: &Value) -> Place {
    let mut r = RECT::default();
    unsafe {
        let _ = GetWindowRect(hwnd, &mut r);
    }
    let num = |k: &str, as_is: i32| data.get(k).and_then(Value::as_f64).map_or(as_is, |f| f.round() as i32);
    let place = (num("x", r.left), num("y", r.top), num("w", r.right - r.left), num("h", r.bottom - r.top));
    match work_area_at(place.0 + KEPT_ON.0, place.1 + KEPT_ON.1) {
        Some(work) => kept_on(work, place),
        None => place,
    }
}

fn put(hwnd: HWND, (x, y, w, h): Place) {
    unsafe {
        let _ = SetWindowPos(hwnd, None, x, y, w, h, SWP_NOZORDER | SWP_NOACTIVATE);
    }
}

/// `window_open`: a new window, or the one loaded ahead as `wid` gets its title and place. A
/// window the person sees already comes to the front.
fn open_extra(wid: &str, data: &Value) {
    let (hidden, unseen) = (data["hidden"] == true, data["unseen"] == true);
    let alive = |e: &Extra| unsafe { IsWindow(Some(e.hwnd)).as_bool() };
    if !with(|u| u.extras.wants_new(wid, alive)).unwrap_or(false) {
        let ahead = with(|u| u.extras.get(wid).filter(|e| e.seen == Seen::Hidden).map(|e| e.hwnd)).flatten();
        let Some(hwnd) = ahead else {
            return raise_extra(wid);
        };
        if hidden {
            return;
        }
        if let Some(url) = data.get("url").and_then(Value::as_str) {
            // Its page is there and stays. A rebuilt one loads the tab's own address.
            let url = crate::start::own_page(url, super::ui_port());
            with(|u| u.extras.by_wid.get_mut(wid).map(|e| e.url = url));
        }
        unsafe {
            let _ = SetWindowTextW(hwnd, &HSTRING::from(data.get("title").and_then(Value::as_str).unwrap_or(TITLE)));
        }
        return show_opened(wid, unseen, place_for(hwnd, data));
    }
    let Some(url) = data.get("url").and_then(Value::as_str).map(|url| crate::start::own_page(url, super::ui_port())) else {
        return;
    };
    let title = data.get("title").and_then(Value::as_str).unwrap_or(TITLE).to_string();
    let key = wid.to_string();
    let page = url.clone();
    let opts = window::win::WindowOptions {
        title,
        width: bounds::DEFAULT_WIDTH,
        height: bounds::DEFAULT_HEIGHT,
        // Same folder and browser args as the main window: one WebView2 browser process.
        profile_dir: window::profile_dir(None, |k| std::env::var(k).ok()),
        url: "about:blank".into(),
        debug_port: window::debug_port_from_env(std::env::var(window::config::DEBUG_PORT_ENV).ok().as_deref()),
        hit: Default::default(),
        on_painted: Some(Box::new(move |_ok, hwnd| hook_extra(&key, page, hwnd))),
        on_webview_error: None,
        quit_on_close: false,
    };
    let later = hidden || unseen;
    let Ok(hwnd) = (if later { create_hidden(opts) } else { window::win::create(opts) }) else {
        return;
    };
    let place = place_for(hwnd, data);
    put(hwnd, place);
    wear_link_icon(hwnd);
    // The backend finds this window by this number (pane_host.wid_mark) to put browser panes in it.
    let mark = wid.rsplit('-').next().filter(|_| !shows_other_ducky(wid));
    if let Some(mark) = mark.and_then(|hex| isize::from_str_radix(hex, 16).ok()) {
        unsafe {
            let _ = SetPropW(hwnd, w!("DuckyPopoutWid"), Some(HANDLE(mark as *mut _)));
        }
    }
    let seen = if later { Seen::Hidden } else { Seen::Shown };
    with(|u| u.extras.insert(wid, Extra { hwnd, webview: None, url, reloads: Default::default(), seen }));
    if unseen && !hidden {
        show_opened(wid, true, place);
    }
}

/// A hidden window gets its tab: drawn beside the monitors first (`unseen`), or shown at once.
fn show_opened(wid: &str, unseen: bool, place: Place) {
    let Some((hwnd, seen)) = with(|u| {
        u.extras.by_wid.get_mut(wid).map(|e| {
            e.seen = e.seen.opened(false, unseen, place);
            (e.hwnd, e.seen)
        })
    })
    .flatten() else {
        return;
    };
    if seen == Seen::Shown {
        put(hwnd, place);
        return raise_extra(wid);
    }
    unsafe {
        // At its own size already, so nothing in it moves when it comes over.
        let beside = GetSystemMetrics(SM_XVIRTUALSCREEN) + GetSystemMetrics(SM_CXVIRTUALSCREEN) + KEPT_ON.0;
        put(hwnd, (beside, place.1, place.2, place.3));
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
    }
}

fn raise_extra(wid: &str) {
    let Some((h, before, seen)) = with(|u| {
        u.extras.by_wid.get_mut(wid).map(|e| {
            let before = e.seen;
            e.seen = before.raised();
            (e.hwnd, before, e.seen)
        })
    })
    .flatten() else {
        return;
    };
    if seen == Seen::Hidden {
        return;
    }
    unsafe {
        if let Seen::Drawing(place) = before {
            put(h, place);
            // A monitor with another scale answered that move with a size of its own.
            put(h, place);
            let _ = SetWindowPos(h, Some(HWND_TOP), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE);
        }
        let _ = ShowWindow(h, if IsIconic(h).as_bool() { SW_RESTORE } else { SW_SHOW });
        let _ = SetForegroundWindow(h);
    }
    // Typing goes on in the tab that came with the window: into its website, else into Ducky's page.
    if !super::panes::takes_keyboard(wid) {
        window::win::focus_page(h);
    }
}

// --- the icon shows the link to UEFN (tray_icon.py, set_window_icon_hwnd) ------------------

/// Red glasses: no link. Blue ones: the listener is stuck. With a link: the program's own icon.
const OFFLINE_PNG: &[u8] = include_bytes!("../../../ducky_app/frontend/ui_web/web/public/OfflineMCPIcon.png");
const WEDGED_PNG: &[u8] = include_bytes!("../../../ducky_app/frontend/ui_web/web/public/WedgedMCPIcon.png");

/// A state's icon for the taskbar and tray (big) and for title bars (small).
pub(super) type LinkIcon = (HICON, HICON);

fn link_png(mode: &str) -> Option<&'static [u8]> {
    match mode {
        "online" => None,
        "wedged" => Some(WEDGED_PNG),
        _ => Some(OFFLINE_PNG),
    }
}

fn link_icon(png: &[u8]) -> Option<LinkIcon> {
    // 0x00030000: the icon format's version. Windows reads a PNG as an icon since Vista.
    let at = |px: i32| unsafe { CreateIconFromResourceEx(png, true, 0x0003_0000, px, px, LR_DEFAULTCOLOR) }.ok();
    let (big, small) = unsafe { (GetSystemMetrics(SM_CXICON), GetSystemMetrics(SM_CXSMICON)) };
    Some((at(big)?, at(small)?))
}

/// The backend's `uefn_mode` (online, wedged, offline): the tray and every window wear it, the
/// ones opened later too ([`wear_link_icon`]).
pub(super) fn show_link(mode: &str) {
    let icon = link_png(mode).and_then(link_icon);
    let Some((old, tray, own, all)) = with(|u| {
        let all: Vec<HWND> = u.main.into_iter().chain(u.extras.by_wid.values().map(|e| e.hwnd)).collect();
        (std::mem::replace(&mut u.link_icon, icon), u.tray.clone(), u.tray_icon, all)
    }) else {
        return;
    };
    if let Some(tray) = tray {
        tray.set_icon(icon.map_or(own, |(big, _)| big.0));
    }
    for hwnd in all {
        wear_link_icon(hwnd);
    }
    // Nothing shows the last state's icons any more.
    if let Some((big, small)) = old {
        unsafe {
            let _ = DestroyIcon(big);
            let _ = DestroyIcon(small);
        }
    }
}

/// The link's icon on `hwnd`; none (a link): the window class's own, the program's.
fn wear_link_icon(hwnd: HWND) {
    let (big, small) = with(|u| u.link_icon).flatten().unwrap_or_default();
    unsafe {
        for (kind, icon) in [(ICON_BIG, big), (ICON_SMALL, small)] {
            SendMessageW(hwnd, WM_SETICON, Some(WPARAM(kind as usize)), Some(LPARAM(icon.0 as isize)));
        }
    }
}

// --- the right-click menu over typed text (webview_native_menu.py) ------------------------

/// Browser-page commands that make no sense in Ducky's own text boxes.
const MENU_DROP: &[&str] = &[
    "back", "forward", "reload", "saveAs", "print", "createQrCode", "inspectElement",
    "share", "webCapture", "openLinkInNewWindow", "saveLinkAs", "copyLinkLocation",
];

/// One row of WebView2's menu.
enum MenuRow {
    Command { name: String, label: String, id: i32, enabled: bool },
    Separator,
    Other,
}

/// The rows the page shows, in WebView2's order (`webview_native_menu.menu_items`):
/// commands minus [`MENU_DROP`], `&` accelerators removed, separators between groups only.
fn menu_rows(items: &[MenuRow]) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    for item in items {
        match item {
            MenuRow::Separator if out.last().is_some_and(|r| r.get("separator").is_none()) => {
                out.push(json!({"separator": true}));
            }
            MenuRow::Command { name, label, id, enabled } if !MENU_DROP.contains(&name.as_str()) => {
                let label = label.replace("&&", "\0").replace('&', "").replace('\0', "&");
                if !label.trim().is_empty() {
                    out.push(json!({"id": id, "label": label, "enabled": enabled}));
                }
            }
            _ => {}
        }
    }
    while out.last().is_some_and(|r| r.get("separator").is_some()) {
        out.pop();
    }
    out
}

/// The pick id for Add to dictionary (`webview_native_menu.ADD_WORD`).
const ADD_WORD: i32 = -2;

/// The word Chromium selected under the right-click, when WebView2 sent no spelling rows of
/// its own (`webview_native_menu._misspelled_word`): with Windows' spell checker they arrive
/// after this event, so the menu relayed to the page never has them.
fn misspelled_word(items: &[MenuRow], selection: &str) -> Option<String> {
    if items.iter().any(|i| matches!(i, MenuRow::Command { name, .. } if name == "addToDictionary")) {
        return None;
    }
    let word = selection.trim();
    let len = word.chars().count();
    (len > 0 && len <= 64 && !word.chars().any(char::is_whitespace)).then(|| word.to_string())
}

/// The rows above WebView2's own (`webview_native_menu.spelling_rows`): Windows' fixes (the
/// page types a picked one over the selected word), Add to dictionary and a separator. None
/// when the word is spelled right.
fn spelling_rows(fixes: Option<&[String]>) -> Vec<Value> {
    let Some(fixes) = fixes else {
        return Vec::new();
    };
    let mut rows: Vec<Value> =
        fixes.iter().map(|fix| json!({"id": -1, "label": fix, "enabled": true, "replace": fix})).collect();
    if rows.is_empty() {
        rows.push(json!({"id": -1, "label": "No suggestions", "enabled": false}));
    }
    rows.push(json!({"separator": true}));
    rows.push(json!({"id": ADD_WORD, "label": "Add to dictionary", "enabled": true}));
    rows.push(json!({"separator": true}));
    rows
}

thread_local! {
    /// The one menu the page has open: its token, WebView2's event, its deferral, and the
    /// misspelled word its spelling rows are for (empty: none).
    static MENU: RefCell<Option<(String, ICoreWebView2ContextMenuRequestedEventArgs, ICoreWebView2Deferral, String)>> =
        const { RefCell::new(None) };
    static MENU_SEQ: Cell<u64> = const { Cell::new(0) };
}

unsafe fn read_menu(items: &ICoreWebView2ContextMenuItemCollection) -> windows::core::Result<Vec<MenuRow>> {
    let mut n = 0u32;
    items.Count(&mut n)?;
    let mut out = Vec::new();
    for i in 0..n {
        let item = items.GetValueAtIndex(i)?;
        let mut kind = COREWEBVIEW2_CONTEXT_MENU_ITEM_KIND::default();
        item.Kind(&mut kind)?;
        out.push(match kind {
            COREWEBVIEW2_CONTEXT_MENU_ITEM_KIND_SEPARATOR => MenuRow::Separator,
            COREWEBVIEW2_CONTEXT_MENU_ITEM_KIND_COMMAND => {
                let (mut name, mut label) = (PWSTR::null(), PWSTR::null());
                let (mut id, mut enabled) = (0i32, BOOL::default());
                item.Name(&mut name)?;
                item.Label(&mut label)?;
                item.CommandId(&mut id)?;
                item.IsEnabled(&mut enabled)?;
                MenuRow::Command { name: take_pwstr(name), label: take_pwstr(label), id, enabled: enabled.as_bool() }
            }
            _ => MenuRow::Other,
        });
    }
    Ok(out)
}

/// Right-click on text you can edit: WebView2's own menu goes to the page (Ducky's
/// `NativeTextMenu`), topped with Windows' spelling fixes for the word under the click; the
/// pick comes back as `native_menu_pick` ([`menu_pick`]).
/// `hide_others`: no browser menu (Back, Reload, Inspect) anywhere else.
/// Nov 18 2026: a misspelled word had its red underline but the menu only Cut / Copy / Paste;
/// the fixes were in the Python window alone (`webview_native_menu.py`).
pub(super) fn hook_menu(webview: &ICoreWebView2, hide_others: bool) -> windows::core::Result<()> {
    let wv11: ICoreWebView2_11 = webview.cast()?;
    let handler = ContextMenuRequestedEventHandler::create(Box::new(
        move |sender: Option<ICoreWebView2>, args: Option<ICoreWebView2ContextMenuRequestedEventArgs>| {
            let (Some(page), Some(args)) = (sender, args) else {
                return Ok(());
            };
            unsafe {
                let target = args.ContextMenuTarget()?;
                let mut editable = BOOL::default();
                target.IsEditable(&mut editable)?;
                let items = if editable.as_bool() { read_menu(&args.MenuItems()?)? } else { Vec::new() };
                let mut rows = menu_rows(&items);
                if !rows.iter().any(|r| r.get("id").is_some()) {
                    if hide_others {
                        args.SetHandled(true)?;
                    }
                    return Ok(());
                }
                let mut selection = PWSTR::null();
                let word = match target.SelectionText(&mut selection) {
                    Ok(()) if !selection.is_null() => misspelled_word(&items, &take_pwstr(selection)),
                    _ => None,
                };
                let spelling = spelling_rows(word.as_deref().and_then(spell::fixes).as_deref());
                let word = if spelling.is_empty() { String::new() } else { word.unwrap_or_default() };
                rows.splice(0..0, spelling);
                let deferral = args.GetDeferral()?;
                args.SetHandled(true)?;
                let token = format!("m{}", MENU_SEQ.with(|s| s.replace(s.get() + 1)));
                // One menu at a time: one left open gives WebView2 its event back.
                let open = (token.clone(), args, deferral, word);
                if let Some((_, _, old, _)) = MENU.with(|m| m.borrow_mut().replace(open)) {
                    let _ = old.Complete();
                }
                let payload = json!({"type": "native_menu", "token": token, "items": rows});
                let js = format!("window.__uefnPanelPush && window.__uefnPanelPush({payload})");
                let done = ExecuteScriptCompletedHandler::create(Box::new(|_, _| Ok(())));
                page.ExecuteScript(&HSTRING::from(js), &done)?;
            }
            Ok(())
        },
    ));
    let mut token = Default::default();
    unsafe { wv11.add_ContextMenuRequested(&handler, &mut token) }
}

/// The page's answer to menu `token`: run WebView2's `command_id` (Paste...), add the word to
/// the dictionary ([`ADD_WORD`]), or nothing (-1: a spelling fix the page typed itself). False
/// when that menu is not the open one.
fn menu_pick(token: &str, command_id: i32) -> bool {
    let open = MENU.with(|m| {
        let mut m = m.borrow_mut();
        if m.as_ref().is_some_and(|(t, ..)| t == token) {
            m.take()
        } else {
            None
        }
    });
    let Some((_, args, deferral, word)) = open else {
        return false;
    };
    unsafe {
        if command_id >= 0 {
            let _ = args.SetSelectedCommandId(command_id);
        } else if command_id == ADD_WORD && !word.is_empty() {
            spell::add_word(&word);
        }
        let _ = deferral.Complete();
    }
    true
}

/// The window op on `h` (the main window or the pop-out that asked).
pub(super) fn native_op(op: NativeOp, h: Option<HWND>) -> Value {
    if let NativeOp::MenuPick { token, command_id } = &op {
        return json!({"ok": menu_pick(token, *command_id)});
    }
    let Some(h) = h else {
        return Value::Null;
    };
    unsafe {
        match op {
            NativeOp::GetWindowBounds => {
                let mut r = RECT::default();
                let _ = GetWindowRect(h, &mut r);
                let scale = GetDpiForWindow(h).max(96) as f64 / 96.0;
                json!({"x": r.left, "y": r.top, "width": r.right - r.left, "height": r.bottom - r.top, "scale": scale})
            }
            NativeOp::SetWindowBounds { x, y, width, height } => {
                let _ = SetWindowPos(h, None, x, y, width, height, SWP_NOZORDER | SWP_NOACTIVATE);
                Value::Null
            }
            NativeOp::UsesNativeWindowChrome => json!(true),
            NativeOp::BeginMove => json!(window::win::begin_drag(h)),
            NativeOp::BeginResize { edge, double_click } => json!(window::win::begin_resize(h, &edge, double_click)),
            NativeOp::ShowMenu => json!(window::win::show_menu(h)),
            NativeOp::IsMaximized => json!(IsZoomed(h).as_bool()),
            NativeOp::ToggleMaximize => {
                let _ = ShowWindow(h, if IsZoomed(h).as_bool() { SW_RESTORE } else { SW_MAXIMIZE });
                json!(IsZoomed(h).as_bool())
            }
            NativeOp::Minimize => {
                let _ = ShowWindow(h, SW_MINIMIZE);
                Value::Null
            }
            NativeOp::Hide => {
                let _ = ShowWindow(h, SW_HIDE);
                Value::Null
            }
            NativeOp::MenuPick { .. } => Value::Null,
            NativeOp::Chrome(op) => {
                match op {
                    Chrome::Minimize => {
                        let _ = ShowWindow(h, SW_MINIMIZE);
                    }
                    Chrome::Maximize(on) => {
                        let _ = ShowWindow(h, if on { SW_MAXIMIZE } else { SW_RESTORE });
                    }
                    Chrome::Fullscreen(on) => window::win::set_fullscreen(h, on),
                    Chrome::Fit { picture, pad } => window::win::fit_picture(h, picture, pad),
                    // Posted: the page that asked is still being answered.
                    Chrome::Close => {
                        let _ = PostMessageW(Some(h), WM_CLOSE, WPARAM(0), LPARAM(0));
                    }
                }
                Value::Null
            }
            NativeOp::OpenDevtools => {
                let wv = with(|u| if u.main == Some(h) { u.webview.clone() } else { u.extras.by_wid.values().find(|e| e.hwnd == h).and_then(|e| e.webview.clone()) }).flatten();
                let opened = wv.is_some_and(|wv| {
                    if let Ok(settings) = wv.Settings() {
                        let _ = settings.SetAreDevToolsEnabled(true);
                    }
                    wv.OpenDevToolsWindow().is_ok()
                });
                json!({"ok": opened})
            }
            NativeOp::DroppedFiles { names } => {
                let taken = DROPPED.with(|d| shim::take_dropped(&mut d.borrow_mut(), &names));
                json!({"ok": true, "files": taken.iter().map(|p| shim::dropped_file_ref(p)).collect::<Vec<_>>()})
            }
        }
    }
}

thread_local! {
    /// The last drop's real paths no panel has taken yet (`consume_dropped_file_paths`).
    static DROPPED: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

/// Files dropped from Explorer on a window's page (`wid` None: the main one). `shim.js`
/// posts `{"t":"drop","id"}` with the dropped `File` objects; their real paths become a
/// `file_drop_import` call under that id (copied into the tree's folder, opened in the
/// editor, or nothing on the chat), whose answer `shim.js` turns into the page's event.
/// `hook_page`'s own handler sees the same message and leaves it (not a call).
fn hook_drops(webview: &ICoreWebView2, wid: Option<String>) -> windows::core::Result<()> {
    let handler = WebMessageReceivedEventHandler::create(Box::new(move |_, args: Option<ICoreWebView2WebMessageReceivedEventArgs>| {
        let Some(a) = args else {
            return Ok(());
        };
        let mut p = PWSTR::null();
        if unsafe { a.TryGetWebMessageAsString(&mut p) }.is_err() {
            return Ok(());
        }
        let Some(id) = shim::drop_message_id(&take_pwstr(p)) else {
            return Ok(());
        };
        let paths = dropped_paths(&a);
        DROPPED.with(|d| *d.borrow_mut() = paths.clone());
        super::on_page_message(wid.as_deref(), &shim::drop_call_message(&id, &paths));
        Ok(())
    }));
    let mut token = Default::default();
    unsafe { webview.add_WebMessageReceived(&handler, &mut token) }
}

/// The paths of the `File` objects posted with a message (`postMessageWithAdditionalObjects`);
/// none on a WebView2 too old to post them.
fn dropped_paths(args: &ICoreWebView2WebMessageReceivedEventArgs) -> Vec<String> {
    let Ok(objects) = args.cast::<ICoreWebView2WebMessageReceivedEventArgs2>().and_then(|a| unsafe { a.AdditionalObjects() }) else {
        return Vec::new();
    };
    let mut count = 0u32;
    if unsafe { objects.Count(&mut count) }.is_err() {
        return Vec::new();
    }
    (0..count)
        .filter_map(|i| {
            let file = unsafe { objects.GetValueAtIndex(i) }.ok()?.cast::<ICoreWebView2File>().ok()?;
            let mut p = PWSTR::null();
            unsafe { file.Path(&mut p) }.ok()?;
            Some(take_pwstr(p)).filter(|path| !path.is_empty())
        })
        .collect()
}

pub(super) fn create_msg_window() -> windows::core::Result<HWND> {
    unsafe {
        let instance: HINSTANCE = GetModuleHandleW(None)?.into();
        let class = w!("DuckyLauncherWake");
        let wc = WNDCLASSW { lpfnWndProc: Some(msg_proc), hInstance: instance, lpszClassName: class, ..Default::default() };
        RegisterClassW(&wc);
        CreateWindowExW(Default::default(), class, PCWSTR::null(), Default::default(), 0, 0, 0, 0, Some(HWND_MESSAGE), None, Some(instance), None)
    }
}

unsafe extern "system" fn msg_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == WM_WAKE {
        drain_backend();
        return LRESULT(0);
    }
    DefWindowProcW(hwnd, msg, wp, lp)
}

/// The main window (dark at once), its splash child, saved bounds; WebView2 starts on
/// about:blank so the shim is in place before the real page loads.
pub(super) fn create_main() -> windows::core::Result<HWND> {
    let show_splash = with(|u| u.splash.visible()).unwrap_or_default();
    let opts = window::win::WindowOptions {
        title: TITLE.to_string(),
        width: bounds::DEFAULT_WIDTH,
        height: bounds::DEFAULT_HEIGHT,
        profile_dir: window::profile_dir(None, |k| std::env::var(k).ok()),
        url: "about:blank".into(),
        debug_port: window::debug_port_from_env(std::env::var(window::config::DEBUG_PORT_ENV).ok().as_deref()),
        hit: Default::default(),
        on_painted: Some(Box::new(|_ok, hwnd| hook_main_control(hwnd))),
        on_webview_error: None,
        quit_on_close: true,
    };
    let hwnd = window::win::create(opts)?;
    unsafe {
        let saved = bounds::get_bounds(&bounds::default_path(), bounds::MAIN_KEY);
        let b = bounds::initial_bounds(saved, &bounds::work_areas());
        let _ = SetWindowPos(hwnd, None, b.x, b.y, b.width, b.height, SWP_NOZORDER | SWP_NOACTIVATE);
        let prev = SetWindowLongPtrW(hwnd, GWLP_WNDPROC, main_proc as *const () as isize);
        SetTimer(Some(hwnd), TRIM_TIMER, TRIM_EVERY_MS, None);
        let splash = if show_splash { create_splash(hwnd).ok() } else { None };
        with(|u| {
            u.main = Some(hwnd);
            u.main_prev_proc = prev;
            u.splash_hwnd = splash;
            u.window_ms = ms_since(u.t0);
        });
    }
    wear_link_icon(hwnd);
    Ok(hwnd)
}

/// The main window's control finished about:blank: the secret, file drops, then the page
/// host (shim, page calls, crash handler, the page). The first control (`create_main`) and a
/// rebuilt one (`ui::rebuild_windows`) both come here, so a rebuilt window has all of it.
pub(super) fn hook_main_control(hwnd: HWND) {
    if let Some(wv) = window::win::webview(hwnd) {
        let _ = send_local_secret(&wv, None);
        let _ = hook_drops(&wv, None);
        let _ = on_page_host(wv);
    }
}

/// Every request the page makes to Ducky's own origin (the UI port) carries the local
/// secret (`server::SECRET_HEADER`, S2.5), added here and nowhere else: never a cookie,
/// which ignores ports and would reach a sandbox's page on another port. `only`: the one path
/// that carries it, in a window whose page may ask nothing else.
fn send_local_secret(webview: &ICoreWebView2, only: Option<&'static str>) -> windows::core::Result<()> {
    let secret = HSTRING::from(server::local_secret());
    unsafe {
        for filter in [w!("http://127.0.0.1:*"), w!("http://localhost:*")] {
            webview.AddWebResourceRequestedFilter(filter, COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL)?;
        }
        let requested = WebResourceRequestedEventHandler::create(Box::new(move |_, args: Option<ICoreWebView2WebResourceRequestedEventArgs>| {
            let Some(a) = args else { return Ok(()) };
            let req = a.Request()?;
            let mut uri = PWSTR::null();
            req.Uri(&mut uri)?;
            if carries_secret(&take_pwstr(uri), super::ui_port(), only) {
                req.Headers()?.SetHeader(&HSTRING::from(server::SECRET_HEADER), &secret)?;
            }
            Ok(())
        }));
        let mut token = Default::default();
        webview.add_WebResourceRequested(&requested, &mut token)?;
    }
    Ok(())
}

fn carries_secret(url: &str, port: u16, only: Option<&str>) -> bool {
    let path = || url.splitn(4, '/').nth(3).unwrap_or_default().split(['?', '#']).next().unwrap_or_default();
    is_own_origin(url, port) && only.is_none_or(|only| only.strip_prefix('/') == Some(path()))
}

/// `url` is on this PC's UI port (0: not known yet, so nothing is).
fn is_own_origin(url: &str, port: u16) -> bool {
    let rest = ["http://127.0.0.1:", "http://localhost:"].iter().find_map(|p| url.get(..p.len()).filter(|h| h.eq_ignore_ascii_case(p)).map(|_| &url[p.len()..]));
    port != 0 && rest.is_some_and(|r| r.split(['/', '?', '#']).next() == Some(port.to_string().as_str()))
}

/// What Windows shows under Ducky's name while it locks the Browser's logins at a shutdown.
const LOCKING_AT_SHUTDOWN: &str = "Locking your Browser logins";
/// A shutdown waits this long at most for the Browser's lock and the backend together.
const SHUTDOWN_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

const TRIM_TIMER: usize = 0x7d1;
const TRIM_EVERY_MS: u32 = 60_000;

thread_local! {
    /// The level WebView2 was last given, and the person's last input (tick) with when
    /// it was first seen.
    static TRIM: Cell<(trim::Level, u32, Option<std::time::Instant>)> = const { Cell::new((trim::Level::Normal, 0, None)) };
}

/// Give the main WebView2 the memory level for the window's state now (`hidden`: from
/// WM_SHOWWINDOW, which comes before the change). An older WebView2 is left as it is.
fn retrim(hwnd: HWND, hidden: Option<bool>) {
    let (last, tick, since) = TRIM.get();
    let mut info = LASTINPUTINFO { cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32, dwTime: 0 };
    let now_tick = if unsafe { GetLastInputInfo(&mut info) }.as_bool() { info.dwTime } else { tick };
    let since = match since {
        Some(t) if now_tick == tick => t,
        _ => std::time::Instant::now(),
    };
    let (minimized, hidden) = unsafe { (IsIconic(hwnd).as_bool(), hidden.unwrap_or(!IsWindowVisible(hwnd).as_bool())) };
    let want = trim::level(minimized, hidden, since.elapsed().as_secs());
    let mut applied = last;
    if want != last {
        if let Some(wv) = with(|u| u.webview.clone()).flatten().and_then(|w| w.cast::<ICoreWebView2_19>().ok()) {
            let target = match want {
                trim::Level::Low => COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW,
                trim::Level::Normal => COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_NORMAL,
            };
            if unsafe { wv.SetMemoryUsageTargetLevel(target) }.is_ok() {
                applied = want;
            }
        }
    }
    TRIM.set((applied, now_tick, Some(since)));
}

unsafe extern "system" fn main_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_SIZE => {
            if let Some(s) = with(|u| u.splash_hwnd).flatten() {
                let mut rc = RECT::default();
                let _ = GetClientRect(hwnd, &mut rc);
                let _ = MoveWindow(s, 0, 0, rc.right, rc.bottom, true);
            }
            retrim(hwnd, None);
        }
        WM_SHOWWINDOW => {
            retrim(hwnd, Some(wp.0 == 0));
            note_hidden(wp.0 == 0);
        }
        WM_TIMER if wp.0 == TRIM_TIMER => {
            retrim(hwnd, None);
            // Whatever a missed show or hide left wrong is put right within a minute.
            note_hidden(!IsWindowVisible(hwnd).as_bool());
        }
        WM_CLOSE => {
            save_bounds(hwnd);
            // Gone for the person at once; the Browser's pages, which go with it, get a last word.
            let _ = ShowWindow(hwnd, SW_HIDE);
            super::panes::window_closes();
        }
        // Open Browser logins are locked on the way out: a shutdown gives a program only
        // moments, so ask for them. The answer stays yes.
        WM_QUERYENDSESSION if super::panes::wants_time() => window::win::hold_shutdown(hwnd, Some(LOCKING_AT_SHUTDOWN)),
        WM_ENDSESSION if wp.0 == 0 => window::win::hold_shutdown(hwnd, None),
        // Shutdown or sign-out: Windows ends this process right after this returns. The
        // backend marks its run closed only on a graceful exit (the Python window did that in
        // its own WM_ENDSESSION), so with this window every PC shutdown with Ducky open was
        // counted as app_unclean_exit (Nov 2026: a quarter of each day's installs). Same
        // steps as `UiHost::stop_backend`: ask the backend to quit, close the Browser's pages
        // so their logins lock, and wait for both, [`SHUTDOWN_WAIT`] at most. Cut off anyway,
        // the vault repairs itself at the next start.
        WM_ENDSESSION if wp.0 != 0 => {
            // Say so in boot.json first: Windows may end the process before the backend
            // quits, and the next start then reads a sign-out, not a crash.
            with(|u| {
                u.record.finish(report::Exit::Ok, "");
                u.record.exit_reason = Some("endsession");
                if let Some(path) = report::boot_json_path() {
                    let _ = report::write(&path, &u.record);
                }
            });
            let end = std::time::Instant::now() + SHUTDOWN_WAIT;
            let (tx, thread) = with(|u| (u.to_sup.take(), u.sup_thread.take())).unwrap_or((None, None));
            if let Some(tx) = tx {
                let _ = tx.send(super::ToSup::Quit);
            }
            let browser_closed = super::panes::close_all();
            browser_closed();
            if let Some(t) = thread {
                while !t.is_finished() && std::time::Instant::now() < end {
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
                if t.is_finished() {
                    let _ = t.join();
                }
            }
            window::win::hold_shutdown(hwnd, None);
        }
        WM_DESTROY => {
            with(|u| {
                u.main = None;
                u.webview = None;
            });
        }
        _ => {}
    }
    let prev = with(|u| u.main_prev_proc).unwrap_or(0);
    // SAFETY: `prev` is the window crate's WNDPROC that SetWindowLongPtrW returned.
    let prev: WNDPROC = std::mem::transmute::<isize, WNDPROC>(prev);
    CallWindowProcW(prev, hwnd, msg, wp, lp)
}

fn save_bounds(hwnd: HWND) {
    unsafe {
        if IsZoomed(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
            return;
        }
        let mut r = RECT::default();
        if GetWindowRect(hwnd, &mut r).is_ok() {
            let b = bounds::Bounds { x: r.left, y: r.top, width: r.right - r.left, height: r.bottom - r.top };
            let _ = bounds::save_bounds(&bounds::default_path(), bounds::MAIN_KEY, b);
        }
    }
}

fn create_splash(parent: HWND) -> windows::core::Result<HWND> {
    unsafe {
        let instance: HINSTANCE = GetModuleHandleW(None)?.into();
        let class = w!("DuckyLauncherSplash");
        let wc = WNDCLASSW { lpfnWndProc: Some(splash_proc), hInstance: instance, lpszClassName: class, ..Default::default() };
        RegisterClassW(&wc);
        let mut rc = RECT::default();
        let _ = GetClientRect(parent, &mut rc);
        let splash = CreateWindowExW(
            Default::default(),
            class,
            PCWSTR::null(),
            WS_CHILD | WS_VISIBLE,
            0,
            0,
            rc.right,
            rc.bottom,
            Some(parent),
            None,
            Some(instance),
            None,
        )?;
        // Repaints the "Starting: <stage> (N s)" line once a second while the backend starts.
        SetTimer(Some(splash), STATUS_TIMER, 1000, None);
        Ok(splash)
    }
}

const STATUS_TIMER: usize = 0x7d2;

unsafe extern "system" fn splash_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            let mut rc = RECT::default();
            let _ = GetClientRect(hwnd, &mut rc);
            splash::paint(hdc.0 as _, rc.right, rc.bottom, GetDpiForWindow(hwnd));
            if let Some(text) = supervisor::starting_status() {
                let mut wide: Vec<u16> = text.encode_utf16().collect();
                let top = rc.bottom * 2 / 3;
                let mut line = RECT { left: 0, top, right: rc.right, bottom: top + 40 };
                SetBkMode(hdc, TRANSPARENT);
                SetTextColor(hdc, COLORREF(0x0080_8080));
                DrawTextW(hdc, &mut wide, &mut line, DT_CENTER | DT_SINGLELINE | DT_VCENTER);
            }
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_TIMER if wp.0 == STATUS_TIMER => {
            let _ = InvalidateRect(Some(hwnd), None, false);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

/// Exit: every window and the tray icon leave the screen now. The backend may take seconds to
/// save and stop; until Nov 2026 they stayed up, dead, for that whole wait.
pub(super) fn hide_all() {
    drop(with(|u| u.tray.take()));
    let all: Vec<HWND> =
        with(|u| u.main.into_iter().chain(u.extras.by_wid.values().map(|e| e.hwnd)).collect()).unwrap_or_default();
    for h in all {
        unsafe {
            let _ = ShowWindow(h, SW_HIDE);
        }
    }
}

pub(super) fn show_main() {
    let main = with(|u| u.main).flatten();
    let h = match main {
        Some(h) => h,
        None => match create_main() {
            Ok(h) => h,
            Err(_) => return,
        },
    };
    unsafe {
        let _ = ShowWindow(h, if IsIconic(h).as_bool() { SW_RESTORE } else { SW_SHOW });
        let _ = SetForegroundWindow(h);
    }
    // A window made just now was shown before its messages came here.
    note_hidden(false);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn extra(n: usize) -> Extra {
        Extra { hwnd: HWND(n as _), webview: None, url: String::new(), reloads: Default::default(), seen: Seen::Shown }
    }

    #[test]
    fn a_window_loaded_ahead_is_drawn_unseen_and_shown_once_at_its_place() {
        let place = (100, 80, 720, 520);
        let ahead = Seen::Hidden;
        assert_eq!(ahead.raised(), Seen::Hidden, "no tab in it yet: nothing shows it");
        assert_eq!(ahead.opened(true, false, place), Seen::Hidden);
        let drawing = ahead.opened(false, true, place);
        assert_eq!(drawing, Seen::Drawing(place));
        assert_eq!(drawing.raised(), Seen::Shown);
        assert_eq!(ahead.opened(false, false, place), Seen::Shown, "a backend that waits for no word");
        // The person moved it since: opened again it stays there.
        assert_eq!(Seen::Shown.opened(false, true, place), Seen::Shown);
        assert_eq!(Seen::Shown.raised(), Seen::Shown);
    }

    #[test]
    fn a_window_opens_where_its_tab_row_can_be_reached() {
        let work = RECT { left: 0, top: 0, right: 1920, bottom: 1040 };
        assert_eq!(kept_on(work, (300, 200, 720, 520)), (300, 200, 720, 520));
        assert_eq!(kept_on(work, (1900, -12, 720, 520)), (1800, 0, 720, 520), "let go in the top right corner");
        assert_eq!(kept_on(work, (-900, 1300, 720, 520)), (-600, 1000, 720, 520), "its monitor is gone");
        // A monitor left of the main one.
        let left = RECT { left: -1920, top: 0, right: 0, bottom: 1040 };
        assert_eq!(kept_on(left, (-1500, 50, 720, 520)), (-1500, 50, 720, 520));
    }

    #[test]
    fn a_window_made_hidden_knows_the_window_crates_class() {
        assert!(include_str!("../../crates/window/src/win.rs").contains(&format!("w!(\"{WINDOW_CLASS}\")")));
    }

    #[test]
    fn open_twice_raises_dead_windows_reopen_close_unknown_is_a_no_op() {
        let mut r = Registry::default();
        assert!(r.wants_new("f1", |_| true));
        r.insert("f1", extra(1));
        // Open again while it lives: raise, keep the same window.
        assert!(!r.wants_new("f1", |_| true));
        assert_eq!(r.get("f1").map(|e| e.hwnd), Some(HWND(1 as _)));
        // Closed by the person: a new one.
        assert!(r.wants_new("f1", |_| false));
        assert!(r.get("f1").is_none());
        r.insert("f1", extra(2));
        assert!(r.remove("nope").is_none());
        assert_eq!(r.remove("f1").map(|e| e.hwnd), Some(HWND(2 as _)));
        assert!(r.remove("f1").is_none());
    }

    fn cmd(name: &str, label: &str, id: i32) -> MenuRow {
        MenuRow::Command { name: name.into(), label: label.into(), id, enabled: true }
    }

    #[test]
    fn menu_rows_match_python_menu_items() {
        let rows = menu_rows(&[
            MenuRow::Separator,
            cmd("back", "&Back", 1),
            cmd("cut", "Cu&t", 50151),
            MenuRow::Separator,
            MenuRow::Separator,
            MenuRow::Other,
            cmd("paste", "&Paste && go", 50153),
            cmd("blank", "&", 9),
            cmd("inspectElement", "Inspect", 2),
            MenuRow::Separator,
        ]);
        assert_eq!(
            Value::Array(rows),
            json!([
                {"id": 50151, "label": "Cut", "enabled": true},
                {"separator": true},
                {"id": 50153, "label": "Paste & go", "enabled": true},
            ])
        );
        assert!(menu_rows(&[MenuRow::Separator, cmd("reload", "Reload", 3)]).is_empty());
    }

    #[test]
    fn spelling_rows_match_python_spelling_rows() {
        let fixes = ["read".to_string(), "red".to_string()];
        assert_eq!(
            Value::Array(spelling_rows(Some(&fixes))),
            json!([
                {"id": -1, "label": "read", "enabled": true, "replace": "read"},
                {"id": -1, "label": "red", "enabled": true, "replace": "red"},
                {"separator": true},
                {"id": -2, "label": "Add to dictionary", "enabled": true},
                {"separator": true},
            ])
        );
        // Misspelled, and Windows has no fix for it.
        assert_eq!(
            Value::Array(spelling_rows(Some(&[]))),
            json!([
                {"id": -1, "label": "No suggestions", "enabled": false},
                {"separator": true},
                {"id": -2, "label": "Add to dictionary", "enabled": true},
                {"separator": true},
            ])
        );
        // Spelled right (or nothing can tell): only WebView2's own rows.
        assert!(spelling_rows(None).is_empty());
    }

    #[test]
    fn the_word_under_the_click_is_one_selected_word_webview2_gave_no_fixes_for() {
        let own = [cmd("cut", "Cu&t", 50151), cmd("paste", "&Paste", 50153)];
        assert_eq!(misspelled_word(&own, " reda "), Some("reda".to_string()));
        assert_eq!(misspelled_word(&own, ""), None);
        assert_eq!(misspelled_word(&own, "two words"), None); // a selection the person made
        assert_eq!(misspelled_word(&own, &"x".repeat(65)), None);
        // WebView2 brought its own spelling rows: nothing to add.
        let with_fixes = [cmd("spellcheck", "read", 1), cmd("addToDictionary", "Add to dictionary", 2)];
        assert_eq!(misspelled_word(&with_fixes, "reda"), None);
    }

    #[test]
    fn the_secret_goes_to_the_ui_port_only() {
        assert!(is_own_origin("http://127.0.0.1:4199/__panel_api/x", 4199));
        assert!(is_own_origin("http://localhost:4199", 4199));
        assert!(!is_own_origin("http://127.0.0.1:41990/", 4199), "another port that starts the same");
        assert!(!is_own_origin("http://127.0.0.1:8080/", 4199), "a sandbox's page");
        assert!(!is_own_origin("https://uefnducky.org/", 4199));
        assert!(!is_own_origin("http://127.0.0.1:4199/", 0));
    }

    #[test]
    fn the_window_of_another_ducky_gets_the_secret_for_the_link_only() {
        let to = |path: &str, wid: &str| carries_secret(&format!("http://127.0.0.1:4199{path}"), 4199, shows_other_ducky(wid).then_some(LINK_CALL));
        assert!(to(LINK_CALL, "ducky-key-1") && to("/__panel_api/ducky_link_rtc_connect?x=1", "ducky-key-1"));
        for path in ["", "/", "/__local_secret", "/__panel_api/send_message", "/__panel_api/ducky_link_rtc_connect/x", "/x?/__panel_api/ducky_link_rtc_connect"] {
            assert!(!to(path, "ducky-key-1"), "{path}");
            assert!(to(path, "focus-abb7f7ffb4f0"), "{path}: any other window of this Ducky");
        }
        assert!(!carries_secret(&format!("http://127.0.0.1:8080{LINK_CALL}"), 4199, Some(LINK_CALL)), "a sandbox's page");
        // The backend's name for that window, and the page's one call.
        assert!(include_str!("../../crates/backend/src/ducky_link/mod.rs").contains("format!(\"ducky-{key}\")"));
        assert!(include_str!("../../../ducky_app/frontend/ui_web/web/src/remote/directTransport.ts").contains("\"ducky_link_rtc_connect\""));
    }

    #[test]
    fn every_state_of_the_link_has_its_icon() {
        assert!(link_png("online").is_none(), "the program's own");
        for mode in ["offline", "wedged", ""] {
            let (big, small) = link_png(mode).and_then(link_icon).unwrap_or_else(|| panic!("{mode:?} has no icon"));
            assert!(!big.is_invalid() && !small.is_invalid());
            unsafe {
                let _ = DestroyIcon(big);
                let _ = DestroyIcon(small);
            }
        }
        assert_ne!(link_png("offline"), link_png("wedged"));
    }

    #[test]
    fn a_pick_for_no_open_menu_is_refused() {
        assert!(!menu_pick("m0", 5));
        assert_eq!(native_op(NativeOp::MenuPick { token: "nope".into(), command_id: -1 }, None), json!({"ok": false}));
    }
}
