//! The real [`Host`]: the window, splash, tray, page shim and native dialogs on the UI
//! thread, and the supervisor on its own thread. The two talk over channels; the
//! supervisor wakes the UI thread with a message to a hidden message-only window (thread
//! messages would be lost in the move/resize and dialog modal loops).

use std::cell::RefCell;
use std::ffi::OsString;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use autostart::StartPlan;
use ducky_instance::{InstanceLock, Launch, RealSystem};
use serde_json::{json, Value};
use supervisor::protocol::{BackendMsg, Hello};
use supervisor::{StartError, Step, Supervisor};
use webview2_com::Microsoft::Web::WebView2::Win32::*;
use webview2_com::{
    take_pwstr, AddScriptToExecuteOnDocumentCreatedCompletedHandler, NavigationCompletedEventHandler,
    NavigationStartingEventHandler, ProcessFailedEventHandler, WebMessageReceivedEventHandler,
};
use window::recover::{self, Failed};
use windows::core::{w, Interface, HSTRING, PCWSTR, PWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Shell::{ExtractIconW, ShellExecuteW};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::page::{Action, Bridge};
use crate::start::{self, End, Host, MemoryAnswer};
use crate::{closing, crash_dump, dialog, LOCK_WAIT};

// ponytail: not `mod windows` — that name would shadow the `windows` crate in this file.
#[path = "windows.rs"]
mod wins;
use wins::{create_main, create_msg_window, hide_all, native_op, show_main};
#[path = "browser_pane.rs"]
mod panes;
#[path = "capture.rs"]
mod capture;
#[path = "spotlight.rs"]
mod spotlight;
#[path = "glow.rs"]
mod glow;

const WM_WAKE: u32 = WM_APP + 1;
const TITLE: &str = "UEFN Ducky";
const BACKEND_EXE_ENV: &str = "UEFN_DUCKY_BACKEND_EXE";
/// A Vite dev URL replaces the bundled page: no static UI from here then.
const WEB_DEV_ENV: &str = "UEFN_DUCKY_WEB_DEV";
/// How often the supervisor thread looks for page calls between backend lines.
/// ponytail: polling, a wake pipe if 10 ms of call latency ever shows.
const SUP_POLL: Duration = Duration::from_millis(10);
/// A dead browser's processes get this long to exit before the profile is opened again (the
/// browser panes wait as long).
const REBUILD_AFTER_MS: u32 = 1500;

enum ToUi {
    Started(Result<(Hello, Option<u32>), StartError>),
    Step(Step),
}

enum ToSup {
    Call { id: String, name: String, args: Vec<Value> },
    Quit,
}

struct Ui {
    t0: Instant,
    app_data: PathBuf,
    record: report::LauncherRecord,
    msg_hwnd: HWND,
    main: Option<HWND>,
    main_prev_proc: isize,
    splash_hwnd: Option<HWND>,
    splash: splash::Splash,
    webview: Option<ICoreWebView2>,
    /// about:blank loaded and the shim installed: real navigations may start.
    page_host_ready: bool,
    url: Option<String>,
    navigated: bool,
    /// The static UI and the held backend paths on the public port (`serve_static`).
    server: Option<server::Server>,
    hello_seen: bool,
    /// Page calls, backend results and the start-up cache.
    bridge: Bridge,
    ready_written: bool,
    painted_ms: Option<u64>,
    window_ms: u64,
    /// Shared, so a notification is shown outside the state's borrow: Windows runs this
    /// thread's window procedures while the taskbar answers.
    tray: Option<Rc<tray::win::Tray>>,
    /// The program's own icon: the tray's while UEFN is linked.
    tray_icon: *mut std::ffi::c_void,
    /// The icon of a missing or stuck link to UEFN (None: linked).
    link_icon: Option<wins::LinkIcon>,
    to_sup: Option<Sender<ToSup>>,
    from_sup: Option<Receiver<ToUi>>,
    sup_thread: Option<JoinHandle<()>>,
    started: Option<Result<(Hello, Option<u32>), StartError>>,
    end: Option<End>,
    /// The backend's pop-out windows (`window_open`).
    extras: wins::Registry,
    /// The main window's hidden state as last told to the backend (None: not told yet).
    hidden_told: Option<bool>,
    /// On an update start, ducky.db's schema before this version's backend ran: the rollback
    /// refuses once it moved on (`rollback::db_moved`).
    schema_before: Option<i64>,
    /// The main page's reloads after its renderer died or hung (`recover::MAX_RELOADS`).
    reloads: recover::ReloadBudget,
    /// The main window's WebView2 is being made again (its browser died).
    rebuilding: bool,
    /// `window_crash_reload` calls sent so far (their call ids count up).
    crash_reloads_told: u32,
}

thread_local! {
    static UI: RefCell<Option<Ui>> = const { RefCell::new(None) };
}

/// Run `f` on the UI state. Never call into Win32 that can re-enter (dialogs, message
/// pumps, DestroyWindow) inside `f`: take what you need out first.
fn with<R>(f: impl FnOnce(&mut Ui) -> R) -> Option<R> {
    UI.with(|u| u.borrow_mut().as_mut().map(f))
}

fn ms_since(t0: Instant) -> u64 {
    t0.elapsed().as_millis() as u64
}

/// The low-memory question's answer in this launch's record (`low_memory_start_<answer>`).
fn low_memory_answer(record: &report::LauncherRecord) -> Option<String> {
    record.stages.iter().find_map(|(n, _)| n.strip_prefix("low_memory_start_").map(str::to_string))
}

/// Stage `name` unless the record has it: `webview_ready` and `page_loaded` say when the
/// first control and the first page were there, not a rebuilt one's. True when it is new.
fn stage_once(record: &mut report::LauncherRecord, name: &str) -> bool {
    let new = !record.stages.iter().any(|(n, _)| n == name);
    if new {
        record.stage(name);
    }
    new
}

/// `UEFN_DUCKY_BACKEND_EXE`, else `UEFN-Ducky.exe` beside this EXE: the install's anchor
/// (its icon, UI build and `Ducky-Backend.exe` sit beside it).
fn backend_exe() -> PathBuf {
    if let Some(p) = std::env::var_os(BACKEND_EXE_ENV).filter(|v| !v.is_empty()) {
        return PathBuf::from(p);
    }
    let dir = std::env::current_exe().ok().and_then(|p| p.parent().map(PathBuf::from)).unwrap_or_default();
    dir.join("UEFN-Ducky.exe")
}

/// Both gates of the UI port to the backend at `origin`: every backend path, and the ones
/// Remote View's stream forwards. False when `origin` does not parse.
fn release_gates(srv: &server::Server, origin: &str) -> bool {
    if let Some(addr) = server::origin_addr(origin) {
        srv.rust_gate().release(addr);
    }
    srv.release_origin(origin)
}

/// `1`: the error dialog goes to stderr, so an unattended run (a test, a CI check) never waits
/// on a click.
const NO_DIALOGS_ENV: &str = "UEFN_DUCKY_NO_DIALOGS";

/// The launcher's error dialog: the start failed and nothing else will show a window.
fn error_box(text: &str) {
    if crate::env_is(NO_DIALOGS_ENV, "1") {
        eprintln!("{text}");
        return;
    }
    unsafe {
        let _ = MessageBoxW(None, &HSTRING::from(text), &HSTRING::from(TITLE), MB_OK | MB_ICONERROR);
    }
}

/// The same dialog as a question: true when the person chose Yes. Never asks unattended.
fn ask_box(text: &str) -> bool {
    if crate::env_is(NO_DIALOGS_ENV, "1") {
        eprintln!("{text}");
        return false;
    }
    unsafe { MessageBoxW(None, &HSTRING::from(text), &HSTRING::from(TITLE), MB_YESNO | MB_ICONERROR) == IDYES }
}

/// Set (any value): no low-memory question at launch, as for the Python window.
const SKIP_LOW_MEMORY_ENV: &str = "DUCKY_SKIP_LOW_MEMORY_CHECK";
/// The backend reads the launch's low-memory answer (`retry`, `continue`, `auto`) and the GB
/// free when it was asked from these, and sends them as `pc.low_memory_start`.
const LOW_MEMORY_ANSWER_ENV: &str = "DUCKY_LOW_MEMORY_START";
const LOW_MEMORY_FREE_ENV: &str = "DUCKY_LOW_MEMORY_START_FREE_GB";

#[link(name = "user32")]
extern "system" {
    /// MessageBoxW that closes itself after `ms` and then answers 32000. Exported by user32
    /// since XP but undocumented; `low_memory._message_box` used it too.
    fn MessageBoxTimeoutW(hwnd: HWND, text: PCWSTR, caption: PCWSTR, kind: u32, lang: u16, ms: u32) -> i32;
}

/// The launcher's own low-memory box: no page exists yet. Unattended: Continue.
fn low_memory_box(text: &str, timed: bool) -> MemoryAnswer {
    if crate::env_is(NO_DIALOGS_ENV, "1") {
        eprintln!("{text}");
        return MemoryAnswer::Continue;
    }
    let kind = MB_CANCELTRYCONTINUE | MB_ICONWARNING | MB_SETFOREGROUND | MB_TOPMOST;
    let (text, title) = (HSTRING::from(text), HSTRING::from("UEFN Ducky: PC almost out of memory"));
    let answer = unsafe {
        if timed {
            MessageBoxTimeoutW(HWND::default(), PCWSTR(text.as_ptr()), PCWSTR(title.as_ptr()), kind.0, 0, start::LOW_MEMORY_RECHECK_S * 1000)
        } else {
            MessageBoxW(None, &text, &title, kind).0
        }
    };
    match answer {
        2 => MemoryAnswer::Cancel,
        10 => MemoryAnswer::Retry,
        32000 => MemoryAnswer::Timeout,
        _ => MemoryAnswer::Continue,
    }
}

/// The failed start's dialog text, and whether it offers WebView2's download page (exit 20,
/// with the version this PC has when it is only too old). Every other code as before.
fn fallback_text(code: u8, reason: &str, error: &str, webview2_found: Option<&str>) -> (String, bool) {
    if code == crate::exit::WEBVIEW2_MISSING {
        return (window::webview2_missing_message(webview2_found), true);
    }
    (format!("UEFN Ducky could not start ({reason}).\n\n{error}"), false)
}

pub struct UiHost {
    args: Vec<OsString>,
    lock: Option<InstanceLock>,
    /// The free memory (GB) the low-memory check first read.
    first_free_gb: Option<f64>,
}

impl UiHost {
    pub fn new(args: Vec<OsString>) -> UiHost {
        let app_data = ducky_instance::Config::from_env().map(|c| c.app_data).unwrap_or_default();
        UI.with(|u| {
            *u.borrow_mut() = Some(Ui {
                t0: Instant::now(),
                app_data,
                record: report::LauncherRecord::new(crate::APP_VERSION),
                msg_hwnd: HWND::default(),
                main: None,
                main_prev_proc: 0,
                splash_hwnd: None,
                splash: splash::Splash::new(false),
                webview: None,
                page_host_ready: false,
                url: None,
                navigated: false,
                server: None,
                hello_seen: false,
                bridge: Bridge::new(
                    shim::cache::default_path().map(|p| shim::cache::StartupCache::load(p, crate::APP_VERSION)),
                ),
                ready_written: false,
                painted_ms: None,
                window_ms: 0,
                tray: None,
                tray_icon: std::ptr::null_mut(),
                link_icon: None,
                to_sup: None,
                from_sup: None,
                sup_thread: None,
                started: None,
                end: None,
                extras: Default::default(),
                hidden_told: None,
                schema_before: None,
                reloads: Default::default(),
                rebuilding: false,
                crash_reloads_told: 0,
            })
        });
        UiHost { args, lock: None, first_free_gb: None }
    }

    /// The plan for these args (argv[0] put back, as `autostart::plan` expects).
    pub fn plan(&self) -> StartPlan {
        let mut argv = vec!["Ducky-Launcher.exe".to_string()];
        argv.extend(self.args.iter().map(|a| a.to_string_lossy().into_owned()));
        let hidden = std::env::var(autostart::START_HIDDEN_ENV).ok();
        autostart::plan(&argv, hidden.as_deref())
    }
}

impl Host for UiHost {
    fn hand_off(&mut self) -> bool {
        // Held until the backend said hello (it has claimed panel.pid by then), so a second
        // launch waits for this one and then hands off to it.
        self.lock = Some(InstanceLock::acquire(LOCK_WAIT));
        // This launch was a click, so it may bring a window forward; the living Ducky raises
        // its own on the hand-off (`show`), which Windows refuses a background process otherwise.
        unsafe {
            let _ = AllowSetForegroundWindow(ASFW_ANY);
        }
        if let Some(cfg) = ducky_instance::Config::from_env() {
            if closing::see_off(&self.args, &cfg) {
                self.stage("last_window_ended");
            }
            if matches!(ducky_instance::decide_launch(&self.args, &cfg, &RealSystem), Launch::HandedOff | Launch::LeftRunning) {
                return true;
            }
        }
        if let Some(step) = closing::take_note(&crash_dump::folder()) {
            self.stage(&format!("last_closing_hung_{step}"));
        }
        false
    }

    fn free_memory_gb(&mut self) -> Option<f64> {
        if std::env::var_os(SKIP_LOW_MEMORY_ENV).is_some_and(|v| !v.is_empty()) {
            return None;
        }
        // RAM, or what Windows may still promise to programs when that is less.
        let gb = backend::app_services::low_memory::left()?.free();
        self.first_free_gb.get_or_insert(gb);
        Some(gb)
    }

    fn ask_low_memory(&mut self, free_gb: f64, timed: bool) -> MemoryAnswer {
        let procs = backend::proc::table();
        let names = start::biggest_programs(procs.values().map(|p| (p.name.as_str(), p.private)), 3);
        low_memory_box(&start::low_memory_text(free_gb, &names, timed), timed)
    }

    fn serve_static(&mut self) -> bool {
        if std::env::var_os(WEB_DEV_ENV).is_some_and(|v| !v.is_empty()) {
            return false;
        }
        let app_data = with(|u| u.app_data.clone()).unwrap_or_default();
        let Some(dist) = start::ui_dist(&backend_exe(), &app_data) else {
            return false;
        };
        let wanted = server::port::pick_panel_port(&app_data).ui_port();
        // Still taken past the wait: the page goes on a free port (`Server::bind_ui`).
        let Ok(srv) = server::Server::bind_ui(wanted, dist, server::DEFAULT_HOLD, server::PORT_WAIT) else {
            return false;
        };
        if let Some(secret) = server::secret_if_required() {
            srv.require_secret(secret);
        }
        let port = srv.addr().port();
        if port != wanted {
            self.stage("ui_port_taken");
        }
        if let Some(own) = start::web_dist(&backend_exe()) {
            srv.fallback_root(own);
        }
        // A Remote View viewer's mouse and keys go to the same input lane as `window_input`.
        server::window_stream::set_input(capture::input);
        with(|u| {
            u.server = Some(srv);
            u.url = Some(format!("http://127.0.0.1:{port}/"));
        });
        true
    }

    fn release(&mut self, hello: &Hello) -> Result<(), String> {
        let released = with(|u| {
            u.hello_seen = true;
            u.bridge.on_hello(hello);
            let srv = u.server.as_ref()?;
            // A version newer than current.json (downloaded since): serve its own UI first.
            if let Some(dist) = start::hello_dist(&u.app_data, &hello.app_version) {
                srv.prefer_root(dist);
            }
            Some(release_gates(srv, &hello.origin))
        })
        .flatten();
        start::claim_instance(&self.args, &hello.origin, ui_port());
        match released {
            Some(false) => Err(format!("backend origin does not parse: {}", hello.origin)),
            _ => Ok(()),
        }
    }

    fn webview2_ok(&mut self) -> bool {
        window::check_webview2().is_ok()
    }

    fn open_window(&mut self, plan: &StartPlan) -> Result<(), String> {
        // The browser panes in a window follow it across the screen (their pages' popups).
        window::win::set_move_hook(panes::parent_moved);
        tray::win::set_process_aumid();
        let icon = unsafe { ExtractIconW(None, &HSTRING::from(backend_exe().as_os_str()), 0) };
        with(|u| {
            u.splash = splash::Splash::new(plan.show_splash);
            u.tray_icon = icon.0 as _;
        });
        if plan.show_tray {
            let t = tray::win::Tray::new(icon.0 as _, TITLE, Box::new(on_tray));
            with(|u| u.tray = t.map(Rc::new));
        }
        wins::show_link("offline"); // until the backend says otherwise
        if plan.show_window {
            create_main().map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    fn spawn_backend(&mut self, plan: &StartPlan) -> Result<(), String> {
        // The wake target first: the supervisor thread posts to it from its first line on.
        let msg_hwnd = create_msg_window().map_err(|e| e.to_string())?;
        let app_data = with(|u| {
            u.msg_hwnd = msg_hwnd;
            u.app_data.clone()
        })
        .unwrap_or_default();
        if std::env::var_os(crate::rollback::SWITCHED_FROM_ENV).is_some_and(|v| !v.is_empty()) {
            let schema = crate::rollback::db_schema(&app_data);
            with(|u| u.schema_before = schema);
        }
        let (ui_tx, from_sup) = mpsc::channel();
        let wake = msg_hwnd.0 as isize;
        // The backend is this very binary run as `--backend`: the window and its backend
        // share one image name, so Task Manager shows Ducky as one app.
        // `Ducky-Backend.exe` stays for IDE configs and the installer's checks.
        let exe = std::env::current_exe().map_err(|e| format!("the launcher cannot find itself: {e}"))?;
        let mut cfg = supervisor::Config::helper(exe, app_data);
        cfg.args = vec![crate::argv::BACKEND_FLAG.to_string()];
        cfg.primary = true;
        cfg.env = plan.backend_env.clone();
        // The low-memory answer of this launch (`start::memory_check`), for `pc.low_memory_start`.
        let answer = with(|u| low_memory_answer(&u.record)).flatten();
        if let (Some(answer), Some(free)) = (answer, self.first_free_gb) {
            cfg.env.push((LOW_MEMORY_ANSWER_ENV.into(), answer));
            cfg.env.push((LOW_MEMORY_FREE_ENV.into(), format!("{free:.1}")));
        }
        // `lsp_detect::SHIPPED_ENV`: the verse-lsp this build ships, when it ships one.
        if let Some(bin) = start::verse_lsp_bin(&backend_exe()) {
            cfg.env.push(("DUCKY_VERSE_LSP_BIN".into(), bin.to_string_lossy().into_owned()));
        }
        let (to_sup, sup_rx) = mpsc::channel();
        let handle = std::thread::spawn(move || supervise(cfg, sup_rx, ui_tx, wake));
        with(|u| {
            u.to_sup = Some(to_sup);
            u.from_sup = Some(from_sup);
            u.sup_thread = Some(handle);
        });
        Ok(())
    }

    fn wait_hello(&mut self) -> Result<Hello, StartError> {
        // Pump the window (splash, drag, tray) until the hello or a start error arrives.
        let mut msg = MSG::default();
        loop {
            if let Some(r) = with(|u| u.started.take()).flatten() {
                self.lock = None;
                return r.map(|(hello, pid)| {
                    with(|u| u.record.backend_pid = pid);
                    hello
                });
            }
            if !unsafe { GetMessageW(&mut msg, None, 0, 0) }.as_bool() {
                // Closed before the backend was up: nothing to fall back to.
                return Err(StartError { code: 0, reason: "closed before hello".into() });
            }
            unsafe {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }

    fn navigate(&mut self, hello: &Hello) -> Result<(), String> {
        let early = with(|u| u.server.is_some()).unwrap_or(false);
        // With the static UI here the page stays on the public port; hello's origin is the
        // backend's internal one, reached through the released gate.
        let url = if early { None } else { Some(window::start_url(&hello.origin).map_err(|e| e.to_string())?) };
        let shown = with(|u| {
            if let Some(url) = url {
                u.url = Some(url);
            }
            u.main.is_some()
        })
        .unwrap_or(false);
        if shown {
            navigate_when_ready();
        }
        // From the start, not only at a change: one that opened in the tray has no page, so
        // the backend starts looking for updates on the window's word.
        let main = with(|u| u.main).flatten();
        note_hidden(main.is_none_or(|h| !unsafe { IsWindowVisible(h) }.as_bool()));
        // Hidden start, or a page that painted before hello: `run_native` may let go now.
        write_ready_once();
        Ok(())
    }

    fn serve(&mut self) -> End {
        let mut msg = MSG::default();
        while unsafe { GetMessageW(&mut msg, None, 0, 0) }.as_bool() {
            unsafe {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        with(|u| u.end.take()).flatten().unwrap_or(End::Exited)
    }

    fn stage(&mut self, name: &str) {
        with(|u| u.record.stage(name));
    }

    fn end_soon(&mut self) {
        closing::end_within(closing::LIMIT, &crash_dump::folder());
    }

    fn stop_backend(&mut self) {
        let (tx, thread) = with(|u| (u.to_sup.take(), u.sup_thread.take())).unwrap_or((None, None));
        if let Some(tx) = tx {
            let _ = tx.send(ToSup::Quit);
        }
        closing::step("windows");
        hide_all(); // (the wait below is the backend's, not the person's)
        closing::step("browser_pages");
        let browser_closed = panes::close_all();
        closing::step("backend");
        if let Some(t) = thread {
            let _ = t.join();
        }
        // Last: the browser lets go of its folder meanwhile, then open logins are locked.
        closing::step("browser_files");
        browser_closed();
        closing::step("record");
    }

    fn fallback(&mut self, code: u8, error: &str, ran: bool) {
        let app_data = with(|u| u.app_data.clone()).unwrap_or_default();
        let reason = crate::starts::fallback_reason(code, error);
        let _ = crate::starts::record(&app_data, false, None, None, &reason);
        with(|u| u.record.stage(&format!("fallback_code_{code}")));
        // A start right after an update goes back to the version it came from instead. Not
        // once its backend ran: it may have upgraded ducky.db, which the older version then
        // refuses ("ducky.db is at schema N but this app knows up to N-1"), and the update,
        // marked bad, is never offered again.
        if !ran && roll_back_update() {
            return;
        }
        let found = if code == crate::exit::WEBVIEW2_MISSING { window::webview2_version() } else { None };
        let (text, offers_download) = fallback_text(code, &reason, error, found.as_deref());
        if !offers_download {
            return error_box(&text);
        }
        if ask_box(&text) {
            with(|u| u.record.stage("webview2_download_opened"));
            unsafe {
                let page = HSTRING::from(window::WEBVIEW2_DOWNLOAD_PAGE);
                let _ = ShellExecuteW(None, w!("open"), &page, PCWSTR::null(), PCWSTR::null(), SW_SHOWNORMAL);
            }
        }
    }

    fn finish(&mut self, code: u8, error: &str) {
        start::release_instance();
        with(|u| {
            let exit = report::Exit::from_code(code as i32).unwrap_or(report::Exit::StartError);
            u.record.finish(exit, error);
            if let Some(path) = report::boot_json_path() {
                let _ = report::write(&path, &u.record);
            }
        });
    }
}

// --- supervisor thread ------------------------------------------------------------------

fn supervise(cfg: supervisor::Config, rx: Receiver<ToSup>, ui: Sender<ToUi>, wake: isize) {
    let post = |m: ToUi| {
        let _ = ui.send(m);
        unsafe {
            let _ = PostMessageW(Some(HWND(wake as _)), WM_WAKE, WPARAM(0), LPARAM(0));
        }
    };
    let mut sup = match Supervisor::start(cfg) {
        Ok(s) => s,
        Err(e) => return post(ToUi::Started(Err(e))),
    };
    let hello = sup.hello().cloned().expect("started supervisor has a hello");
    post(ToUi::Started(Ok((hello, sup.backend_pid()))));
    loop {
        loop {
            match rx.try_recv() {
                Ok(ToSup::Call { id, name, args }) => {
                    if let Err(e) = sup.call(&id, &name, &args) {
                        let msg = BackendMsg::Result { id, result: Err(format!("backend: {e}")) };
                        post(ToUi::Step(Step::Msg(msg)));
                    }
                }
                Ok(ToSup::Quit) | Err(TryRecvError::Disconnected) => {
                    sup.shutdown("launcher exit");
                    return;
                }
                Err(TryRecvError::Empty) => break,
            }
        }
        let step = sup.next(SUP_POLL);
        if ends_the_window(&step) {
            // Here, not only on the window's thread: that may be what hangs.
            closing::end_within(closing::LIMIT, &crash_dump::folder());
        }
        match step {
            Step::Idle => {}
            end @ (Step::Exited | Step::Fatal(_)) => return post(ToUi::Step(end)),
            step => post(ToUi::Step(step)),
        }
    }
}

/// The backend ended, or says that it ends (`quit`) or that the person wants it (`exit`).
fn ends_the_window(step: &Step) -> bool {
    match step {
        Step::Exited => true,
        Step::Msg(BackendMsg::Event { name, .. }) => name == "quit" || name == "exit",
        _ => false, // `Fatal` too: a dialog says why
    }
}

// --- UI thread: backend lines ------------------------------------------------------------

fn drain_backend() {
    capture::run_queued();
    loop {
        let item = with(|u| u.from_sup.as_ref().map(|rx| rx.try_recv().ok())).flatten().flatten();
        match item {
            Some(ToUi::Started(r)) => {
                with(|u| u.started = Some(r));
            }
            Some(ToUi::Step(step)) => on_step(step),
            None => return,
        }
    }
}

/// The backend never said hello: a start right after an update goes back to the version
/// it came from (marked good, this one bad). True when that version started.
fn roll_back_update() -> bool {
    let from = std::env::var(crate::rollback::SWITCHED_FROM_ENV).unwrap_or_default();
    let app_data = with(|u| u.app_data.clone()).unwrap_or_default();
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let schema_before = with(|u| u.schema_before).flatten();
    let Some(spawn) = crate::rollback::plan(&app_data, &from, crate::APP_VERSION, std::process::id(), &args, schema_before) else {
        return false;
    };
    let started = spawn.start().is_ok();
    with(|u| u.record.stage(if started { "rolled_back" } else { "roll_back_failed" }));
    started
}

fn on_step(step: Step) {
    match step {
        Step::Msg(BackendMsg::Result { id, result }) => {
            let actions = with(|u| u.bridge.on_result(&id, &result)).unwrap_or_default();
            run_actions(actions);
        }
        Step::Msg(BackendMsg::Event { name, data }) => on_event(&name, data),
        Step::Msg(_) | Step::Idle => {}
        Step::Restarted(hello) => {
            // The page keeps its origin; requests wait while the new backend starts, then go
            // to its (new) internal port.
            let main = with(|u| {
                u.record.stage("restarted");
                u.bridge.on_hello(&hello);
                if let Some(s) = &u.server {
                    s.gate().hold();
                    release_gates(s, &hello.origin);
                }
                // The new backend knows nothing of the window: tell it again.
                u.hidden_told = None;
                u.main
            })
            .flatten();
            wins::settle_unseen();
            note_hidden(main.is_none_or(|h| !unsafe { IsWindowVisible(h) }.as_bool()));
        }
        Step::Exited => {
            close_gate();
            end_with(End::Exited)
        }
        Step::Fatal(e) => {
            close_gate();
            end_with(End::Fatal(e.code, e.reason))
        }
    }
}

fn close_gate() {
    with(|u| {
        if let Some(s) = &u.server {
            s.gate().close();
            s.rust_gate().close();
        }
    });
}

fn end_with(end: End) {
    with(|u| {
        u.end = Some(end);
        u.to_sup = None;
    });
    unsafe { PostQuitMessage(0) };
}

/// One of Ducky's own windows is the one the person works in.
fn in_front() -> bool {
    let mut pid = 0;
    unsafe { GetWindowThreadProcessId(GetForegroundWindow(), Some(&mut pid)) };
    pid == std::process::id()
}

/// What the backend sends (`crate::launcher_event` there). Its test
/// `every_word_between_backend_window_and_page_has_both_ends` holds both sides together.
fn on_event(name: &str, data: Value) {
    match name {
        "quit" => hide_all(), // the backend ends itself (an update's switch) and says so first
        "exit" => end_with(End::Exited), // Exit in Settings: as the tray's "Exit all"
        "show" => show_main(), // a second launch was handed to this Ducky
        // What the person already looks at needs no notification, unless it says so.
        "toast" => {
            if let Some(tray) = with(|u| u.tray.clone()).flatten().filter(|_| data["always"] == true || !in_front()) {
                tray.handle_event(&json!({"t": "event", "name": name, "data": data}));
            }
        }
        "dialog" => {
            let owner = with(|u| u.main.map(|h| h.0 as isize)).flatten().unwrap_or(0);
            if let Some((id, value)) = dialog::answer(&data, |req| dialogs::show(owner, req)) {
                send_call(id, "__dialog_result".into(), vec![value]);
            }
        }
        // The page never started, and loading it again did not help: Yes restarts Ducky.
        "page_empty" => {
            if ask_box(data["text"].as_str().unwrap_or_default()) {
                send_call("page-empty".into(), "__restart_ducky".into(), Vec::new());
            }
        }
        "window_open" | "window_close" | "window_raise" | "window_js" => wins::on_window_event(name, &data),
        "account" => panes::account_is(data.get("id").and_then(Value::as_str).unwrap_or_default()),
        "browser_sites" => panes::sites_are(&data),
        "spotlight" => spotlight::open(&data),
        // Around the monitor of the window it names; without one, of the Ducky window in use.
        "screen_glow" => glow::hear(&data, with(|u| u.main).flatten().unwrap_or_default()),
        "uefn_mode" => wins::show_link(data.get("mode").and_then(Value::as_str).unwrap_or_default()),
        _ => post_page(&shim::event_message(name, &data)),
    }
}

/// Tell the backend the main window went to the tray or came back (`__window_hidden`).
/// Its update switch waits less for a hidden window, and the version it switches to then
/// starts in the tray too instead of opening a window nobody asked for. Only changes are
/// sent; one that could not go out (no backend yet) is tried again at the next call.
pub(super) fn note_hidden(hidden: bool) {
    if with(|u| u.hidden_told == Some(hidden)).unwrap_or(true) {
        return;
    }
    let id = format!("hidden-{}", u8::from(hidden));
    if send_call(id, "__window_hidden".into(), vec![json!(hidden)]) {
        with(|u| u.hidden_told = Some(hidden));
    }
}

/// How far the page got, in this launch's record and, the first time, in the backend's too:
/// this one is written only when the launch ends, so a Ducky that is killed had none.
fn page_stage(name: &str) {
    let first = with(|u| stage_once(&mut u.record, name)).unwrap_or(false);
    if first {
        send_call(format!("stage-{name}"), "__window_stage".into(), vec![json!(name)]);
    }
}

/// A call to the backend's stdin.
/// ponytail: an answer over 1 MiB is an error on this pipe; the big ones are
/// `HTTP_ROUTED_METHODS` in the page, HTTP first.
fn send_call(id: String, name: String, args: Vec<Value>) -> bool {
    with(|u| u.to_sup.as_ref().map(|tx| tx.send(ToSup::Call { id, name, args }).is_ok())).flatten().unwrap_or(false)
}

// --- UI thread: the page ------------------------------------------------------------------

fn post_page(json_text: &str) {
    if let Some(wv) = with(|u| u.webview.clone()).flatten() {
        unsafe {
            let _ = wv.PostWebMessageAsJson(&HSTRING::from(json_text));
        }
    }
}

/// To the pop-out window `wid`; gone or not loaded yet: dropped.
fn post_to(wid: &str, json_text: &str) {
    if let Some(wv) = with(|u| u.extras.get(wid).and_then(|e| e.webview.clone())).flatten() {
        unsafe {
            let _ = wv.PostWebMessageAsJson(&HSTRING::from(json_text));
        }
    }
}

fn on_page_message(wid: Option<&str>, text: &str) {
    let actions = with(|u| u.bridge.on_page_message_from(wid, text)).unwrap_or_default();
    run_actions(actions);
}

/// Carry out bridge actions outside the state borrow (native ops call into Win32).
fn run_actions(actions: Vec<Action>) {
    for action in actions {
        match action {
            Action::Page(msg) => post_page(&msg),
            Action::PageTo { wid, msg } => post_to(&wid, &msg),
            Action::Native { id, op } => match shim::untag_id(&id) {
                (Some(wid), orig) => {
                    let value = native_op(op, with(|u| u.extras.get(wid).map(|e| e.hwnd)).flatten());
                    post_to(wid, &shim::result_message(orig, Ok(value)));
                }
                (None, _) => {
                    let value = native_op(op, with(|u| u.main).flatten());
                    post_page(&shim::result_message(&id, Ok(value)));
                }
            },
            Action::Backend { id, name, args } if name == "open_focus_window_at_point" => drop_tab(id, args),
            Action::Backend { id, name, args } => {
                // The in-app browser's panes live in these windows: answered here.
                if panes::call(&id, &name, &args) || capture::call(&id, &name, &args) {
                    continue;
                }
                let page_call = id.starts_with(shim::PAGE_ID_PREFIX);
                if !send_call(id.clone(), name, args) && page_call {
                    post_page(&shim::result_message(&id, Err("backend is not running".into())));
                }
            }
        }
    }
}

/// What becomes of a tab, by where it was let go.
#[derive(Debug, PartialEq, Eq)]
enum LetGo {
    /// Over the window it is in.
    Stays,
    /// Over another focus window.
    Joins(String),
    /// Out of a focus window, over the main one.
    GoesBack,
    /// Anywhere else.
    OwnWindow,
}

/// `from`: the tab's window; `over`: Ducky's window on top at that point, if any.
fn let_go(from: &str, over: Option<&str>) -> LetGo {
    match over {
        Some(over) if over == from => LetGo::Stays,
        Some("main") => LetGo::GoesBack,
        Some(over) if over.starts_with("focus-") => LetGo::Joins(over.to_string()),
        // Another program, the desktop, or another Ducky's window, which takes no tabs.
        _ => LetGo::OwnWindow,
    }
}

/// Ducky's window on top at `at` ("main", or a pop-out's id); none: another program's is.
fn window_at(at: POINT) -> Option<String> {
    let root = unsafe { GetAncestor(WindowFromPoint(at), GA_ROOT) };
    if with(|u| u.main).flatten() == Some(root) {
        return Some("main".into());
    }
    wins::wid_of(root)
}

/// A torn-off window's corner lies this far left of and above the mouse, which then is on the tab.
const TAB_UNDER_MOUSE: (i32, i32) = (60, 18);

/// `open_focus_window_at_point`, asked when a drag ends: the page can't know which window is
/// under the mouse, or that another program's covers it. The backend answers the page.
fn drop_tab(id: String, args: Vec<Value>) {
    let from = shim::untag_id(&id).0.unwrap_or("main").to_string();
    let mut at = POINT::default();
    let known = unsafe { GetCursorPos(&mut at) }.is_ok();
    let over = if known { window_at(at) } else { None };
    let arg = |i: usize| args.get(i).cloned().unwrap_or_default();
    let (name, args) = match let_go(&from, over.as_deref()) {
        LetGo::Stays => return answer(&id, Ok(json!(false))),
        LetGo::Joins(wid) => ("adopt_tab_into_this_focus_window", vec![arg(0), arg(1), json!(wid)]),
        LetGo::GoesBack => ("return_tab_to_main", vec![arg(0), arg(1), json!(from)]),
        LetGo::OwnWindow => {
            let dpi = window_of(&from).map_or(96, |(h, _)| unsafe { GetDpiForWindow(h) }.max(96)) as i32;
            let corner = |at: i32, off: i32| json!(at - off * dpi / 96);
            let (x, y) = if known { (corner(at.x, TAB_UNDER_MOUSE.0), corner(at.y, TAB_UNDER_MOUSE.1)) } else { (arg(2), arg(3)) };
            ("open_focus_window_at_point", vec![arg(0), arg(1), x, y, json!(from)])
        }
    };
    if !send_call(id.clone(), name.into(), args) {
        answer(&id, Err("backend is not running".into()));
    }
}

/// A page call's answer, to the window that made it (a pop-out's id is tagged).
fn answer(id: &str, outcome: Result<Value, String>) {
    #[cfg(test)]
    panes::live::answered(id, &outcome);
    match shim::untag_id(id) {
        (Some(wid), orig) => post_to(wid, &shim::result_message(orig, outcome)),
        (None, _) => post_page(&shim::result_message(id, outcome)),
    }
}

/// The launcher window `wid` ("main": the main one) and its page, once loaded.
fn window_of(wid: &str) -> Option<(HWND, Option<ICoreWebView2>)> {
    with(|u| match wid {
        "" | "main" => u.main.map(|h| (h, u.webview.clone())),
        _ => u.extras.get(wid).map(|e| (e.hwnd, e.webview.clone())),
    })
    .flatten()
}

fn app_data() -> PathBuf {
    with(|u| u.app_data.clone()).unwrap_or_default()
}

/// The message window that wakes the UI thread (`WM_WAKE`).
fn wake_hwnd() -> isize {
    with(|u| u.msg_hwnd.0 as isize).unwrap_or(0)
}

/// The port the page is served on (0 before it is known): a browser pane never shows it.
fn ui_port() -> u16 {
    let url = with(|u| u.url.clone()).flatten().unwrap_or_default();
    url.split("://").nth(1).and_then(|rest| rest.split('/').next()).and_then(|auth| auth.rsplit_once(':')).and_then(|(_, p)| p.parse().ok()).unwrap_or(0)
}

/// The first (about:blank) navigation finished: install the shim and the page handlers,
/// lift the splash above the WebView, then load the backend's page once it is known.
fn on_page_host(webview: ICoreWebView2) -> windows::core::Result<()> {
    hook_page(&webview, None)?;
    unsafe {
        let mut token = Default::default();
        let nav = NavigationCompletedEventHandler::create(Box::new(|_, _| {
            on_page_painted();
            Ok(())
        }));
        webview.add_NavigationCompleted(&nav, &mut token)?;
    }
    // The control is there: `window` → `webview_ready` is WebView2's own start-up time
    // (Dec 16: 94.9 s to the page on a 16 GB PC, and no way to say which part was slow).
    page_stage("webview_ready");
    let splash = with(|u| {
        u.webview = Some(webview);
        u.page_host_ready = true;
        u.splash_hwnd
    })
    .flatten();
    if let Some(s) = splash {
        unsafe {
            let _ = SetWindowPos(s, Some(HWND_TOP), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
        }
    }
    navigate_when_ready();
    Ok(())
}

/// A WebView2 process behind a window died or hung (`recover::failed_kind`): the main
/// window (`wid` None) or pop-out `wid`. Counted in the launch record, then that page
/// reloads (at most `recover::MAX_RELOADS` in five minutes, per window), or, the browser
/// gone, every window gets a new WebView2 ([`rebuild_windows`]).
fn on_process_failed(wid: Option<&str>, kind: i32, exit: Option<u32>, sender: Option<ICoreWebView2>) {
    let rule = recover::failed_kind(kind);
    if let Some(word) = recover::counter(kind, exit) {
        with(|u| u.record.stage(&word));
    }
    let due = match rule {
        Failed::Ignore => false,
        Failed::Reload => {
            let due = match wid {
                None => with(|u| u.reloads.allow(Instant::now())).unwrap_or(false),
                Some(w) => wins::extra_reload_due(w),
            };
            if !due {
                with(|u| u.record.stage("webview_reload_limit"));
            }
            due
        }
        // Every control of the browser reports its death: only the first one rebuilds.
        Failed::Rebuild => begin_rebuild(),
    };
    for step in crash_steps(rule, due) {
        match step {
            CrashStep::TellBackend => tell_crash_reload(),
            CrashStep::Reload => {
                if let Some(wv) = &sender {
                    unsafe {
                        let _ = wv.Reload();
                    }
                }
            }
            CrashStep::RebuildAll => unsafe {
                SetTimer(None, 0, REBUILD_AFTER_MS, Some(rebuild_windows));
            },
        }
    }
}

/// The backend's window method that marks the next page load as one after a crash: that
/// page's `get_restore_tabs` then answers the tabs it had open (`webview_recover.py`'s
/// `_mark_crash_reload`, which the Python window called right before each reload).
const WINDOW_CRASH_RELOAD: &str = "window_crash_reload";

/// What follows a failed process of the main window, in order. The backend hears of the
/// crash before the page loads again, and only then: never at the first load, never at a
/// reload the person asked for (those don't come through here), never when nothing reloads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CrashStep {
    TellBackend,
    /// The window whose page died or hung reloads; no other window.
    Reload,
    /// Every window ([`rebuild_targets`]) gets a new control after `REBUILD_AFTER_MS`.
    RebuildAll,
}

/// `due`: the window's reload is within its own budget, or no rebuild was under way yet.
fn crash_steps(rule: Failed, due: bool) -> Vec<CrashStep> {
    match (rule, due) {
        (Failed::Reload, true) => vec![CrashStep::TellBackend, CrashStep::Reload],
        (Failed::Rebuild, true) => vec![CrashStep::TellBackend, CrashStep::RebuildAll],
        _ => Vec::new(),
    }
}

/// The windows a dead browser rebuilds: the main one when there is one (and Ducky is not
/// ending), and every pop-out still open. A pop-out the person closed is not made again.
fn rebuild_targets<'a>(main: bool, popouts: impl IntoIterator<Item = (&'a str, bool)>) -> (bool, Vec<&'a str>) {
    (main, popouts.into_iter().filter(|(_, open)| *open).map(|(wid, _)| wid).collect())
}

/// `window_crash_reload` to the backend over the supervisor's stdin, as the page's own window
/// calls go. Never waited for: its answer (an id the page never made) is dropped by the
/// bridge, and a backend that hangs holds nothing up.
fn tell_crash_reload() {
    let id = with(|u| {
        u.crash_reloads_told += 1;
        format!("crash-reload-{}", u.crash_reloads_told)
    })
    .unwrap_or_else(|| "crash-reload".into());
    if !send_call(id, WINDOW_CRASH_RELOAD.into(), Vec::new()) {
        with(|u| u.record.stage("window_crash_reload_unsent"));
    }
}

/// The browser behind the main window died: its control is dead for good. The page state
/// goes back to before the first page; the caller makes a new control after `REBUILD_AFTER_MS`
/// ([`CrashStep::RebuildAll`]). Only the windows: the backend and a running agent turn go on, and
/// the page that loads again finds them. False: a rebuild is under way, Ducky is ending, or
/// there is no window to rebuild.
fn begin_rebuild() -> bool {
    with(|u| {
        if u.rebuilding || u.end.is_some() || (u.main.is_none() && u.extras.is_empty()) {
            return false;
        }
        u.rebuilding = true;
        if u.main.is_some() {
            u.webview = None;
            u.page_host_ready = false;
            u.navigated = false;
        }
        u.record.stage("webview_rebuild");
        true
    })
    .unwrap_or(false)
}

/// `REBUILD_AFTER_MS` after the browser died: a new control for the main window (hooked as
/// its first one, `wins::hook_main_control`) and for every pop-out still open
/// (`wins::rebuild_extra`, its own hook and page). Nothing is shown: a hidden or minimized
/// window stays as it is.
unsafe extern "system" fn rebuild_windows(_: HWND, _: u32, id: usize, _: u32) {
    let _ = KillTimer(None, id);
    let main = with(|u| {
        u.rebuilding = false;
        u.main.filter(|_| u.end.is_none())
    })
    .flatten()
    .filter(|h| IsWindow(Some(*h)).as_bool());
    let ending = with(|u| u.end.is_some()).unwrap_or(true);
    let popouts = if ending { Vec::new() } else { wins::popouts() };
    let (main_too, extras) = rebuild_targets(main.is_some(), popouts.iter().map(|(w, open)| (w.as_str(), *open)));
    let mut failed = false;
    if let (true, Some(hwnd)) = (main_too, main) {
        failed |= window::win::rebuild(hwnd, "about:blank", Box::new(|_ok, hwnd| wins::hook_main_control(hwnd))).is_err();
    }
    for wid in extras {
        failed |= !wins::rebuild_extra(wid);
    }
    with(|u| u.record.stage(if failed { "webview_rebuild_failed" } else { "webview_rebuilt" }));
}

/// The shim, page calls and the Back-to-about:blank guard on a window's WebView2: the
/// main window (`wid` None) or a pop-out, whose page loads right after this.
fn hook_page(webview: &ICoreWebView2, wid: Option<String>) -> windows::core::Result<()> {
    unsafe {
        let done = AddScriptToExecuteOnDocumentCreatedCompletedHandler::create(Box::new(|_, _| Ok(())));
        webview.AddScriptToExecuteOnDocumentCreated(&HSTRING::from(shim::SHIM_JS), &done)?;
        let mut token = Default::default();
        let msg_wid = wid.clone();
        let msg = WebMessageReceivedEventHandler::create(Box::new(
            move |_, args: Option<ICoreWebView2WebMessageReceivedEventArgs>| {
                if let Some(a) = args {
                    let mut p = PWSTR::null();
                    if a.TryGetWebMessageAsString(&mut p).is_ok() {
                        on_page_message(msg_wid.as_deref(), &take_pwstr(p));
                    }
                }
                Ok(())
            },
        ));
        webview.add_WebMessageReceived(&msg, &mut token)?;
        let popout = wid.is_some();
        let starting = NavigationStartingEventHandler::create(Box::new(
            move |_, args: Option<ICoreWebView2NavigationStartingEventArgs>| {
                if let Some(a) = args {
                    let mut p = PWSTR::null();
                    let navigated = popout || with(|u| u.navigated).unwrap_or(false);
                    if a.Uri(&mut p).is_ok() && start::blocks_navigation(navigated, &take_pwstr(p)) {
                        a.SetCancel(true)?;
                    }
                }
                Ok(())
            },
        ));
        webview.add_NavigationStarting(&starting, &mut token)?;
        // Every window's page, the main one's and each pop-out's, comes back after a crash.
        let died_wid = wid.clone();
        let died = ProcessFailedEventHandler::create(Box::new(
            move |sender: Option<ICoreWebView2>, args: Option<ICoreWebView2ProcessFailedEventArgs>| {
                let Some(a) = args else { return Ok(()) };
                let mut kind = COREWEBVIEW2_PROCESS_FAILED_KIND::default();
                a.ProcessFailedKind(&mut kind)?;
                // WebView2 1.0.1072+ says how the process ended.
                let exit = a.cast::<ICoreWebView2ProcessFailedEventArgs2>().ok().and_then(|a2| {
                    let mut code = 0i32;
                    a2.ExitCode(&mut code).ok().map(|()| code as u32)
                });
                on_process_failed(died_wid.as_deref(), kind.0, exit, sender);
                Ok(())
            },
        ));
        webview.add_ProcessFailed(&died, &mut token)?;
    }
    // A dev run (debug port set) keeps the browser menu, as the Python window does.
    let dev = window::debug_port_from_env(std::env::var(window::config::DEBUG_PORT_ENV).ok().as_deref()).is_some();
    // An older WebView2 without the event keeps its own menu.
    let _ = wins::hook_menu(webview, !dev);
    Ok(())
}

fn navigate_when_ready() {
    let go = with(|u| {
        let early = u.server.is_some();
        if u.url.is_some() && start::should_navigate(u.page_host_ready, u.navigated, early, u.hello_seen) {
            u.navigated = true;
            u.webview.clone().zip(u.url.clone())
        } else {
            None
        }
    })
    .flatten();
    if let Some((wv, url)) = go {
        unsafe {
            let _ = wv.Navigate(&HSTRING::from(url));
        }
    }
}

fn on_page_painted() {
    if with(|u| u.navigated) == Some(true) {
        // `webview_ready` → `page_loaded`: the page's own load.
        page_stage("page_loaded");
    }
    let splash = with(|u| {
        if !u.navigated {
            return None;
        }
        if u.painted_ms.is_none() {
            u.painted_ms = Some(ms_since(u.t0));
            u.record.stage("painted");
        }
        u.splash.on_painted();
        u.splash_hwnd.take()
    })
    .flatten();
    if let Some(s) = splash {
        unsafe {
            let _ = DestroyWindow(s);
        }
    }
    write_ready_once();
}

/// The start's `starts.json` row once the page has painted (a hidden start: once hello came).
fn write_ready_once() {
    with(|u| {
        if u.ready_written || (u.main.is_some() && u.painted_ms.is_none()) {
            return;
        }
        if u.main.is_none() && !u.hello_seen {
            return;
        }
        u.ready_written = true;
        let painted = u.painted_ms.unwrap_or_else(|| ms_since(u.t0));
        let _ = start::on_ready(&u.app_data, false, std::process::id(), u.window_ms, painted);
    });
}

fn on_tray(event: tray::TrayEvent) {
    match event {
        tray::TrayEvent::Menu(tray::MenuAction::Open) => show_main(),
        tray::TrayEvent::Menu(tray::MenuAction::ExitAll) => end_with(End::Exited),
        tray::TrayEvent::ToastClicked(target) => {
            show_main();
            // Through the backend: a window made just now has no page yet that could hear it.
            if let Some(t) = target {
                send_call("toast-click".into(), "__toast_clicked".into(), vec![json!(t.kind), json!(t.id)]);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn browser_pane_calls_are_never_sent_to_a_backend() {
        // An unknown name is left to the backends; a pane name is the launcher's own.
        assert!(!super::panes::call("js-1", "get_settings", &[]));
        assert!(!super::capture::call("js-1", "get_settings", &[]));
        assert!(super::panes::METHODS.contains(&"browser_pane_set_bounds"));
    }

    use super::{crash_steps, let_go, rebuild_targets, CrashStep, LetGo};
    use window::recover::{self, Failed};

    #[test]
    fn where_a_tab_is_let_go_decides_what_becomes_of_it() {
        // Out of the main window.
        assert_eq!(let_go("main", Some("main")), LetGo::Stays);
        assert_eq!(let_go("main", Some("focus-a")), LetGo::Joins("focus-a".into()));
        assert_eq!(let_go("main", None), LetGo::OwnWindow);
        // Out of a focus window.
        assert_eq!(let_go("focus-a", Some("focus-a")), LetGo::Stays);
        assert_eq!(let_go("focus-a", Some("focus-b")), LetGo::Joins("focus-b".into()));
        assert_eq!(let_go("focus-a", Some("main")), LetGo::GoesBack);
        assert_eq!(let_go("focus-a", None), LetGo::OwnWindow);
        // The window of another Ducky takes no tabs of this one.
        assert_eq!(let_go("main", Some("ducky-key-1")), LetGo::OwnWindow);
    }

    #[test]
    fn a_dead_page_reloads_its_window_after_telling_the_backend() {
        let steps = crash_steps(recover::failed_kind(recover::RENDER_EXITED), true);
        assert_eq!(steps, [CrashStep::TellBackend, CrashStep::Reload]);
        assert_eq!(super::WINDOW_CRASH_RELOAD, "window_crash_reload");
    }

    #[test]
    fn a_hung_page_reloads_its_window_after_telling_the_backend() {
        let steps = crash_steps(recover::failed_kind(recover::RENDER_UNRESPONSIVE), true);
        assert_eq!(steps, [CrashStep::TellBackend, CrashStep::Reload]);
    }

    #[test]
    fn a_page_over_its_reload_budget_stays_and_nobody_is_told() {
        assert!(crash_steps(Failed::Reload, false).is_empty());
    }

    #[test]
    fn one_windows_crashes_never_use_up_another_windows_reloads() {
        // The main window (`Ui.reloads`) and each pop-out (`Extra.reloads`) have their own.
        let (mut main, mut popout) = (recover::ReloadBudget::default(), recover::ReloadBudget::default());
        let now = std::time::Instant::now();
        for _ in 0..recover::MAX_RELOADS {
            assert!(popout.allow(now));
        }
        assert!(!popout.allow(now));
        assert!(main.allow(now), "the main window still reloads");
    }

    #[test]
    fn a_dead_gpu_or_helper_process_changes_nothing() {
        assert!(crash_steps(recover::failed_kind(recover::GPU_EXITED), true).is_empty());
        assert!(crash_steps(Failed::Ignore, false).is_empty());
    }

    #[test]
    fn a_dead_browser_tells_the_backend_once_then_rebuilds_every_window() {
        assert_eq!(crash_steps(recover::failed_kind(recover::BROWSER_EXITED), true), [CrashStep::TellBackend, CrashStep::RebuildAll]);
        // Each control of that browser reports it: the ones after the first find the
        // rebuild under way and do nothing, so the backend hears of it once.
        assert!(crash_steps(Failed::Rebuild, false).is_empty());
    }

    #[test]
    fn a_rebuild_takes_the_main_window_and_the_open_pop_outs() {
        let popouts = [("focus-1", true), ("plan-2", false), ("chat-3", true)];
        assert_eq!(rebuild_targets(true, popouts), (true, vec!["focus-1", "chat-3"]));
        // No main window (started to the tray, or Ducky is ending): only the pop-outs.
        assert_eq!(rebuild_targets(false, popouts), (false, vec!["focus-1", "chat-3"]));
        assert_eq!(rebuild_targets(false, Vec::<(&str, bool)>::new()), (false, vec![]));
    }

    /// The text of the function starting at `start`, up to its closing brace at column 0.
    fn body<'a>(src: &'a str, start: &str) -> &'a str {
        let at = src.find(start).unwrap_or_else(|| panic!("{start} not found"));
        let rest = &src[at..];
        &rest[..rest.find("\n}\n").expect("closing brace")]
    }

    #[test]
    fn the_first_and_a_rebuilt_control_get_the_same_hooks() {
        let ui = include_str!("ui.rs");
        let wins = include_str!("windows.rs");
        // Main window: one hook (secret, drops, page host) for both paths.
        assert!(body(wins, "pub(super) fn create_main()").contains("hook_main_control(hwnd)"));
        assert!(body(ui, "unsafe extern \"system\" fn rebuild_windows(").contains("wins::hook_main_control(hwnd)"));
        let hook = body(wins, "pub(super) fn hook_main_control(");
        for part in ["send_local_secret(", "hook_drops(", "on_page_host("] {
            assert!(hook.contains(part), "{part}");
        }
        // Pop-outs: their first control and a rebuilt one, through `hook_extra`.
        assert!(body(wins, "fn open_extra(").contains("hook_extra(&key, page, hwnd)"));
        assert!(body(wins, "pub(super) fn rebuild_extra(").contains("hook_extra(&key, url, hwnd)"));
        // The crash handler is in `hook_page`, which every window's hook runs.
        assert!(body(ui, "fn hook_page(").contains("add_ProcessFailed"));
        assert!(body(wins, "fn hook_extra(").contains("hook_page("));
        // The copy of the secret filter is gone: windows.rs has the one.
        assert!(!ui.contains(concat!("fn add_", "local_secret")));
        assert!(!ui.contains(concat!("fn own_", "origin")));
    }

    #[test]
    fn the_record_holds_webview_ready_then_page_loaded_once() {
        let mut r = report::LauncherRecord::new("1.2.553");
        r.stage("window");
        assert!(super::stage_once(&mut r, "webview_ready") && super::stage_once(&mut r, "page_loaded"));
        // A rebuilt control and its page load again: the first times stay the only ones.
        assert!(!super::stage_once(&mut r, "webview_ready") && !super::stage_once(&mut r, "page_loaded"));
        let names: Vec<&str> = r.stages.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, ["launch", "window", "webview_ready", "page_loaded"]);
        let at: Vec<f64> = r.stages.iter().map(|(_, s)| *s).collect();
        assert!(at.windows(2).all(|w| w[0] <= w[1]), "{at:?}");
    }

    #[test]
    fn the_backend_gets_the_low_memory_answer_from_the_record() {
        let mut r = report::LauncherRecord::new("1.2.553");
        assert_eq!(super::low_memory_answer(&r), None);
        r.stage("instance");
        r.stage("low_memory_start_auto");
        assert_eq!(super::low_memory_answer(&r).as_deref(), Some("auto"));
    }

    #[test]
    fn exit_20_names_webview2_and_its_page_other_codes_are_unchanged() {
        let (text, offers) = super::fallback_text(20, "webview2_missing", "WebView2 missing or too old", None);
        assert!(offers);
        assert!(text.contains("WebView2 Runtime") && text.contains(window::WEBVIEW2_DOWNLOAD_PAGE), "{text}");
        let (old, _) = super::fallback_text(20, "webview2_missing", "", Some("80.0.361.48"));
        assert!(old.contains("version 80.0.361.48"), "{old}");
        let (text, offers) = super::fallback_text(23, "no_hello", "the backend never said hello", None);
        assert!(!offers);
        assert_eq!(text, "UEFN Ducky could not start (no_hello).\n\nthe backend never said hello");
    }
}
