//! Ducky's own question over a page of the Browser: a small page of its own (`ask.html`) that no
//! plugin's script can reach. [`show`] is the one door to it; [`super::guard::ask`] is the short
//! way for a yes or a no.
//!
//! Each launcher window that needs one gets one [`Desk`]: a small child window with a WebView2,
//! made at its first question and kept hidden after. Questions wait in line ([`Asks`]), one on
//! screen per window. Nothing here waits in a message loop of its own: WebView2 delivers no event
//! inside one of its events, so an answer always comes later, from the message loop ([`tick`]).
//!
//! To the page: `{id, kind, ..fields}`, again until it says how big it is. From it:
//! `{size: [w, h]}` in CSS px and `{id, button: "ok" | "cancel" | "extra", ..}`.
//!
//! A child of `browser_pane.rs`, which holds the panes.

use std::cell::RefCell;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use webview2_com::Microsoft::Web::WebView2::Win32::*;
use webview2_com::{
    AddScriptToExecuteOnDocumentCreatedCompletedHandler, CreateCoreWebView2ControllerCompletedHandler, NavigationCompletedEventHandler,
    NavigationStartingEventHandler, NewWindowRequestedEventHandler, ProcessFailedEventHandler, WebMessageReceivedEventHandler,
    WebResourceRequestedEventHandler,
};
use windows::core::{w, Interface, HSTRING};
use windows::Win32::Foundation::{HWND, POINT, RECT};
use windows::Win32::Graphics::Gdi::{CreateRoundRectRgn, MapWindowPoints, SetWindowRgn};
use windows::Win32::UI::WindowsAndMessaging::*;

use super::{failed_kind, later, make_host, read_bool, read_pwstr, set_backdrop, with, Failed, DARK};

/// One question.
pub(super) struct Ask {
    /// Which dialog (`src/ask/kinds.tsx`): "confirm", "extension_add", "permission"...
    pub(super) kind: &'static str,
    /// The pane that asks. The dialog lies over it, and the answer is no once that pane closes,
    /// moves away or goes on to another page. "": a question of Ducky's own, over the main window.
    pub(super) pane: String,
    /// What the dialog shows, by the names the page reads. A menu's `at` is where it opens: `[x, y]`
    /// in the pane, in pixels.
    pub(super) fields: Value,
    /// The question in words, for the Windows box when the dialog can't come up. "": no box, the
    /// answer is no.
    pub(super) plain: String,
}

/// What the person pressed.
pub(super) struct Reply {
    pub(super) yes: bool,
    /// What they filled in: `text`, `remember`, `user`, `password`, `pick`.
    pub(super) fields: Value,
    /// Ducky's dialog could ask. False: it never came up, and `yes` is the Windows box's.
    pub(super) shown: bool,
}

impl Reply {
    fn no() -> Reply {
        Reply { yes: false, fields: Value::Null, shown: true }
    }
}

const MENU: &str = "menu";
/// How often an open question is looked after: its pane may move, hide, close or be put on top.
const EVERY_MS: u32 = 50;
/// A question is sent again until the page says how big it is: it may not have listened yet.
const AGAIN: Duration = Duration::from_millis(250);
/// The dialog's page gets this long to come up before Windows' own box asks instead.
const LIMIT: Duration = Duration::from_secs(10);
/// So often in a row the page may crash before that.
const CRASHES: u32 = 3;
/// The room a dialog is laid out in before it says how big it is, in CSS px.
const ROOM: (f64, f64) = (480.0, 720.0);
/// Between the Browser's toolbar and a dialog under it, in CSS px.
const GAP: f64 = 8.0;
const ROUND: f64 = 12.0;
const MENU_ROUND: f64 = 8.0;

/// What the dialog's page may read of Ducky: its look, and the looks plugins add.
const READS: &[&str] = &["get_appearance", "get_uefn_plugin_contributions"];

/// The page's `window.pywebview.api`, as `shim.js` gives the app's own page one, over HTTP: only
/// [`READS`] get the secret, so nothing else is answered.
const BRIDGE: &str = r#"(() => {
  const call = (name) => async (...args) => {
    const answer = await fetch('/__panel_api/' + encodeURIComponent(name), {
      method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify({ args }),
    });
    const said = await answer.json().catch(() => ({}));
    if (!answer.ok || said.ok === false) throw new Error(said.error || 'refused');
    return said.result;
  };
  const known = (name) => typeof name === 'string' && name !== 'then' && name !== 'toJSON';
  const api = new Proxy({}, { get: (_, name) => (known(name) ? call(name) : undefined) });
  window.pywebview = { api, platform: 'edgechromium', native: true };
})();"#;

struct Asked {
    id: u64,
    /// The window and the control of its pane when it asked.
    wid: String,
    gen: u64,
    ask: Ask,
    then: Box<dyn FnOnce(Reply)>,
}

/// Where a question's pane is now.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Place {
    /// Closed, in another window, or made again: the answer is no.
    Gone,
    /// Off screen: it waits.
    Away,
    Here,
}

/// One window's dialog.
struct Desk {
    wid: String,
    parent: HWND,
    host: HWND,
    control: Option<ICoreWebView2Controller>,
    page: Option<ICoreWebView2>,
    loaded: bool,
    /// The question it has, 0 for none.
    up: u64,
    since: Instant,
    sent: Option<Instant>,
    /// What the page said, in CSS px.
    size: Option<(f64, f64)>,
    rect: RECT,
    focused: bool,
}

impl Desk {
    fn new(wid: &str, parent: HWND, host: HWND) -> Desk {
        Desk {
            wid: wid.to_string(),
            parent,
            host,
            control: None,
            page: None,
            loaded: false,
            up: 0,
            since: Instant::now(),
            sent: None,
            size: None,
            rect: RECT::default(),
            focused: false,
        }
    }

    fn begin(&mut self, id: u64) {
        self.up = id;
        self.since = Instant::now();
        self.sent = None;
        self.size = None;
        self.rect = RECT::default();
        self.focused = false;
    }
}

#[derive(Default)]
struct Asks {
    last: u64,
    asked: Vec<Asked>,
    desks: Vec<Desk>,
    crashes: u32,
    /// The last try to show a dialog failed.
    broken: bool,
    timer: usize,
}

impl Asks {
    fn add(&mut self, wid: String, gen: u64, ask: Ask, then: Box<dyn FnOnce(Reply)>) -> u64 {
        self.last += 1;
        self.asked.push(Asked { id: self.last, wid, gen, ask, then });
        self.last
    }

    /// The questions `over` is true for leave the line.
    fn take_all(&mut self, over: impl Fn(&Asked) -> bool) -> Vec<Asked> {
        let (gone, stay) = std::mem::take(&mut self.asked).into_iter().partition(|a| over(a));
        self.asked = stay;
        gone
    }

    /// The question whose turn it is in a window: the oldest whose pane is on screen.
    fn front(&self, wid: &str, place: impl Fn(&Asked) -> Place) -> Option<u64> {
        self.asked.iter().find(|a| a.wid == wid && place(a) == Place::Here).map(|a| a.id)
    }

    fn desk(&mut self, wid: &str) -> Option<&mut Desk> {
        self.desks.iter_mut().find(|d| d.wid == wid)
    }

    fn by_host(&mut self, host: HWND) -> Option<&mut Desk> {
        self.desks.iter_mut().find(|d| d.host == host)
    }

    /// The dialog in `host` answers `id`: only the question it shows, and that once.
    fn answered(&mut self, host: HWND, id: u64) -> Option<Asked> {
        let desk = self.by_host(host).filter(|d| id != 0 && d.up == id)?;
        desk.begin(0);
        self.take_all(|a| a.id == id).pop()
    }
}

thread_local! {
    static ASKS: RefCell<Asks> = RefCell::default();
    /// A test that shows real dialogs. In every other one the answer is there at once.
    #[cfg(test)]
    pub(super) static FOR_REAL: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Never call WebView2, or a Win32 call that sends messages, inside it.
fn asks<R>(f: impl FnOnce(&mut Asks) -> R) -> R {
    ASKS.with(|a| f(&mut a.borrow_mut()))
}

/// Ask, and run `then` with the answer, later: check again there what the question was about. In
/// tests the answer is there at once (`live::person_says`).
pub(super) fn show(question: Ask, then: impl FnOnce(Reply) + 'static) {
    #[cfg(test)]
    if !FOR_REAL.get() {
        let yes = super::live::person_says(&question.plain);
        return then(Reply { yes, fields: Value::Null, shown: true });
    }
    let home = match question.pane.as_str() {
        "" => Some(("main".to_string(), 0)),
        pane => with(|p| p.get(pane).map(|x| (x.wid.clone(), x.gen))),
    };
    let Some((wid, gen)) = home else {
        return later(move || then(Reply::no()));
    };
    // A second right-click: the first menu is over.
    let is_menu = question.kind == MENU;
    let over = asks(|s| {
        let over = if is_menu { s.take_all(|a| a.wid == wid && a.ask.kind == MENU) } else { Vec::new() };
        s.add(wid, gen, question, Box::new(then));
        over
    });
    later(move || {
        refuse(over);
        tick();
    });
    if asks(|s| s.timer) == 0 {
        let timer = unsafe { SetTimer(None, 0, EVERY_MS, Some(due)) };
        asks(|s| s.timer = timer);
    }
}

/// Did the dialog fail to come up the last time? The right-click menu then stays the engine's.
pub(super) fn broken() -> bool {
    asks(|s| s.broken)
}

/// The pane's page is another one now: what the last one asked is over.
pub(super) fn page_left(pane: &str) {
    let over = asks(|s| s.take_all(|a| !a.ask.pane.is_empty() && a.ask.pane == pane));
    if !over.is_empty() {
        later(move || {
            refuse(over);
            tick();
        });
    }
}

fn refuse(over: Vec<Asked>) {
    over.into_iter().for_each(|a| (a.then)(Reply::no()));
}

/// The Windows box: No unless they press Yes, and no script can press a button in it.
fn in_a_box(question: &str) -> bool {
    #[cfg(test)]
    return super::live::person_says(question);
    #[cfg(not(test))]
    {
        let owner = super::super::window_of("main").map(|(hwnd, _)| hwnd);
        unsafe { MessageBoxW(owner, &HSTRING::from(question), w!("UEFN Ducky"), MB_YESNO | MB_DEFBUTTON2 | MB_ICONWARNING) == IDYES }
    }
}

// --- whose turn it is ---------------------------------------------------------------------

unsafe extern "system" fn due(_: HWND, _: u32, timer: usize, _: u32) {
    tick();
    if asks(|s| s.asked.is_empty() && s.desks.iter().all(|d| d.up == 0)) {
        let _ = KillTimer(None, timer);
        asks(|s| s.timer = 0);
    }
}

fn place(asked: &Asked) -> Place {
    let Some((window, _)) = super::super::window_of(&asked.wid) else { return Place::Gone };
    if !asked.ask.pane.is_empty() {
        let shown = with(|p| p.live(&asked.ask.pane, asked.gen).filter(|x| x.wid == asked.wid).map(|x| x.shown()));
        match shown {
            None => return Place::Gone,
            Some(false) => return Place::Away,
            Some(true) => {}
        }
    }
    let seen = unsafe { IsWindowVisible(window).as_bool() && !IsIconic(window).as_bool() };
    if seen || cfg!(test) {
        Place::Here
    } else {
        Place::Away
    }
}

/// Look after every question: the ones whose pane went are answered no, and each window shows the
/// one whose turn it is.
fn tick() {
    refuse(asks(|s| s.take_all(|a| place(a) == Place::Gone)));
    let mut windows: Vec<String> = asks(|s| s.asked.iter().map(|a| &a.wid).chain(s.desks.iter().map(|d| &d.wid)).cloned().collect());
    windows.sort();
    windows.dedup();
    for wid in windows {
        let front = asks(|s| s.front(&wid, place));
        serve(&wid, front);
    }
}

enum Step {
    /// It lies under the app's own page until it says how big it is; the page before is loaded
    /// again when it still shows another question.
    Lay(Option<ICoreWebView2>),
    Send(ICoreWebView2),
    Put,
    Fail,
}

/// Bring the question `id` on in a window, or take the one there away.
fn serve(wid: &str, id: Option<u64>) {
    let parent = super::super::window_of(wid).map(|(hwnd, _)| hwnd);
    let stale = asks(|s| {
        let d = s.desk(wid)?;
        let alive = Some(d.parent) == parent && unsafe { IsWindow(Some(d.host)) }.as_bool();
        (!alive).then_some(d.host)
    });
    if let Some(host) = stale {
        drop_desk(host);
    }
    let Some(id) = id else { return withdraw(wid) };
    let Some(parent) = parent else { return };
    if asks(|s| s.desk(wid).is_none()) && !open_desk(wid, parent) {
        return fail(id);
    }
    let step = asks(|s| {
        let d = s.desk(wid)?;
        if d.up != id {
            let old = d.up != 0;
            d.begin(id);
            d.loaded &= !old;
            return Some(Step::Lay(d.page.clone().filter(|_| old)));
        }
        if d.size.is_some() {
            return Some(Step::Put);
        }
        if d.since.elapsed() > LIMIT {
            return Some(Step::Fail);
        }
        let again = d.loaded && d.sent.is_none_or(|t| t.elapsed() >= AGAIN);
        let page = d.page.clone().filter(|_| again)?;
        d.sent = Some(Instant::now());
        Some(Step::Send(page))
    });
    match step {
        Some(Step::Lay(old)) => {
            lay(wid);
            if let Some(page) = old {
                let _ = unsafe { page.Reload() };
            }
        }
        Some(Step::Send(page)) => {
            if let Some(text) = asks(|s| s.asked.iter().find(|a| a.id == id).map(|a| message(id, &a.ask))) {
                let _ = unsafe { page.PostWebMessageAsJson(&HSTRING::from(text)) };
            }
        }
        Some(Step::Put) => put(wid, id),
        Some(Step::Fail) => fail(id),
        None => {}
    }
}

/// What the page gets. The place is the launcher's own business.
fn message(id: u64, ask: &Ask) -> String {
    let mut out = ask.fields.as_object().cloned().unwrap_or_default();
    out.remove("at");
    out.insert("id".into(), json!(id));
    out.insert("kind".into(), json!(ask.kind));
    Value::Object(out).to_string()
}

/// The question on screen isn't asked any more, or its page went off screen.
fn withdraw(wid: &str) {
    let up = asks(|s| {
        let d = s.desk(wid).filter(|d| d.up != 0)?;
        d.begin(0);
        d.loaded = false;
        Some((d.host, d.control.clone(), d.page.clone()))
    });
    let Some((host, control, page)) = up else { return };
    hide(host, control);
    if let Some(page) = page {
        let _ = unsafe { page.Reload() }; // its card goes with it
    }
}

fn hide(host: HWND, control: Option<ICoreWebView2Controller>) {
    unsafe {
        let _ = ShowWindow(host, SW_HIDE);
        if let Some(control) = control {
            let _ = control.SetIsVisible(false);
        }
    }
}

/// The dialog can't come up. Nothing is allowed unasked: Windows' own box asks, or it is no.
fn fail(id: u64) {
    let Some(asked) = asks(|s| {
        s.broken = true;
        s.take_all(|a| a.id == id).pop()
    }) else {
        return;
    };
    if let Some(host) = asks(|s| s.desk(&asked.wid).map(|d| d.host)) {
        drop_desk(host);
    }
    let yes = !asked.ask.plain.is_empty() && in_a_box(&asked.ask.plain);
    (asked.then)(Reply { yes, fields: Value::Null, shown: false });
}

fn drop_desk(host: HWND) {
    let desk = asks(|s| s.desks.iter().position(|d| d.host == host).map(|i| s.desks.remove(i)));
    let Some(desk) = desk else { return };
    unsafe {
        if let Some(control) = desk.control {
            let _ = control.Close();
        }
        let _ = DestroyWindow(desk.host);
    }
}

// --- what the page says -------------------------------------------------------------------

#[derive(Debug, PartialEq)]
enum Word {
    Size(f64, f64),
    Answer { id: u64, yes: bool, fields: Value },
}

fn read(text: &str) -> Option<Word> {
    let said: Value = serde_json::from_str(text).ok()?;
    if let Some(size) = said.get("size").and_then(Value::as_array) {
        let side = |i: usize| size.get(i).and_then(Value::as_f64).filter(|v| (1.0..=4000.0).contains(v));
        return Some(Word::Size(side(0)?, side(1)?));
    }
    let id = said.get("id")?.as_u64()?;
    let yes = said.get("button")?.as_str()? == "ok";
    Some(Word::Answer { id, yes, fields: said })
}

/// `host`'s own page said this, and no other control's.
fn heard(host: HWND, word: Word) {
    match word {
        Word::Size(w, h) => {
            asks(|s| {
                // Before the question was sent it is still about the last one.
                if let Some(d) = s.by_host(host).filter(|d| d.up != 0 && d.sent.is_some()) {
                    d.size = Some((w, h));
                    (s.crashes, s.broken) = (0, false);
                }
            });
        }
        Word::Answer { id, yes, fields } => {
            let desk = asks(|s| s.by_host(host).map(|d| (d.parent, d.control.clone())));
            let (Some(asked), Some((parent, control))) = (asks(|s| s.answered(host, id)), desk) else { return };
            hide(host, control);
            keys_back(&asked, parent);
            (asked.then)(Reply { yes, fields, shown: true });
        }
    }
    tick();
}

/// The keyboard goes back to the page that asked, when the person is in its window.
fn keys_back(asked: &Asked, parent: HWND) {
    if cfg!(test) || unsafe { GetForegroundWindow() } != parent {
        return;
    }
    let control = with(|p| p.live(&asked.ask.pane, asked.gen).filter(|x| x.shown()).and_then(|x| x.controller.clone()));
    if let Some(control) = control {
        let _ = unsafe { control.MoveFocus(COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC) };
    }
}

fn crashed(host: HWND) {
    let (up, often) = asks(|s| {
        s.crashes += 1;
        (s.by_host(host).map_or(0, |d| d.up), s.crashes >= CRASHES)
    });
    drop_desk(host);
    if often && up != 0 {
        asks(|s| s.crashes = 0);
        fail(up);
    }
    tick();
}

// --- the window -----------------------------------------------------------------------------

/// Ducky's own window's browser: the dialog is a page of Ducky's, never of the Browser's profile.
fn environment(wid: &str) -> Option<ICoreWebView2Environment> {
    #[cfg(test)]
    if let Some(env) = with(|p| p.env.clone()) {
        return Some(env); // a test has no app page
    }
    let page = super::super::window_of(wid)?.1?;
    unsafe { page.cast::<ICoreWebView2_2>().ok()?.Environment().ok() }
}

fn open_desk(wid: &str, parent: HWND) -> bool {
    if super::super::ui_port() == 0 {
        return false;
    }
    let Some(env) = environment(wid) else { return false };
    let Some(host) = make_host(parent) else { return false };
    asks(|s| s.desks.push(Desk::new(wid, parent, host)));
    let made = CreateCoreWebView2ControllerCompletedHandler::create(Box::new(
        move |res: windows::core::Result<()>, control: Option<ICoreWebView2Controller>| {
            let control = res.ok().and(control);
            later(move || on_control(host, control)); // never closed inside a reply of its own
            Ok(())
        },
    ));
    let started = unsafe { env.CreateCoreWebView2Controller(host, &made) }.is_ok();
    if !started {
        drop_desk(host);
    }
    started
}

fn on_control(host: HWND, control: Option<ICoreWebView2Controller>) {
    let wanted = asks(|s| s.by_host(host).is_some());
    let page = control.as_ref().filter(|_| wanted).and_then(|c| unsafe { wire(host, c) }.ok());
    let (Some(control), Some(page)) = (control.clone(), page) else {
        if let Some(control) = control {
            let _ = unsafe { control.Close() };
        }
        if wanted {
            gave_up(host);
        }
        return;
    };
    let wid = asks(|s| {
        let d = s.by_host(host)?;
        (d.control, d.page) = (Some(control), Some(page.clone()));
        Some(d.wid.clone())
    });
    if let Some(wid) = wid {
        lay(&wid);
        let _ = unsafe { page.Navigate(&HSTRING::from(address(super::super::ui_port()))) };
    }
}

/// No page will come up in `host`.
fn gave_up(host: HWND) {
    let up = asks(|s| s.by_host(host).map_or(0, |d| d.up));
    drop_desk(host);
    fail(up);
}

/// With `focus`, as the page itself would add it (`askWindow.ts`): a reload goes to the very same
/// address, and only that one is let through.
fn address(port: u16) -> String {
    format!("http://127.0.0.1:{port}/ask.html?focus=ask")
}

/// May this request of the dialog's page carry the secret Ducky's own page has?
fn may_read(url: &str, port: u16) -> bool {
    let name = url.strip_prefix(&format!("http://127.0.0.1:{port}/__panel_api/"));
    port != 0 && name.is_some_and(|name| READS.contains(&name))
}

unsafe fn wire(host: HWND, control: &ICoreWebView2Controller) -> windows::core::Result<ICoreWebView2> {
    let page = control.CoreWebView2()?;
    set_backdrop(control, DARK);
    let settings = page.Settings()?;
    settings.SetAreHostObjectsAllowed(false)?;
    settings.SetAreDevToolsEnabled(false)?;
    settings.SetAreDefaultContextMenusEnabled(false)?;
    settings.SetIsStatusBarEnabled(false)?;
    settings.SetIsZoomControlEnabled(false)?;
    if let Ok(s3) = settings.cast::<ICoreWebView2Settings3>() {
        let _ = s3.SetAreBrowserAcceleratorKeysEnabled(false);
    }
    if let Ok(s4) = settings.cast::<ICoreWebView2Settings4>() {
        let _ = s4.SetIsPasswordAutosaveEnabled(false);
        let _ = s4.SetIsGeneralAutofillEnabled(false);
    }
    let added = AddScriptToExecuteOnDocumentCreatedCompletedHandler::create(Box::new(|_, _| Ok(())));
    page.AddScriptToExecuteOnDocumentCreated(&HSTRING::from(BRIDGE), &added)?;
    let mut token = Default::default();
    let secret = HSTRING::from(server::local_secret());
    page.AddWebResourceRequestedFilter(w!("http://127.0.0.1:*"), COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL)?;
    let requested = WebResourceRequestedEventHandler::create(Box::new(move |_, args: Option<ICoreWebView2WebResourceRequestedEventArgs>| {
        let Some(a) = args else { return Ok(()) };
        let request = a.Request()?;
        if may_read(&read_pwstr(|p| request.Uri(p)), super::super::ui_port()) {
            request.Headers()?.SetHeader(&HSTRING::from(server::SECRET_HEADER), &secret)?;
        }
        Ok(())
    }));
    page.add_WebResourceRequested(&requested, &mut token)?;
    // It stays the one page it is.
    let starting = NavigationStartingEventHandler::create(Box::new(move |_, args: Option<ICoreWebView2NavigationStartingEventArgs>| {
        let Some(a) = args else { return Ok(()) };
        if read_pwstr(|p| a.Uri(p)) != address(super::super::ui_port()) {
            a.SetCancel(true)?;
        }
        Ok(())
    }));
    page.add_NavigationStarting(&starting, &mut token)?;
    let opens = NewWindowRequestedEventHandler::create(Box::new(|_, args: Option<ICoreWebView2NewWindowRequestedEventArgs>| {
        args.map_or(Ok(()), |a| a.SetHandled(true))
    }));
    page.add_NewWindowRequested(&opens, &mut token)?;
    let done = NavigationCompletedEventHandler::create(Box::new(move |_, args: Option<ICoreWebView2NavigationCompletedEventArgs>| {
        // A reload ends the one before it, which is no failure: only the time limit is.
        let ok = args.is_some_and(|a| read_bool(|b| a.IsSuccess(b)));
        later(move || {
            asks(|s| s.by_host(host).map(|d| d.loaded = ok));
            tick();
        });
        Ok(())
    }));
    page.add_NavigationCompleted(&done, &mut token)?;
    let said = WebMessageReceivedEventHandler::create(Box::new(move |_, args: Option<ICoreWebView2WebMessageReceivedEventArgs>| {
        let Some(a) = args else { return Ok(()) };
        if let Some(word) = read(&read_pwstr(|p| a.TryGetWebMessageAsString(p))) {
            later(move || heard(host, word));
        }
        Ok(())
    }));
    page.add_WebMessageReceived(&said, &mut token)?;
    let died = ProcessFailedEventHandler::create(Box::new(move |_, args: Option<ICoreWebView2ProcessFailedEventArgs>| {
        let Some(a) = args else { return Ok(()) };
        let mut kind = COREWEBVIEW2_PROCESS_FAILED_KIND::default();
        a.ProcessFailedKind(&mut kind)?;
        if failed_kind(kind.0) != Failed::Ignore {
            later(move || crashed(host));
        }
        Ok(())
    }));
    page.add_ProcessFailed(&died, &mut token)?;
    Ok(page)
}

fn scale_of(control: &ICoreWebView2Controller) -> f64 {
    let mut scale = 1.0;
    let read = control.cast::<ICoreWebView2Controller3>().and_then(|c| unsafe { c.RasterizationScale(&mut scale) });
    if read.is_ok() && (0.5..=8.0).contains(&scale) {
        scale
    } else {
        1.0
    }
}

fn size_of(window: HWND) -> (i32, i32) {
    let mut rc = RECT::default();
    let _ = unsafe { GetClientRect(window, &mut rc) };
    (rc.right - rc.left, rc.bottom - rc.top)
}

/// Draw the dialog under the app's own page: a hidden one lays nothing out and never knows its size.
fn lay(wid: &str) {
    let Some((host, control)) = asks(|s| s.desk(wid).and_then(|d| Some((d.host, d.control.clone()?)))) else { return };
    let scale = scale_of(&control);
    let (w, h) = ((ROOM.0 * scale) as i32, (ROOM.1 * scale) as i32);
    unsafe {
        SetWindowRgn(host, None, false);
        let _ = SetWindowPos(host, Some(HWND_BOTTOM), 0, 0, w, h, SWP_NOACTIVATE | SWP_SHOWWINDOW);
        let _ = control.SetBounds(RECT { left: 0, top: 0, right: w, bottom: h });
        let _ = control.SetIsVisible(true);
    }
}

/// Where a dialog's corner goes: a menu at the mouse, on its other side where there is no room;
/// any other centred at the top of its `area` (left, top, width, height), `gap` below it. Always
/// inside the window.
fn spot(size: (i32, i32), area: (i32, i32, i32, i32), at: Option<(i32, i32)>, gap: i32, client: (i32, i32)) -> (i32, i32) {
    let (x, y) = match at {
        Some((x, y)) => (if x + size.0 > client.0 { x - size.0 } else { x }, if y + size.1 > client.1 { y - size.1 } else { y }),
        None => (area.0 + (area.2 - size.0) / 2, area.1 + gap),
    };
    (x.clamp(0, (client.0 - size.0).max(0)), y.clamp(0, (client.1 - size.1).max(0)))
}

/// The dialog in its place, over everything else in the window, with the keyboard.
fn put(wid: &str, id: u64) {
    let found = asks(|s| {
        let ask = s.asked.iter().find(|a| a.id == id).map(|a| (a.ask.pane.clone(), a.ask.kind == MENU, a.ask.fields["at"].clone()))?;
        let d = s.desk(wid)?;
        Some((ask, d.parent, d.host, d.control.clone()?, d.size?, d.rect, std::mem::replace(&mut d.focused, true)))
    });
    let Some(((pane, menu, at), parent, host, control, size, was, focused)) = found else { return };
    let scale = scale_of(&control);
    let client = size_of(parent);
    let px = |v: f64, room: i32| ((v * scale).ceil() as i32).clamp(1, room.max(1));
    let (w, h) = (px(size.0, client.0), px(size.1, client.1));
    let area = match with(|p| p.get(&pane).map(|x| x.host)) {
        Some(page) => {
            let mut corner = [POINT::default()];
            unsafe { MapWindowPoints(Some(page), Some(parent), &mut corner) };
            let (wide, high) = size_of(page);
            (corner[0].x, corner[0].y, wide, high)
        }
        None => (0, client.1 / 6, client.0, client.1),
    };
    let side = |i: usize| at.get(i).and_then(Value::as_i64).map(|v| v as i32);
    let at = side(0).zip(side(1)).filter(|_| menu).map(|(x, y)| (area.0 + x, area.1 + y));
    let (x, y) = spot((w, h), area, at, (GAP * scale) as i32, client);
    let rect = RECT { left: x, top: y, right: x + w, bottom: y + h };
    unsafe {
        if rect != was {
            let round = ((if menu { MENU_ROUND } else { ROUND }) * 2.0 * scale) as i32;
            // The window owns the region from here on.
            SetWindowRgn(host, Some(CreateRoundRectRgn(0, 0, w + 1, h + 1, round, round)), true);
            let _ = control.SetBounds(RECT { left: 0, top: 0, right: w, bottom: h });
        }
        // A pane that is placed anew goes on top of it.
        if rect != was || GetTopWindow(Some(parent)).ok() != Some(host) {
            let _ = SetWindowPos(host, Some(HWND_TOP), x, y, w, h, SWP_NOACTIVATE | SWP_SHOWWINDOW);
            let _ = control.NotifyParentWindowPositionChanged();
            asks(|s| s.by_host(host).map(|d| d.rect = rect));
        }
        // Never away from another program.
        if !focused && !cfg!(test) && GetForegroundWindow() == parent {
            let _ = control.MoveFocus(COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC);
        }
    }
}

/// The dialog a window shows now: its page and its place.
#[cfg(test)]
pub(super) fn on_screen(wid: &str) -> Option<(ICoreWebView2, RECT)> {
    asks(|s| s.desk(wid).filter(|d| d.up != 0 && d.rect != RECT::default()).and_then(|d| Some((d.page.clone()?, d.rect))))
}

/// Forget every question and close every dialog window.
#[cfg(test)]
pub(super) fn reset() {
    let (hosts, timer) = asks(|s| {
        s.asked.clear();
        (s.desks.iter().map(|d| d.host).collect::<Vec<_>>(), std::mem::take(&mut s.timer))
    });
    hosts.into_iter().for_each(drop_desk);
    if timer != 0 {
        let _ = unsafe { KillTimer(None, timer) };
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::rc::Rc;

    use super::*;

    fn ask(kind: &'static str, pane: &str) -> Ask {
        Ask { kind, pane: pane.into(), fields: json!({"text": "Hi", "at": [3, 4]}), plain: String::new() }
    }

    fn window(n: usize) -> HWND {
        HWND(n as *mut _)
    }

    /// Three questions in the main window, one in another.
    fn line() -> (Asks, [u64; 4]) {
        let mut s = Asks::default();
        let ids = [("main", "a"), ("main", "b"), ("main", "a"), ("w2", "c")].map(|(wid, pane)| s.add(wid.into(), 1, ask("confirm", pane), Box::new(|_| {})));
        s.desks = vec![Desk::new("main", window(1), window(10)), Desk::new("w2", window(2), window(20))];
        (s, ids)
    }

    #[test]
    fn one_question_at_a_time_in_each_window() {
        let (mut s, [first, second, _, other]) = line();
        let here = |_: &Asked| Place::Here;
        assert_eq!((s.front("main", here), s.front("w2", here)), (Some(first), Some(other)));
        s.desk("main").unwrap().begin(first);
        assert_eq!(s.answered(window(10), first).map(|a| a.id), Some(first));
        assert_eq!(s.desk("main").unwrap().up, 0);
        assert_eq!(s.front("main", here), Some(second));
        // A page off screen keeps its question, and the next one has its turn.
        let b_away = |a: &Asked| if a.ask.pane == "b" { Place::Away } else { Place::Here };
        assert_eq!(s.front("main", b_away), Some(3));
        assert_eq!(s.front("nowhere", here), None);
    }

    #[test]
    fn an_answer_counts_once_and_only_for_the_question_on_screen() {
        let (mut s, [first, second, _, other]) = line();
        s.desk("main").unwrap().begin(second);
        assert!(s.answered(window(10), first).is_none(), "an old question");
        assert!(s.answered(window(20), second).is_none(), "another window's dialog");
        assert!(s.answered(window(20), 0).is_none(), "nothing is on screen there");
        assert_eq!(s.answered(window(10), second).map(|a| a.id), Some(second));
        assert!(s.answered(window(10), second).is_none(), "pressed twice");
        assert_eq!(s.asked.iter().map(|a| a.id).collect::<Vec<_>>(), [first, 3, other]);
    }

    #[test]
    fn a_closed_tabs_questions_are_answered_no() {
        let said = Rc::new(Cell::new(None));
        let (mut s, _) = line();
        let heard = Rc::clone(&said);
        s.add("main".into(), 1, ask("permission", "gone"), Box::new(move |r| heard.set(Some((r.yes, r.shown)))));
        let over = s.take_all(|a| a.ask.pane == "gone");
        assert_eq!((over.len(), s.asked.len()), (1, 4));
        refuse(over);
        assert_eq!(said.get(), Some((false, true)));
        s.take_all(|a| a.ask.pane == "a");
        assert_eq!(s.asked.iter().map(|a| a.ask.pane.as_str()).collect::<Vec<_>>(), ["b", "c"]);
    }

    #[test]
    fn the_page_gets_its_fields_and_not_the_place() {
        let sent: Value = serde_json::from_str(&message(7, &ask("alert", "a"))).unwrap();
        assert_eq!(sent, json!({"id": 7, "kind": "alert", "text": "Hi"}));
    }

    #[test]
    fn only_words_of_the_page_are_read() {
        assert_eq!(read(r#"{"size":[400,180.5]}"#), Some(Word::Size(400.0, 180.5)));
        assert_eq!(read(r#"{"size":[0,180]}"#), None, "nothing on it yet");
        assert_eq!(read(r#"{"size":[400]}"#), None);
        let yes = json!({"id": 3, "button": "ok", "text": "Duck"});
        assert_eq!(read(&yes.to_string()), Some(Word::Answer { id: 3, yes: true, fields: yes }));
        for no in ["cancel", "extra", "", "OK"] {
            let said = json!({"id": 3, "button": no}).to_string();
            assert!(matches!(read(&said), Some(Word::Answer { yes: false, .. })), "{no}");
        }
        for junk in ["", "ok", "{}", r#"{"id":3}"#, r#"{"button":"ok"}"#, r#"{"id":"3","button":"ok"}"#, r#"{"t":"call","id":"js-1","name":"x","args":[]}"#] {
            assert_eq!(read(junk), None, "{junk}");
        }
    }

    #[test]
    fn a_dialog_stays_inside_its_window() {
        let (client, page) = ((1200, 800), (0, 100, 1200, 700));
        assert_eq!(spot((480, 200), page, None, 8, client), (360, 108), "centred under the toolbar");
        assert_eq!(spot((480, 200), (0, 100, 300, 700), None, 8, client), (0, 108), "a narrow page");
        assert_eq!(spot((200, 300), page, Some((50, 150)), 8, client), (50, 150), "a menu at the mouse");
        assert_eq!(spot((200, 300), page, Some((1150, 700)), 8, client), (950, 400), "no room right of it or below");
        assert_eq!(spot((1500, 900), page, Some((50, 150)), 8, client), (0, 0));
    }

    #[test]
    fn the_dialogs_page_reads_the_look_and_nothing_else() {
        assert!(may_read("http://127.0.0.1:4199/__panel_api/get_appearance", 4199));
        for url in [
            "http://127.0.0.1:4199/__panel_api/get_settings",
            "http://127.0.0.1:4199/__panel_api/save_appearance",
            "http://127.0.0.1:4200/__panel_api/get_appearance",
            "http://127.0.0.1:4199/__panel_api/get_appearance/../get_settings",
            "https://example.com/__panel_api/get_appearance",
        ] {
            assert!(!may_read(url, 4199), "{url}");
        }
        assert!(!may_read("http://127.0.0.1:0/__panel_api/get_appearance", 0));
    }
}
