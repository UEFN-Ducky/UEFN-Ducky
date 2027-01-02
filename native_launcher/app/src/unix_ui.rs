//! The Mac and Linux window: a wry WebView (WebKitGTK / WKWebView) on the launcher's UI
//! port, with `shim.js` as on Windows. `Ducky-Backend` beside it is the backend, as
//! `ui.rs` runs it on Windows.

use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use supervisor::protocol::{BackendMsg, Hello};
use supervisor::{StartError, Step, Supervisor};
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy, EventLoopWindowTarget};
use tao::platform::run_return::EventLoopExtRunReturn;
use tao::window::{ResizeDirection, Window, WindowBuilder, WindowId};
use wry::WebView;

use crate::page::{Action, Bridge};
use crate::{exit, repoint, start};

const TITLE: &str = "UEFN Ducky";
const RUST_BACKEND: &str = "Ducky-Backend";
/// Same name as `ui.rs`: the install's anchor EXE (its UI build sits beside it).
const BACKEND_EXE_ENV: &str = "UEFN_DUCKY_BACKEND_EXE";
const SUP_POLL: Duration = Duration::from_millis(10);
/// How long a sign-out's or shutdown's end waits for the backend: the system kills what is
/// slower, so the launcher ends first and its run counts as closed.
const SIGNAL_WAIT: Duration = Duration::from_secs(4);

/// `shim.js` talks to `window.chrome.webview` (WebView2); wry gives `window.ipc` and
/// `evaluate_script`. Injected before the shim.
const WRY_ADAPTER_JS: &str = r#"(function () {
  if (window.chrome && window.chrome.webview) return;
  var ls = [];
  window.chrome = window.chrome || {};
  window.chrome.webview = {
    postMessage: function (s) { window.ipc.postMessage(typeof s === "string" ? s : JSON.stringify(s)); },
    addEventListener: function (t, f) { if (t === "message") ls.push(f); },
  };
  window.__duckyPost = function (m) { ls.forEach(function (f) { f({ data: m }); }); };
})();"#;

/// Injected after the shim, which names every window a Windows one. On a Mac the page then
/// leaves the header's left corner to the system's buttons and shows none of its own
/// (`nativeWindowChrome.ts` `isMacWindow`), as [`dressed`] makes the window.
const PAGE_PLATFORM_JS: &str =
    if cfg!(target_os = "macos") { "if (window.pywebview) window.pywebview.platform = \"cocoa\";" } else { "" };

/// A Mac window without a title bar of its own: Ducky's header is the bar, with the system's
/// buttons in its left corner.
#[cfg(target_os = "macos")]
fn dressed(window: WindowBuilder) -> WindowBuilder {
    use tao::platform::macos::WindowBuilderExtMacOS;
    window.with_titlebar_transparent(true).with_title_hidden(true).with_fullsize_content_view(true)
}

#[cfg(not(target_os = "macos"))]
fn dressed(window: WindowBuilder) -> WindowBuilder {
    window
}

enum UserEvent {
    /// One `postMessage` text from the main page (None) or pop-out `wid`.
    Page(Option<String>, String),
    /// The backend's first hello, or why it never came.
    Started(Result<Hello, StartError>),
    /// A later line or end from the backend.
    Step(Step),
    /// Files dropped on the window: for the page's drop and `consume_dropped_file_paths`.
    Dropped(Vec<PathBuf>),
    /// `SIGHUP` / `SIGTERM` (a sign-out or a shutdown): end as Quit does.
    Signal,
    /// A click on one of Ducky's desktop notifications.
    ToastClick(crate::unix_notify::Click),
    /// A file dialog's answer for the backend: its call id and pywebview's value.
    DialogAnswer(String, Value),
    /// Yes in the box of a window that stayed empty.
    RestartAsked,
    /// A pick in the tray icon's menu, or a click on the icon.
    #[cfg(target_os = "linux")]
    Tray(tray::MenuAction),
    /// Whether the tray icon could be shown (a panel with a StatusNotifierItem host).
    #[cfg(target_os = "linux")]
    TrayShown(bool),
}

/// What closing the main window does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
enum OnClose {
    /// Out of sight, still running: the tray (Linux) or the Dock icon (macOS) brings it back.
    Hide,
    /// Nothing would bring a hidden window back.
    Minimise,
}

/// Closing the main window never ends Ducky and its agents: Linux follows the tray's rule
/// (`close_action`), macOS hides it as its programs do.
fn main_close(tray_shown: bool) -> OnClose {
    #[cfg(target_os = "linux")]
    {
        match tray::sni::close_action(tray_shown) {
            tray::sni::CloseAction::HideToTray => OnClose::Hide,
            tray::sni::CloseAction::Minimise => OnClose::Minimise,
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = tray_shown;
        OnClose::Hide
    }
}

/// `ui.rs` `note_hidden`: `send` only on a change; one that could not go out (no backend
/// yet) is tried again the next time.
fn tell_hidden(told: &mut Option<bool>, hidden: bool, send: impl FnOnce(bool) -> bool) {
    if *told != Some(hidden) && send(hidden) {
        *told = Some(hidden);
    }
}

/// A start in the background with no tray to come back from: the window shows minimised, so
/// the taskbar still has it.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn shows_minimised_without_tray(background: bool, visible: bool, tray_shown: bool) -> bool {
    background && !visible && !tray_shown
}

/// A pop-out (focus) window the backend opened (`window_open`), as `windows.rs` `Extra`.
struct Extra {
    window: Window,
    webview: WebView,
}

/// `window_open` data: the size (`w`/`h`, else 720x520 as `focus_windows.py`) and the
/// position when both `x` and `y` are given.
fn extra_bounds(data: &Value) -> ((f64, f64), Option<(f64, f64)>) {
    let num = |k: &str| data.get(k).and_then(Value::as_f64);
    let size = (num("w").unwrap_or(720.0), num("h").unwrap_or(520.0));
    (size, num("x").zip(num("y")))
}

/// Does logical screen point `(x, y)` fall in `w`? (Wayland gives no position: never.)
fn contains(w: &Window, (x, y): (f64, f64)) -> bool {
    let (Ok(p), s, k) = (w.outer_position(), w.outer_size(), w.scale_factor()) else {
        return false;
    };
    let (left, top, width, height) = (p.x as f64 / k, p.y as f64 / k, s.width as f64 / k, s.height as f64 / k);
    width > 0.0 && height > 0.0 && (left..left + width).contains(&x) && (top..top + height).contains(&y)
}

enum ToSup {
    Call { id: String, name: String, args: Vec<Value> },
}

/// `UEFN_DUCKY_BACKEND_EXE`, else the `uefn-ducky` stub beside this launcher: the anchor
/// the UI build is found from.
fn anchor_exe(launcher: &Path) -> PathBuf {
    std::env::var_os(BACKEND_EXE_ENV).filter(|v| !v.is_empty()).map(PathBuf::from).unwrap_or_else(|| repoint::sibling_stub(launcher))
}

/// The backend kept alive on its own thread: page calls from `rx` go to its stdin, its
/// results and events come back as [`UserEvent`]s, and each hello opens both gates of the
/// UI port to its origin.
fn supervise(cfg: supervisor::Config, gates: [Arc<server::Gate>; 2], rx: Receiver<ToSup>, ui: EventLoopProxy<UserEvent>) {
    let post = |e: UserEvent| {
        let _ = ui.send_event(e);
    };
    let open = |h: &Hello| {
        if let Some(addr) = server::origin_addr(&h.origin) {
            gates.iter().for_each(|g| g.release(addr));
        }
    };
    let gone = |end: Step| {
        gates.iter().for_each(|g| g.close());
        post(UserEvent::Step(end));
    };
    let mut sup = match Supervisor::start(cfg) {
        Ok(s) => s,
        Err(e) => {
            gates.iter().for_each(|g| g.close());
            return post(UserEvent::Started(Err(e)));
        }
    };
    let hello = sup.hello().cloned().expect("started supervisor has a hello");
    open(&hello);
    post(UserEvent::Started(Ok(hello)));
    loop {
        loop {
            match rx.try_recv() {
                Ok(ToSup::Call { id, name, args }) => {
                    if let Err(e) = sup.call(&id, &name, &args) {
                        post(UserEvent::Step(Step::Msg(BackendMsg::Result { id, result: Err(format!("backend: {e}")) })));
                    }
                }
                Err(TryRecvError::Disconnected) => {
                    sup.shutdown("launcher exit");
                    return gates.iter().for_each(|g| g.close());
                }
                Err(TryRecvError::Empty) => break,
            }
        }
        match sup.next(SUP_POLL) {
            Step::Idle => {}
            Step::Msg(msg @ (BackendMsg::Result { .. } | BackendMsg::Event { .. })) => post(UserEvent::Step(Step::Msg(msg))),
            Step::Msg(_) => {}
            Step::Restarted(h) => {
                gates[0].hold();
                open(&h);
                post(UserEvent::Step(Step::Restarted(h)));
            }
            end @ (Step::Exited | Step::Fatal(_)) => return gone(end),
        }
    }
}

fn start_backend(cfg: supervisor::Config, gates: [Arc<server::Gate>; 2], ui: EventLoopProxy<UserEvent>) -> (Sender<ToSup>, JoinHandle<()>) {
    let (tx, rx) = mpsc::channel();
    (tx, std::thread::spawn(move || supervise(cfg, gates, rx, ui)))
}

/// The launcher's error dialog: the start failed and nothing else will show a window.
fn error_box(text: &str) {
    #[cfg(target_os = "linux")]
    dialogs::portal::message(TITLE, text, false);
    #[cfg(not(target_os = "linux"))]
    {
        crate::console::print_line(text);
        dialogs::mac::message(TITLE, text, false);
    }
}

/// The same dialog as a question: true when the person chose Yes.
fn ask_box(text: &str) -> bool {
    #[cfg(target_os = "linux")]
    {
        dialogs::portal::message(TITLE, text, true)
    }
    #[cfg(not(target_os = "linux"))]
    {
        dialogs::mac::message(TITLE, text, true)
    }
}

fn resize_direction(edge: &str) -> Option<ResizeDirection> {
    Some(match edge.trim().to_ascii_lowercase().as_str() {
        "n" | "top" => ResizeDirection::North,
        "s" | "bottom" => ResizeDirection::South,
        "e" | "right" => ResizeDirection::East,
        "w" | "left" => ResizeDirection::West,
        "ne" => ResizeDirection::NorthEast,
        "nw" => ResizeDirection::NorthWest,
        "se" => ResizeDirection::SouthEast,
        "sw" => ResizeDirection::SouthWest,
        _ => return None,
    })
}

/// A window call the launcher answers itself (the same answers as `windows.rs`).
/// ponytail: the system's own title bar and frame stay (no page-drawn chrome), so the
/// caption menu and the text menu pick are no-ops here.
fn native_op(w: &Window, op: shim::NativeOp) -> Value {
    use shim::NativeOp::*;
    match op {
        GetWindowBounds => {
            let (p, s) = (w.outer_position().unwrap_or_default(), w.outer_size());
            json!({"x": p.x, "y": p.y, "width": s.width, "height": s.height, "scale": w.scale_factor()})
        }
        SetWindowBounds { x, y, width, height } => {
            w.set_outer_position(tao::dpi::PhysicalPosition::new(x, y));
            w.set_inner_size(tao::dpi::PhysicalSize::new(width.max(1) as u32, height.max(1) as u32));
            Value::Null
        }
        UsesNativeWindowChrome => json!(false),
        BeginMove => json!(w.drag_window().is_ok()),
        BeginResize { edge, .. } => json!(resize_direction(&edge).is_some_and(|d| w.drag_resize_window(d).is_ok())),
        ShowMenu => json!(false),
        IsMaximized => json!(w.is_maximized()),
        ToggleMaximize => {
            let to = !w.is_maximized();
            w.set_maximized(to);
            json!(to)
        }
        Minimize => {
            w.set_minimized(true);
            Value::Null
        }
        Hide => {
            w.set_visible(false);
            Value::Null
        }
        MenuPick { .. } => json!({"ok": false}),
        Chrome(op) => {
            chrome(w, op);
            Value::Null
        }
        // The webview's own: answered in `App::run_actions`.
        OpenDevtools | DroppedFiles { .. } => Value::Null,
    }
}

/// The title bar the page of another Ducky's window draws (`remote/ownWindow.ts`), beside the
/// system's own. Close is the app's (`App::run_actions`).
fn chrome(w: &Window, op: shim::Chrome) {
    use shim::Chrome::*;
    match op {
        Minimize => w.set_minimized(true),
        Maximize(on) => w.set_maximized(on),
        Fullscreen(on) => w.set_fullscreen(on.then_some(tao::window::Fullscreen::Borderless(None))),
        // ponytail: tao knows no work area: a tenth of the monitor is left for panels and the dock.
        Fit { picture, pad } => {
            if let Some(size) = w.current_monitor().map(|m| m.size()).filter(|_| picture.0 > 0.0 && picture.1 > 0.0) {
                let (room_w, room_h) = (f64::from(size.width) * 0.9 - pad.0, f64::from(size.height) * 0.9 - pad.1);
                let scale = (room_w / picture.0).min(room_h / picture.1).max(0.05);
                w.set_inner_size(tao::dpi::PhysicalSize::new(picture.0 * scale + pad.0, picture.1 * scale + pad.1));
            }
        }
        Close => {}
    }
}

/// That page shows Restore or Maximize, and its full screen look, by these classes (on Windows
/// `window::win` sets them).
fn state_script(op: shim::Chrome) -> Option<String> {
    let (class, on) = match op {
        shim::Chrome::Maximize(on) => ("window-maximized", on),
        shim::Chrome::Fullscreen(on) => ("window-fullscreen", on),
        _ => return None,
    };
    Some(format!("document.documentElement.classList.toggle(\"{class}\",{on})"))
}

/// Everything the event loop owns.
struct App {
    window: Window,
    webview: WebView,
    server: server::Server,
    app_data: PathBuf,
    bridge: Bridge,
    to_sup: Option<Sender<ToSup>>,
    /// This launch's arguments, handed to the backend once it said hello.
    args: Vec<OsString>,
    /// The pop-out windows by the backend's window id.
    extras: HashMap<String, Extra>,
    proxy: EventLoopProxy<UserEvent>,
    /// Dropped file paths no panel has taken yet.
    dropped: Vec<String>,
    /// The last native drop's paths, until the page's own drop (`shim.js`) takes them.
    drop_paths: Option<Vec<String>>,
    /// Set when the loop should end: the exit code.
    end: Option<u8>,
    /// The end came from a signal: the backend gets [`SIGNAL_WAIT`] at most.
    signalled: bool,
    /// Why the start failed, for the error dialog.
    failed: Option<String>,
    /// Desktop notifications, shown on a thread of their own.
    notify: crate::unix_notify::Notifier,
    /// The tray icon is up (Linux).
    tray_shown: bool,
    /// This start was `--background`: hidden until someone asks for the window.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    background: bool,
    /// What the backend was last told by `__window_hidden`.
    hidden_told: Option<bool>,
}

impl App {
    fn post_page(&self, msg: &str) {
        post(&self.webview, msg);
    }

    /// To the pop-out `wid`; gone: dropped.
    fn post_to(&self, wid: &str, msg: &str) {
        if let Some(e) = self.extras.get(wid) {
            post(&e.webview, msg);
        }
    }

    /// A page call's answer, to the window that made it (a pop-out's id is tagged).
    fn answer(&self, id: &str, outcome: Result<Value, String>) {
        match shim::untag_id(id) {
            (Some(wid), orig) => self.post_to(wid, &shim::result_message(orig, outcome)),
            (None, _) => self.post_page(&shim::result_message(id, outcome)),
        }
    }

    /// `window_open`: a second window on this event loop with the same shim; one already
    /// open for `wid` is raised instead (`windows.rs` `open_extra`).
    fn open_extra(&mut self, wid: &str, data: &Value, target: &EventLoopWindowTarget<UserEvent>) {
        if self.extras.contains_key(wid) {
            return self.raise_extra(wid);
        }
        let port = UI_PORT.get().copied().unwrap_or(0);
        let Some(url) = data.get("url").and_then(Value::as_str).map(|url| start::own_page(url, port)) else {
            return;
        };
        let title = data.get("title").and_then(Value::as_str).unwrap_or(TITLE);
        let ((w, h), at) = extra_bounds(data);
        let mut builder = WindowBuilder::new()
            .with_title(title)
            .with_inner_size(tao::dpi::LogicalSize::new(w, h))
            .with_min_inner_size(tao::dpi::LogicalSize::new(360.0, 280.0));
        if let Some((x, y)) = at {
            builder = builder.with_position(tao::dpi::LogicalPosition::new(x, y));
        }
        let Ok(window) = dressed(builder).build(target) else {
            return;
        };
        if let Ok(webview) = build_webview(&window, &url, Some(wid.to_string()), self.proxy.clone()) {
            self.extras.insert(wid.to_string(), Extra { window, webview });
        }
    }

    fn raise_extra(&self, wid: &str) {
        if let Some(e) = self.extras.get(wid) {
            e.window.set_visible(true);
            e.window.set_minimized(false);
            e.window.set_focus();
        }
    }

    /// The person closed a window: the main one goes out of sight ([`main_close`]); a pop-out
    /// goes and its tabs go back to the main window (`close_this_window`, as
    /// `focus_windows.py` on an OS close).
    fn on_close(&mut self, id: WindowId) {
        if id == self.window.id() {
            return match main_close(self.tray_shown) {
                OnClose::Hide => self.hide_main(),
                OnClose::Minimise => self.window.set_minimized(true),
            };
        }
        let Some(wid) = self.extras.iter().find(|(_, e)| e.window.id() == id).map(|(wid, _)| wid.clone()) else {
            return;
        };
        self.extras.remove(&wid);
        self.send_call(format!("launcher-close-{wid}"), "close_this_window".into(), vec![json!("os close"), json!(wid), json!(true)]);
    }

    /// `open_focus_window_at_point`: a tab let go over a pop-out joins it (true), over the
    /// main window stays where it was (false); anywhere else the backend tears off a window.
    /// The drop point first, then the cursor (the drop point is zero when it left the page).
    fn drop_tab(&mut self, id: String, args: Vec<Value>) {
        let num = |i: usize| args.get(i).and_then(Value::as_f64).unwrap_or(0.0);
        let mut points = Vec::new();
        if num(2) != 0.0 || num(3) != 0.0 {
            points.push((num(2), num(3)));
        }
        if let Ok(c) = self.window.cursor_position() {
            let k = self.window.scale_factor();
            points.push((c.x / k, c.y / k));
        }
        let hit = self.extras.iter().find(|(_, e)| points.iter().any(|p| contains(&e.window, *p))).map(|(wid, _)| wid.clone());
        if let Some(wid) = hit {
            let arg = |i: usize| args.get(i).cloned().unwrap_or_default();
            self.send_call(format!("launcher-adopt-{wid}"), "adopt_tab_into_this_focus_window".into(), vec![arg(0), arg(1), json!(wid)]);
            return self.answer(&id, Ok(json!(true)));
        }
        if points.iter().any(|p| contains(&self.window, *p)) {
            return self.answer(&id, Ok(json!(false)));
        }
        self.backend_call(id, "open_focus_window_at_point".into(), args);
    }

    /// Quit: Exit in Settings, the tray's Exit all, or a sign-out's or shutdown's signal. The
    /// loop ends and [`finish`] stops the backend.
    fn quit(&mut self) {
        self.end = Some(exit::OK);
    }

    fn backend_call(&self, id: String, name: String, args: Vec<Value>) {
        let page_call = shim::untag_id(&id).1.starts_with(shim::PAGE_ID_PREFIX);
        if !self.send_call(id.clone(), name, args) && page_call {
            self.answer(&id, Err("backend is not running".into()));
        }
    }

    fn send_call(&self, id: String, name: String, args: Vec<Value>) -> bool {
        self.to_sup.as_ref().is_some_and(|tx| tx.send(ToSup::Call { id, name, args }).is_ok())
    }

    fn run_actions(&mut self, actions: Vec<Action>) {
        for action in actions {
            match action {
                Action::Page(msg) => self.post_page(&msg),
                Action::PageTo { wid, msg } => self.post_to(&wid, &msg),
                // The header's own Close on the main window: the backend hears it is out of sight.
                Action::Native { id, op: shim::NativeOp::Hide } if shim::untag_id(&id).0.is_none() => {
                    self.hide_main();
                    self.answer(&id, Ok(Value::Null));
                }
                Action::Native { id, op: shim::NativeOp::Chrome(shim::Chrome::Close) } => {
                    let window = match shim::untag_id(&id).0 {
                        Some(wid) => self.extras.get(wid).map(|e| e.window.id()),
                        None => Some(self.window.id()),
                    };
                    if let Some(window) = window {
                        self.on_close(window);
                    }
                }
                Action::Native { id, op } => {
                    let (window, webview) = match shim::untag_id(&id).0 {
                        Some(wid) => match self.extras.get(wid) {
                            Some(e) => (&e.window, &e.webview),
                            None => continue,
                        },
                        None => (&self.window, &self.webview),
                    };
                    let value = match op {
                        shim::NativeOp::OpenDevtools => {
                            webview.open_devtools();
                            json!({"ok": true})
                        }
                        shim::NativeOp::DroppedFiles { names } => {
                            let taken = shim::take_dropped(&mut self.dropped, &names);
                            json!({"ok": true, "files": taken.iter().map(|p| shim::dropped_file_ref(p)).collect::<Vec<_>>()})
                        }
                        op => {
                            let script = if let shim::NativeOp::Chrome(op) = &op { state_script(*op) } else { None };
                            let value = native_op(window, op);
                            if let Some(script) = script {
                                let _ = webview.evaluate_script(&script);
                            }
                            value
                        }
                    };
                    self.answer(&id, Ok(value));
                }
                Action::Backend { id, name, args } if name == "open_focus_window_at_point" => self.drop_tab(id, args),
                Action::Backend { id, name, args } => self.backend_call(id, name, args),
            }
        }
    }

    fn show_main(&mut self) {
        self.window.set_visible(true);
        self.window.set_minimized(false);
        self.window.set_focus();
        self.note_hidden(false);
    }

    fn hide_main(&mut self) {
        self.window.set_visible(false);
        self.note_hidden(true);
    }

    /// Tell the backend the main window went out of sight or came back (`__window_hidden`).
    fn note_hidden(&mut self, hidden: bool) {
        let to_sup = &self.to_sup;
        tell_hidden(&mut self.hidden_told, hidden, |hidden| {
            let call = ToSup::Call { id: format!("hidden-{}", u8::from(hidden)), name: "__window_hidden".into(), args: vec![json!(hidden)] };
            to_sup.as_ref().is_some_and(|tx| tx.send(call).is_ok())
        });
    }

    #[cfg(target_os = "linux")]
    fn on_tray_shown(&mut self, shown: bool) {
        self.tray_shown = shown;
        if shows_minimised_without_tray(self.background, self.window.is_visible(), shown) {
            self.window.set_visible(true);
            self.window.set_minimized(true);
            self.note_hidden(false);
        }
    }

    /// One of Ducky's windows has the focus: the person is looking at it.
    fn has_focus(&self) -> bool {
        self.window.is_focused() || self.extras.values().any(|e| e.window.is_focused())
    }

    /// The main window first, so the chat the backend opens is in front, then the backend.
    fn on_toast_click(&mut self, click: crate::unix_notify::Click) {
        if let Some(token) = &click.token {
            // GTK reads it when the window asks for the focus: Wayland gives it only with one.
            std::env::set_var("XDG_ACTIVATION_TOKEN", token);
        }
        self.show_main();
        let (kind, id) = click.target.map(|t| (t.kind, t.id)).unwrap_or_default();
        self.send_call("toast-click".into(), "__toast_clicked".into(), vec![json!(kind), json!(id)]);
    }

    fn on_event(&mut self, name: &str, data: Value, target: &EventLoopWindowTarget<UserEvent>) {
        match name {
            "quit" => self.window.set_visible(false),
            "exit" => self.quit(), // Exit in Settings: as the tray's "Exit all"
            "show" => self.show_main(),
            "dialog" => {
                // A picker waits for the person: on the window's thread it would freeze the window.
                let answers = std::sync::Mutex::new(self.proxy.clone());
                let _ = std::thread::Builder::new().name("dialog".into()).spawn(move || {
                    if let Some((id, value)) = crate::dialog::answer(&data, |req| dialogs::show(0, req)) {
                        let _ = answers.lock().unwrap_or_else(|e| e.into_inner()).send_event(UserEvent::DialogAnswer(id, value));
                    }
                });
            }
            // The page never started, and loading it again did not help. As "dialog": off the
            // window's thread.
            "page_empty" => {
                let answers = std::sync::Mutex::new(self.proxy.clone());
                let _ = std::thread::Builder::new().name("page-empty".into()).spawn(move || {
                    if ask_box(data["text"].as_str().unwrap_or_default()) {
                        let _ = answers.lock().unwrap_or_else(|e| e.into_inner()).send_event(UserEvent::RestartAsked);
                    }
                });
            }
            // A focus window's page hook (`window.__uefnFocusTabOpen(...)`), or the main page's.
            "window_js" => {
                let js = data.get("js").and_then(Value::as_str).unwrap_or_default();
                let webview = match data.get("wid").and_then(Value::as_str).unwrap_or_default() {
                    "" | "main" => Some(&self.webview),
                    wid => self.extras.get(wid).map(|e| &e.webview),
                };
                if let Some(webview) = webview.filter(|_| !js.is_empty()) {
                    let _ = webview.evaluate_script(js);
                }
            }
            "window_open" | "window_close" | "window_raise" => {
                let Some(wid) = data.get("wid").and_then(Value::as_str).filter(|w| !w.is_empty()).map(str::to_string) else {
                    return;
                };
                match name {
                    "window_open" => self.open_extra(&wid, &data, target),
                    "window_close" => drop(self.extras.remove(&wid)),
                    _ => self.raise_extra(&wid),
                }
            }
            "toast" => {
                if let Some(toast) = toast_to_show(&data, self.has_focus()) {
                    self.notify.show(toast);
                }
            }
            // ponytail: whose website logins the Browser opens, and the sites agents may use; it
            // shows no pages on Mac/Linux yet.
            "account" | "browser_sites" => {}
            // ponytail: the icon keeps one picture here, whether UEFN is linked or not, and
            // nothing here draws on another program's window or glows around the monitor (the
            // backend says so and sends none; a page glows at its own edge).
            "uefn_mode" | "spotlight" | "screen_glow" => {}
            _ => self.post_page(&shim::event_message(name, &data)),
        }
    }

    fn on_user(&mut self, e: UserEvent, target: &EventLoopWindowTarget<UserEvent>) {
        match e {
            UserEvent::Page(wid, text) => {
                let text = page_text(text, &mut self.drop_paths);
                let actions = self.bridge.on_page_message_from(wid.as_deref(), &text);
                self.run_actions(actions);
            }
            UserEvent::Started(Ok(hello)) => {
                if hello.handoff {
                    // Another Ducky took this launch.
                    self.end = Some(exit::OK);
                    return;
                }
                self.bridge.on_hello(&hello);
                start::claim_instance(&self.args, &hello.origin, UI_PORT.get().copied().unwrap_or(0));
                self.note_hidden(!self.window.is_visible());
                // A version newer than current.json (downloaded since): its own UI first.
                if let Some(dist) = start::hello_dist(&self.app_data, &hello.app_version) {
                    self.server.prefer_root(dist);
                }
            }
            UserEvent::Started(Err(e)) => {
                self.end = Some(start::contract_code(e.code));
                self.failed = Some(e.reason);
            }
            UserEvent::Step(Step::Msg(BackendMsg::Result { id, result })) => {
                let actions = self.bridge.on_result(&id, &result);
                self.run_actions(actions);
            }
            UserEvent::Step(Step::Msg(BackendMsg::Event { name, data })) => self.on_event(&name, data, target),
            UserEvent::Step(Step::Restarted(h)) => {
                self.bridge.on_hello(&h);
                // The new backend knows nothing of the window: tell it again.
                self.hidden_told = None;
                self.note_hidden(!self.window.is_visible());
            }
            UserEvent::Step(Step::Exited) => self.end = Some(exit::OK),
            UserEvent::Step(Step::Fatal(e)) => self.end = Some(start::contract_code(e.code)),
            UserEvent::Step(_) => {}
            UserEvent::Dropped(paths) => self.on_native_drop(paths),
            UserEvent::Signal => {
                self.signalled = true;
                self.quit();
            }
            UserEvent::ToastClick(click) => self.on_toast_click(click),
            UserEvent::DialogAnswer(id, value) => {
                self.send_call(id, "__dialog_result".into(), vec![value]);
            }
            UserEvent::RestartAsked => {
                self.send_call("page-empty".into(), "__restart_ducky".into(), Vec::new());
            }
            #[cfg(target_os = "linux")]
            UserEvent::Tray(tray::MenuAction::Open) => self.show_main(),
            #[cfg(target_os = "linux")]
            UserEvent::Tray(tray::MenuAction::ExitAll) => self.quit(),
            #[cfg(target_os = "linux")]
            UserEvent::TrayShown(shown) => self.on_tray_shown(shown),
        }
    }

    /// The window's own drop comes before the page's DOM drop: its paths wait for that.
    /// ponytail: kept for panels until one asks; a drop no panel claims stays until the next.
    fn on_native_drop(&mut self, paths: Vec<PathBuf>) {
        self.dropped = paths.iter().map(|p| p.to_string_lossy().into_owned()).collect();
        self.drop_paths = Some(self.dropped.clone());
    }
}

/// The tray icon on a thread of its own: D-Bus may take a while to answer, and the icon lives
/// as long as its handle, which this thread keeps until Ducky ends.
#[cfg(target_os = "linux")]
fn spawn_tray(proxy: EventLoopProxy<UserEvent>) {
    let _ = std::thread::Builder::new().name("tray".into()).spawn(move || {
        let picks = std::sync::Mutex::new(proxy.clone());
        let shown = tray::sni::spawn(move |action| {
            let _ = picks.lock().unwrap_or_else(|e| e.into_inner()).send_event(UserEvent::Tray(action));
        });
        let _ = proxy.send_event(UserEvent::TrayShown(shown.is_ok()));
        if let Ok(_handle) = shown {
            loop {
                std::thread::park();
            }
        }
    });
}

/// The notification a `toast` event asks for, or None while one of Ducky's windows has the
/// focus (`always`: then too).
fn toast_to_show(data: &Value, focused: bool) -> Option<tray::Toast> {
    if focused && data["always"] != true {
        return None;
    }
    tray::Toast::from_event(&json!({"t": "event", "name": "toast", "data": data}))
}

/// A page message as the bridge takes it: `shim.js`'s drop becomes the `file_drop_import`
/// call with the native drop's paths, used up (none: a drop the window never saw, which
/// then does nothing), as `windows.rs` `hook_drops` does.
fn page_text(text: String, drop_paths: &mut Option<Vec<String>>) -> String {
    match shim::drop_message_id(&text) {
        Some(id) => shim::drop_call_message(&id, &drop_paths.take().unwrap_or_default()),
        None => text,
    }
}

/// The end of every run: tell the backend once (`stop`: the call channel closes, so the
/// supervisor sends bye and waits for it), then wait until that is `done`, at most `limit`
/// when one is given. True when it answered in time.
fn finish(stop: impl FnOnce(), done: impl Fn() -> bool, limit: Option<Duration>) -> bool {
    stop();
    let until = limit.map(|l| Instant::now() + l);
    while !done() {
        if until.is_some_and(|u| Instant::now() >= u) {
            return false;
        }
        std::thread::sleep(SUP_POLL);
    }
    true
}

fn post(webview: &WebView, msg: &str) {
    let _ = webview.evaluate_script(&format!("window.__duckyPost&&window.__duckyPost({msg})"));
}

/// The port Ducky's page is served on, once the UI server is bound.
static UI_PORT: std::sync::OnceLock<u16> = std::sync::OnceLock::new();

/// The init script that gives the page the launcher's local secret (S2.5): WKWebView and
/// WebKitGTK can't add a header to the page's requests, so `remoteSocket.ts`
/// `loadLocalSecret()` reads `window.__duckyLocalSecret` and sends it itself. It is set only
/// when the document's origin is the UI port's own, so a pop-out or frame showing any other
/// page (a sandbox's port) never sees it. Empty before the port is known.
fn local_secret_script(port: Option<u16>, secret: &str) -> String {
    let Some(port) = port.filter(|p| *p != 0) else { return String::new() };
    let own = format!("[\"http://127.0.0.1:{port}\", \"http://localhost:{port}\"]");
    format!("(function(){{if({own}.indexOf(location.origin)>=0){{Object.defineProperty(window,\"__duckyLocalSecret\",{{value:\"{secret}\"}});}}}})();")
}

/// The page in `window`: the main one (`wid` None) or pop-out `wid`, its calls tagged so.
fn build_webview(window: &Window, url: &str, wid: Option<String>, proxy: EventLoopProxy<UserEvent>) -> wry::Result<WebView> {
    let drops = proxy.clone();
    let builder = wry::WebViewBuilder::new()
        .with_url(url)
        .with_devtools(true)
        .with_initialization_script(local_secret_script(UI_PORT.get().copied(), server::local_secret()))
        .with_initialization_script(WRY_ADAPTER_JS)
        .with_initialization_script(shim::SHIM_JS)
        .with_initialization_script(PAGE_PLATFORM_JS)
        .with_ipc_handler(move |req: wry::http::Request<String>| {
            let _ = proxy.send_event(UserEvent::Page(wid.clone(), req.into_body()));
        })
        // false: the page still gets its DOM drop; the paths wait for it (`page_text`) and
        // for `consume_dropped_file_paths`.
        .with_drag_drop_handler(move |e| {
            if let wry::DragDropEvent::Drop { paths, .. } = e {
                let _ = drops.send_event(UserEvent::Dropped(paths));
            }
            false
        });
    #[cfg(target_os = "macos")]
    return builder.build(window);
    #[cfg(not(target_os = "macos"))]
    {
        use tao::platform::unix::WindowExtUnix;
        use wry::WebViewBuilderExtUnix;
        let vbox = window.default_vbox().ok_or(wry::Error::MessageSender)?;
        builder.build_gtk(vbox)
    }
}

/// Run Ducky in this window; returns the exit code. A start that fails shows the error
/// dialog.
pub fn run(args: &[OsString]) -> u8 {
    match run_window(args) {
        Ok(code) => code,
        Err(why) => {
            error_box(&format!("UEFN Ducky could not start.\n\n{why}"));
            exit::START_ERROR
        }
    }
}

fn run_window(args: &[OsString]) -> Result<u8, String> {
    let launcher = std::env::current_exe().unwrap_or_default();
    let app_data = ducky_instance::Config::from_env().map(|c| c.app_data).unwrap_or_default();
    let rust_exe = launcher.with_file_name(RUST_BACKEND);
    if !rust_exe.is_file() {
        return Err(format!("{RUST_BACKEND} is missing beside the launcher"));
    }
    let dist = start::ui_dist(&anchor_exe(&launcher), &app_data).ok_or("no built UI beside the launcher")?;
    let wanted = server::port::pick_panel_port(&app_data).ui_port();
    let server = server::Server::bind_ui(wanted, dist, server::DEFAULT_HOLD, server::PORT_WAIT).map_err(|e| format!("UI port {wanted}: {e}"))?;
    // Every OS: a call here without the secret gets 401.
    if let Some(s) = server::secret_if_required() {
        server.require_secret(s)
    }
    let port = server.addr().port();
    let _ = UI_PORT.set(port);
    if let Some(own) = start::web_dist(&anchor_exe(&launcher)) {
        server.fallback_root(own);
    }

    let mut argv = vec![repoint::LAUNCHER_EXE.to_string()];
    argv.extend(args.iter().map(|a| a.to_string_lossy().into_owned()));
    let hidden = std::env::var(autostart::START_HIDDEN_ENV).ok();
    let plan = autostart::plan(&argv, hidden.as_deref());

    let mut event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();
    #[cfg(target_os = "macos")]
    crate::mac_menu::install();
    let window = WindowBuilder::new()
        .with_title(TITLE)
        .with_visible(plan.show_window)
        .with_inner_size(tao::dpi::LogicalSize::new(1280.0, 820.0));
    let window = dressed(window)
        .build(&event_loop)
        .map_err(|e| format!("window: {e}"))?;
    let webview = build_webview(&window, &format!("http://127.0.0.1:{port}/"), None, event_loop.create_proxy()).map_err(|e| format!("web view: {e}"))?;
    #[cfg(target_os = "linux")]
    spawn_tray(event_loop.create_proxy());

    let mut cfg = supervisor::Config::helper(rust_exe, &app_data);
    cfg.primary = true;
    cfg.env = plan.backend_env.clone();
    if std::env::var_os(repoint::LAUNCHER_ENV).is_none() {
        cfg.env.push((repoint::LAUNCHER_ENV.into(), launcher.to_string_lossy().into_owned()));
    }
    let gates = [server.gate().clone(), server.rust_gate().clone()];
    let (to_sup, thread) = start_backend(cfg, gates, event_loop.create_proxy());
    let signals = event_loop.create_proxy();
    crate::linux::on_end_signals(move |_signal| {
        let _ = signals.send_event(UserEvent::Signal);
    });
    // The proxy goes behind a mutex: the click arrives on the watcher's thread.
    let clicks = std::sync::Mutex::new(event_loop.create_proxy());
    let notify = crate::unix_notify::Notifier::start(move |click| {
        let _ = clicks.lock().unwrap_or_else(|e| e.into_inner()).send_event(UserEvent::ToastClick(click));
    });

    let mut app = App {
        window,
        webview,
        server,
        app_data,
        bridge: Bridge::new(shim::cache::default_path().map(|p| shim::cache::StartupCache::load(p, crate::APP_VERSION))),
        to_sup: Some(to_sup),
        args: args.to_vec(),
        extras: HashMap::new(),
        proxy: event_loop.create_proxy(),
        dropped: Vec::new(),
        drop_paths: None,
        end: None,
        signalled: false,
        failed: None,
        notify,
        tray_shown: false,
        background: plan.background,
        hidden_told: None,
    };
    event_loop.run_return(|event, target, flow| {
        *flow = ControlFlow::Wait;
        match event {
            Event::UserEvent(e) => app.on_user(e, target),
            Event::WindowEvent { window_id, event: WindowEvent::CloseRequested, .. } => app.on_close(window_id),
            // The Dock icon clicked while the window is hidden.
            #[cfg(target_os = "macos")]
            Event::Reopen { .. } => app.show_main(),
            // The Dock's Quit (macOS) ends this process right after: the backend gets its bye here.
            Event::LoopDestroyed if app.end.is_none() => {
                app.end = Some(exit::OK);
                finish(|| app.to_sup = None, || thread.is_finished(), Some(SIGNAL_WAIT));
                start::release_instance();
            }
            _ => {}
        }
        if app.end.is_some() {
            *flow = ControlFlow::Exit;
        }
    });
    let code = app.end.unwrap_or(exit::OK);
    let failed = app.failed.take();
    // Closing the call channel is the backend's bye; wait for it to stop (a signal's end
    // only so long: past it the launcher ends and the backend finishes on its own).
    let limit = app.signalled.then_some(SIGNAL_WAIT);
    app.window.set_visible(false);
    if finish(|| drop(app), || thread.is_finished(), limit) {
        let _ = thread.join();
    }
    start::release_instance();
    match failed {
        Some(why) => Err(why),
        None => Ok(code),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pop_out_bounds_follow_focus_windows_py() {
        assert_eq!(extra_bounds(&json!({"w": 800, "h": 600, "x": 10, "y": 20})), ((800.0, 600.0), Some((10.0, 20.0))));
        assert_eq!(extra_bounds(&json!({"x": null, "y": 5})), ((720.0, 520.0), None));
    }

    /// A stand-in for the supervisor thread: told to stop when its channel closes, it
    /// answers (ends) `takes` later.
    fn stand_in(takes: Duration) -> (Sender<ToSup>, JoinHandle<()>) {
        let (tx, rx) = mpsc::channel::<ToSup>();
        let thread = std::thread::spawn(move || {
            while rx.recv().is_ok() {}
            std::thread::sleep(takes);
        });
        (tx, thread)
    }

    #[test]
    fn the_end_tells_the_backend_once_and_waits_for_its_answer() {
        let (tx, thread) = stand_in(Duration::from_millis(100));
        let mut told = 0;
        let started = Instant::now();
        assert!(finish(|| {
            told += 1;
            drop(tx);
        }, || thread.is_finished(), Some(SIGNAL_WAIT)));
        assert!(started.elapsed() >= Duration::from_millis(100), "waited for the answer");
        assert!(started.elapsed() < SIGNAL_WAIT);
        assert_eq!(told, 1, "told to stop once");
        thread.join().unwrap();
    }

    #[test]
    fn a_signals_end_stops_waiting_at_the_limit() {
        let (tx, thread) = stand_in(Duration::from_secs(30));
        let started = Instant::now();
        assert!(!finish(|| drop(tx), || thread.is_finished(), Some(Duration::from_millis(150))));
        let waited = started.elapsed();
        assert!(waited >= Duration::from_millis(150) && waited < Duration::from_secs(5), "{waited:?}");
    }

    #[test]
    fn a_signal_ends_through_quit_like_the_window_closing() {
        let src = include_str!("unix_ui.rs");
        let code = src.split("#[cfg(test)]").next().unwrap();
        let arm = &code[code.find("UserEvent::Signal => {").expect("the signal's arm")..];
        assert!(arm[..arm.find('}').unwrap()].contains("self.quit()"), "a signal quits");
        // Closing the main window follows `main_close`; only a signal, Exit all or the backend ends Ducky.
        let close = &code[code.find("fn on_close(").unwrap()..];
        let close = &close[..close.find("\n    }\n").unwrap()];
        assert!(close.contains("match main_close(self.tray_shown)") && !close.contains("self.quit()"), "closing the window never quits");
        assert!(code.contains("UserEvent::Tray(tray::MenuAction::ExitAll) => self.quit(),"), "Exit all quits");
        assert!(code.contains("\"exit\" => self.quit(),"), "so does Exit in Settings");
        // macOS ends the process by itself after the Dock's Quit: the backend's bye comes first.
        let dock = &code[code.find("Event::LoopDestroyed if app.end.is_none()").expect("the Dock's Quit")..];
        assert!(dock[..dock.find("\n            }\n").unwrap()].contains("finish(|| app.to_sup = None, || thread.is_finished(), Some(SIGNAL_WAIT))"));
        assert!(code.contains("UserEvent::Tray(tray::MenuAction::Open) => self.show_main(),"), "Open shows the window");
        assert!(code.contains("crate::linux::on_end_signals(") && code.contains("send_event(UserEvent::Signal)"), "the signals are hooked");
        assert!(code.contains("if finish(|| drop(app), || thread.is_finished(), limit)"), "every end goes through finish");
    }

    #[test]
    fn the_pages_drop_takes_the_native_drops_paths_once() {
        let mut pending = Some(vec!["/home/me/a.png".to_string()]);
        let call: Value = serde_json::from_str(&page_text(r#"{"t":"drop","id":"js-4"}"#.into(), &mut pending)).unwrap();
        assert_eq!(call, json!({"t": "call", "id": "js-4", "name": "file_drop_import", "args": [["/home/me/a.png"]]}));
        assert_eq!(pending, None);
        // A second drop the window never saw: no paths, so it does nothing.
        let call: Value = serde_json::from_str(&page_text(r#"{"t":"drop","id":"js-5"}"#.into(), &mut pending)).unwrap();
        assert_eq!(call["args"], json!([[]]));
        // Any other message passes as it came.
        let other = r#"{"t":"call","id":"js-6","name":"get_version","args":[]}"#.to_string();
        assert_eq!(page_text(other.clone(), &mut pending), other);
    }

    #[test]
    fn no_toast_while_a_ducky_window_has_the_focus() {
        let data = json!({"title": "Chat", "text": "Needs your answer.", "kind": "chat", "id": "c1", "level": "ask"});
        assert_eq!(toast_to_show(&data, true), None);
        let mut start = data.clone();
        start["always"] = true.into();
        assert!(toast_to_show(&start, true).is_some(), "one that says so shows in front too");
        let toast = toast_to_show(&data, false).expect("shown while Ducky is in the back");
        assert_eq!((toast.title.as_str(), toast.message.as_str()), ("Chat", "Needs your answer."));
        assert_eq!(toast.target, Some(tray::ToastTarget { kind: "chat".into(), id: "c1".into() }));
    }

    #[test]
    fn a_toast_event_is_shown_and_its_click_reaches_the_backend_after_the_window() {
        let src = include_str!("unix_ui.rs");
        let code = src.split("#[cfg(test)]").next().unwrap();
        let arm = &code[code.find("\"toast\" => {").expect("the toast arm")..];
        assert!(arm[..arm.find("\n            }\n").unwrap()].contains("self.notify.show(toast)"), "a toast is shown, not dropped");
        let click = &code[code.find("fn on_toast_click(").unwrap()..];
        let click = &click[..click.find("\n    }\n").unwrap()];
        let (up, told) = (click.find("self.show_main()").expect("the window comes up"), click.find("\"__toast_clicked\"").expect("the backend is told"));
        assert!(up < told, "the window comes up first");
        assert!(code.contains("UserEvent::ToastClick(click) => self.on_toast_click(click)"));
    }

    #[test]
    fn a_file_dialog_never_waits_on_the_windows_thread() {
        let src = include_str!("unix_ui.rs");
        let code = src.split("#[cfg(test)]").next().unwrap();
        let arm = &code[code.find("\"dialog\" => {").expect("the dialog arm")..];
        let arm = &arm[..arm.find("\n            }\n").unwrap()];
        let (thread, shown) = (arm.find("std::thread::Builder::new()").expect("its own thread"), arm.find("dialogs::show(").expect("the dialog"));
        assert!(thread < shown, "the dialog runs on its own thread");
        assert!(arm.contains("UserEvent::DialogAnswer(id, value)") && !arm.contains("self.send_call("), "the answer comes back through the loop");
        assert!(code.contains("UserEvent::DialogAnswer(id, value) => {\n                self.send_call(id, \"__dialog_result\".into(), vec![value]);"));
    }

    #[test]
    fn closing_hides_with_a_tray_and_minimises_without() {
        #[cfg(target_os = "linux")]
        {
            assert_eq!(main_close(true), OnClose::Hide);
            assert_eq!(main_close(false), OnClose::Minimise);
        }
        // macOS: the Dock icon brings it back (`Event::Reopen`), tray or not.
        #[cfg(target_os = "macos")]
        assert!(main_close(true) == OnClose::Hide && main_close(false) == OnClose::Hide);
    }

    #[test]
    fn the_hidden_state_is_sent_only_when_it_changes() {
        let mut told = None;
        let mut sent = Vec::new();
        for (hidden, delivered) in [(false, true), (false, true), (true, false), (true, true), (true, true), (false, true)] {
            tell_hidden(&mut told, hidden, |h| {
                sent.push(h);
                delivered
            });
        }
        // The second `false` and the last `true` were already known; the undelivered one was tried again.
        assert_eq!(sent, [false, true, true, false]);
        assert_eq!(told, Some(false));
    }

    #[test]
    fn a_background_start_stays_hidden_only_with_a_tray() {
        assert!(!shows_minimised_without_tray(true, false, true), "hidden in the tray");
        assert!(shows_minimised_without_tray(true, false, false), "no tray: minimised, never lost");
        assert!(!shows_minimised_without_tray(false, true, false), "a normal start is left as it is");
        assert!(!shows_minimised_without_tray(true, true, false), "already shown");
    }

    #[test]
    fn the_other_duckys_page_hears_what_its_window_became() {
        assert_eq!(state_script(shim::Chrome::Fullscreen(true)).as_deref(), Some("document.documentElement.classList.toggle(\"window-fullscreen\",true)"));
        assert_eq!(state_script(shim::Chrome::Maximize(false)).as_deref(), Some("document.documentElement.classList.toggle(\"window-maximized\",false)"));
        assert_eq!(state_script(shim::Chrome::Minimize), None);
    }

    #[test]
    fn resize_edges_map_to_directions() {
        assert!(matches!(resize_direction("se"), Some(ResizeDirection::SouthEast)));
        assert!(matches!(resize_direction(" N "), Some(ResizeDirection::North)));
        assert!(resize_direction("middle").is_none());
    }

    #[test]
    fn the_adapter_runs_before_the_shim_and_feeds_it() {
        assert!(WRY_ADAPTER_JS.contains("window.ipc.postMessage") && WRY_ADAPTER_JS.contains("__duckyPost"));
        assert!(shim::SHIM_JS.contains("window.chrome && window.chrome.webview"));
    }

    #[test]
    fn only_a_mac_page_is_told_it_is_one() {
        assert_eq!(PAGE_PLATFORM_JS.contains("\"cocoa\""), cfg!(target_os = "macos"));
        let page = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../ducky_app/frontend/ui_web/web/src/utils/nativeWindowChrome.ts");
        assert!(std::fs::read_to_string(page).unwrap().contains("platform === \"cocoa\""), "the page asks for another name");
    }

    #[test]
    fn the_ui_server_switches_the_guard_on_right_after_binding() {
        let src = include_str!("unix_ui.rs");
        let code = src.split("#[cfg(test)]").next().unwrap();
        assert_eq!(code.matches("require_secret(").count(), 1);
        let bind = code.find("Server::bind_ui(").expect("bind_ui");
        let guard = code.find("require_secret(").unwrap();
        assert!(bind < guard && code[bind..guard].matches('\n').count() <= 4, "right after bind_ui");
    }

    #[test]
    fn the_window_gives_the_page_the_secret_for_its_own_origin_only() {
        let script = local_secret_script(Some(4199), "ab12");
        assert!(script.contains("\"http://127.0.0.1:4199\"") && script.contains("\"http://localhost:4199\""), "{script}");
        assert!(script.contains("indexOf(location.origin)>=0") && script.contains("__duckyLocalSecret") && script.contains("\"ab12\""), "{script}");
        // No port yet, or port 0: no script, so no page gets it.
        assert_eq!(local_secret_script(None, "ab12"), "");
        assert_eq!(local_secret_script(Some(0), "ab12"), "");
    }
}
