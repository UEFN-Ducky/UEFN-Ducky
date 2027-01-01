//! In-app browser panes (was `frontend/ui_web/browser_overlay.py` + `native_host/pane_host.py`):
//! a real WebView2 per page tab, in a child window of the launcher window that shows the
//! tab. Not an iframe (X-Frame-Options sites still load) and no path back into Ducky: host
//! objects and web messages are off in the visited page.
//!
//! The page owns the tab chrome and reports the content rect in CSS px
//! (`browser_pane_set_bounds`); the pane is pinned to it, scaled by the window's client
//! size over the page viewport. State goes to that window's page as
//! `window.__uefnPanelPush({type: "browser_pane_state", ..})`.
//!
//! Only http(s) and about: navigations are allowed; Ducky's own UI (loopback on its UI
//! port or Vite's :5173) is refused, so no shell shows inside itself. The Browser's pages keep
//! their logins in a saved profile, one per Ducky account (until Dec 2026 every page was
//! InPrivate and each restart signed people out). A page is InPrivate, and nothing it logs into
//! reaches the disk, when the person chose that or opened a private window ([`kept`]), and in
//! every other plugin's web pane: those never act as the person.
//! ponytail: the `enableCdp` pref is not read here (CDP: `UEFN_DUCKY_BROWSER_CDP=1` only).
//!
//! Privacy, always on: requests to ad and tracker hosts are stopped (never YouTube, Google
//! sign-in or bot checks), by rules inside the browser for saved pages and by asking per request
//! for private ones; the boxes ads leave are hidden, and windows that are ads don't open; Edge's
//! own tracking prevention; tracking parameters (`utm_*`, `fbclid`...)
//! cut from page addresses, `Sec-GPC: 1` on every request, WebRTC kept off local IPs, SmartScreen
//! on, autofill and password saving off. The Browser's shield button turns blocking off for one
//! site: `browser_pane_command(_, "shield", {off: [hosts]})` sets those sites for every pane
//! (pages on them load ads and trackers).
//!
//! Ducky's own backend reaches the panes through the page (`launcher_panes.py` asks
//! `UiRpcBridge.tsx`'s `browser_pane`). For the Browser plugin's agent tools
//! `browser_pane_command` also takes `devtools` (one DevTools method on the page) and `behind`
//! (keep drawing while the tab is off screen).
//!
//! A child of `ui`: page calls come in through [`call`], answers go out through `ui`. This file
//! holds the panes, their place on screen and their events; its children each hold one part:
//! [`environment`] the profile and the browser's flags, [`guard`] what a page may load and
//! reach, [`shield`] ads and trackers, [`popup`] windows a page opens, [`logins`] what sites
//! leave on this PC, [`session`] cookies without an end date, [`lock`] the Windows Hello lock,
//! [`profiles`] the person's profiles, [`extensions`] what they added from the store, [`crx`] its
//! proof and [`extension_window`] its own pages, [`store_page`] the store's own button, [`warm`] the
//! start before the click, [`sleep`] and [`disk`] what may go, [`info`] the padlock and the trust
//! panel, [`ask`] Ducky's dialogs and [`dialogs`] what a page asks in them, [`downloads`] the files
//! it saves, [`fullscreen`] and [`moving`] where it is shown, [`google`] whose account it is,
//! [`reader`] the hidden pages the web tools read.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::{Duration, Instant};

use backend::api::browser_sites;
use backend::store::account::LOCAL;
use base64::Engine;
use serde_json::{json, Value};
use webview2_com::Microsoft::Web::WebView2::Win32::*;
use webview2_com::{
    take_pwstr, CapturePreviewCompletedHandler, ContentLoadingEventHandler, DOMContentLoadedEventHandler,
    DocumentTitleChangedEventHandler, ExecuteScriptCompletedHandler, HistoryChangedEventHandler,
    NavigationCompletedEventHandler, NavigationStartingEventHandler, ProcessFailedEventHandler,
    ServerCertificateErrorDetectedEventHandler, SourceChangedEventHandler,
};
use windows::core::{w, Interface, BOOL, HSTRING, PCWSTR, PWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::{CombineRgn, CreateRectRgn, CreateSolidBrush, DeleteObject, SetWindowRgn, HBRUSH, RGN_DIFF};
use windows::Win32::System::Com::{IStream, STREAM_SEEK_SET};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::GetActiveWindow;
use windows::Win32::UI::Shell::SHCreateMemStream;
use windows::Win32::UI::WindowsAndMessaging::*;

#[path = "browser_accounts.rs"]
mod accounts;
#[cfg(test)]
#[path = "browser_accounts_live.rs"]
mod accounts_live;
#[path = "browser_ask.rs"]
mod ask;
#[cfg(test)]
#[path = "browser_ask_live.rs"]
mod ask_live;
#[path = "browser_crx.rs"]
mod crx;
#[path = "browser_dialogs.rs"]
mod dialogs;
#[cfg(test)]
#[path = "browser_dialogs_live.rs"]
mod dialogs_live;
#[path = "browser_disk.rs"]
mod disk;
#[cfg(test)]
#[path = "browser_disk_live.rs"]
mod disk_live;
#[path = "browser_downloads.rs"]
mod downloads;
#[path = "browser_env.rs"]
mod environment;
#[path = "browser_extension_window.rs"]
mod extension_window;
#[cfg(test)]
#[path = "browser_extension_window_live.rs"]
mod extension_window_live;
#[path = "browser_extensions.rs"]
mod extensions;
#[cfg(test)]
#[path = "browser_extensions_live.rs"]
mod extensions_live;
#[path = "browser_fullscreen.rs"]
mod fullscreen;
#[cfg(test)]
#[path = "browser_fullscreen_live.rs"]
mod fullscreen_live;
#[path = "browser_google.rs"]
mod google;
#[path = "browser_guard.rs"]
mod guard;
#[path = "browser_info.rs"]
mod info;
#[cfg(test)]
#[path = "browser_live_tests.rs"]
pub(super) mod live;
#[path = "browser_lock.rs"]
mod lock;
#[cfg(test)]
#[path = "browser_lock_live.rs"]
mod lock_live;
#[path = "browser_logins.rs"]
mod logins;
#[path = "browser_moving.rs"]
mod moving;
#[cfg(test)]
#[path = "browser_moving_live.rs"]
mod moving_live;
#[path = "browser_popup.rs"]
mod popup;
#[cfg(test)]
#[path = "browser_popup_live.rs"]
mod popup_live;
#[path = "browser_profiles.rs"]
mod profiles;
#[cfg(test)]
#[path = "browser_profiles_live.rs"]
mod profiles_live;
#[path = "browser_reader.rs"]
mod reader;
#[cfg(test)]
#[path = "browser_reader_live.rs"]
mod reader_live;
#[path = "browser_session.rs"]
mod session;
#[cfg(test)]
#[path = "browser_session_live.rs"]
mod session_live;
#[path = "browser_shield.rs"]
mod shield;
#[cfg(test)]
#[path = "browser_shield_live.rs"]
mod shield_live;
#[path = "browser_sleep.rs"]
mod sleep;
#[path = "browser_store_page.rs"]
mod store_page;
#[cfg(test)]
#[path = "browser_store_page_live.rs"]
mod store_page_live;
#[path = "browser_warm.rs"]
mod warm;
#[cfg(test)]
#[path = "browser_warm_live.rs"]
mod warm_live;

use environment::{create_controller, newer_engine, profile_dir, start_env, wait_free, INIT_FAILED, SESSION_FAILED};
use guard::{devtools, is_allowed_url, is_app_ui_url, SELF_EMBED};
use info::{connection_kind, runtime_info, site_security};
use logins::clear_browsing_data;
use shield::{clean_tracking, shield_hosts};

const HOST_CLASS: PCWSTR = w!("DuckyBrowserPane");
/// What Ducky's page says of a page that comes on screen but is not to take the keyboard: the person
/// types in Ducky, or an agent opened it (`bridge.ts`).
const KEYBOARD_STAYS: &str = "keyboard_stays";
/// The shades behind a page ([`watch_backdrop`]).
const DARK: u8 = 16;
const WHITE: u8 = 255;
/// A page whose renderer died is reloaded at most this often: one that dies on load must not spin.
const RELOAD_GAP: Duration = Duration::from_secs(3);
/// A dead browser's processes get this long to exit before the profile is opened again.
const RESTART_AFTER_MS: u32 = 1500;
/// A page this long off screen gives its memory back ([`rest`]).
const REST_AFTER_MS: u32 = if cfg!(test) { 500 } else { 10_000 };
/// Old files go this long after the first saved page is up: never while the person waits for it.
const TIDY_AFTER_MS: u32 = 60_000;
/// The host window's one-shot timers ([`host_proc`]).
const RESTART_TIMER: usize = 1;
const BEHIND_TIMER: usize = 2;
const REST_TIMER: usize = 3;
const WAIT_TIMER: usize = 4;

/// The page methods answered here (never sent to a backend).
pub(super) const METHODS: &[&str] = &[
    "browser_pane_open",
    "browser_pane_close",
    "browser_pane_command",
    "browser_pane_hide_all",
    "browser_pane_list",
    "browser_pane_logins",
    "browser_pane_navigate",
    "browser_pane_set_bounds",
    "browser_pane_snapshot",
    "browser_pane_state",
    "browser_clear_browsing_data",
    "browser_runtime_info",
    "browser_site_security",
];

// --- URLs, scale and state, free of Win32 ------------------------------------------------

/// `http(s)://` and `about:` as typed, a bare `host.tld` as https, else "" (the toolbar
/// turns text into a search).
pub(super) fn normalize_url(url: &str) -> String {
    let u = url.trim();
    let low = u.to_ascii_lowercase();
    if u.is_empty() {
        return String::new();
    }
    if low.starts_with("http://") || low.starts_with("https://") || low.starts_with("about:") {
        return u.to_string();
    }
    if u.contains(' ') || !u.contains('.') {
        return String::new();
    }
    format!("https://{u}")
}

/// (scheme, host, port) of an absolute URL: host lowercased, IPv6 without brackets, the
/// scheme's port when none is written.
fn url_parts(url: &str) -> Option<(String, String, u16)> {
    let (scheme, rest) = url.trim().split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    let auth = rest.split(['/', '?', '#']).next().unwrap_or("");
    let auth = auth.rsplit_once('@').map_or(auth, |(_, h)| h);
    let (host, port) = match auth.strip_prefix('[') {
        Some(v6) => {
            let (h, tail) = v6.split_once(']')?;
            (h, tail.strip_prefix(':'))
        }
        None => match auth.rsplit_once(':') {
            Some((h, p)) => (h, Some(p)),
            None => (auth, None),
        },
    };
    let port = match port.filter(|p| !p.is_empty()) {
        Some(p) => p.parse().ok()?,
        None if scheme == "https" => 443,
        None => 80,
    };
    Some((scheme, host.to_ascii_lowercase(), port))
}

/// Sandbox apps' (own port, port to open from outside) pairs (S3.7). The app's backend link
/// fills it from the sandbox `status` rows (`ports` with their `open_ports`).
static OPEN_PORTS: std::sync::Mutex<Vec<(u16, u16)>> = std::sync::Mutex::new(Vec::new());

#[allow(dead_code)] // ponytail: the backend link calls it once it reads `open_ports` (hand-off)
pub(super) fn set_open_ports(pairs: Vec<(u16, u16)>) {
    *OPEN_PORTS.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = pairs;
}

fn open_port_url(url: &str) -> String {
    to_open_port(url, &OPEN_PORTS.lock().unwrap_or_else(std::sync::PoisonError::into_inner))
}

/// `http://localhost:<app port>/…` of a sandbox app, on its open port; any other URL as is.
pub(super) fn to_open_port(url: &str, pairs: &[(u16, u16)]) -> String {
    let Some((scheme, host, port)) = url_parts(url) else { return url.to_string() };
    let local = matches!(host.as_str(), "localhost" | "127.0.0.1");
    let Some(open) = pairs.iter().find(|(own, open)| *own == port && *open != port).map(|(_, open)| *open) else {
        return url.to_string();
    };
    if scheme != "http" || !local {
        return url.to_string();
    }
    let (head, rest) = url.trim().split_once("://").unwrap_or(("http", url));
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let auth = &rest[..end];
    let host_text = auth.rsplit_once(':').map_or(auth, |(h, _)| h);
    format!("{head}://{host_text}:{open}{}", &rest[end..])
}

/// An absurd CSS → pixel scale (bounds reported mid-resize) is taken as 1: a bad one would
/// shrink the pane every frame.
pub(super) fn sane_scale(sx: f64, sy: f64) -> (f64, f64) {
    if !(0.25..=4.0).contains(&sx) || !(0.25..=4.0).contains(&sy) || (sx - sy).abs() > 0.5 {
        return (1.0, 1.0);
    }
    (sx, sy)
}

/// The pane's pixel rect in its window: CSS px times client size over the page viewport
/// (the page fills the client area), at least 1 x 1.
pub(super) fn place(css: [f64; 4], viewport: [f64; 2], client: (i32, i32)) -> (i32, i32, i32, i32) {
    let [x, y, w, h] = css;
    let [vw, vh] = viewport;
    let (sx, sy) = if vw > 1.0 && vh > 1.0 {
        sane_scale(f64::from(client.0) / vw, f64::from(client.1) / vh)
    } else {
        (1.0, 1.0)
    };
    let r = |v: f64| v.round() as i32;
    (r(x * sx), r(y * sy), r(w * sx).max(1), r(h * sy).max(1))
}

/// Ducky's own UI over a pane (`holes`, CSS px on the app page) as rects inside the pane's
/// host window (`pane` = its pixel rect in the window): left, top, right, bottom, clipped to
/// the pane, empty ones dropped. The host is cut there, so the popup shows and the page
/// around it stays live.
pub(super) fn hole_rects(holes: &[[f64; 4]], pane: (i32, i32, i32, i32), viewport: [f64; 2], client: (i32, i32)) -> Vec<(i32, i32, i32, i32)> {
    let (px, py, pw, ph) = pane;
    holes
        .iter()
        .filter_map(|&hole| {
            let (x, y, w, h) = place(hole, viewport, client);
            let (l, t) = ((x - px).max(0), (y - py).max(0));
            let (r, b) = ((x + w - px).min(pw), (y + h - py).min(ph));
            (r > l && b > t).then_some((l, t, r, b))
        })
        .collect()
}

/// Holes as the page sends them: `[[x, y, w, h], ..]`, at most 16, junk skipped.
pub(super) fn arg_holes(args: &[Value], i: usize) -> Vec<[f64; 4]> {
    let Some(Value::Array(list)) = args.get(i) else { return Vec::new() };
    list.iter()
        .filter_map(|v| {
            let a = v.as_array()?;
            let n: Vec<f64> = a.iter().filter_map(Value::as_f64).filter(|f| f.is_finite()).collect();
            (n.len() == 4 && n[2] > 0.0 && n[3] > 0.0).then(|| [n[0], n[1], n[2], n[3]])
        })
        .take(16)
        .collect()
}

/// Do two panes' rects (CSS px in one page) share any room? A pane never placed has none.
pub(super) fn overlaps(a: [f64; 4], b: [f64; 4]) -> bool {
    let room = |r: [f64; 4]| r[2] > 0.0 && r[3] > 0.0;
    room(a) && room(b) && a[0] < b[0] + b[2] && b[0] < a[0] + a[2] && a[1] < b[1] + b[3] && b[1] < a[1] + a[3]
}

/// Where a pane draws for an agent while its tab is off screen: its last size on screen
/// (the window's when it never was), at the window's corner.
pub(super) fn behind_rect(last: (i32, i32), client: (i32, i32)) -> (i32, i32, i32, i32) {
    let (w, h) = if last.0 > 2 && last.1 > 2 { last } else { client };
    (0, 0, w.max(320), h.max(240))
}

/// What a failed WebView2 process means for its pane.
#[derive(Debug, PartialEq)]
pub(super) enum Failed {
    /// The GPU, utility and helper processes start again by themselves, and a busy page
    /// answers again: hiding or reloading for those threw the page away mid-use.
    Ignore,
    /// The page's renderer died: it is blank until it loads again.
    Reload,
    /// The browser process died: every pane's WebView2 is closed for good.
    Rebuild,
}

/// `COREWEBVIEW2_PROCESS_FAILED_KIND` (0: the browser exited, 1: the renderer exited), read
/// as `webview_recover.py` read it for the Python panes.
pub(super) fn failed_kind(kind: i32) -> Failed {
    match kind {
        0 => Failed::Rebuild,
        1 => Failed::Reload,
        _ => Failed::Ignore,
    }
}

/// A Browser tab's own panes: its id, or `<tab>::<page tab>` for the tabs inside it.
pub(super) fn owned(app_tab: &str, pane_id: &str) -> bool {
    pane_id == app_tab || pane_id.strip_prefix(app_tab).is_some_and(|rest| rest.starts_with("::"))
}

/// `CoreWebView2WebErrorStatus` names (.NET's, as the Python pane reported them).
fn web_error_name(status: COREWEBVIEW2_WEB_ERROR_STATUS) -> String {
    let name = match status.0 {
        1 => "CertificateCommonNameIsIncorrect",
        2 => "CertificateExpired",
        3 => "ClientCertificateContainsErrors",
        4 => "CertificateRevoked",
        5 => "CertificateIsInvalid",
        _ => return format!("WebErrorStatus{}", status.0),
    };
    name.to_string()
}

/// A page of the Browser itself, not of another plugin's web pane.
fn is_browsers(pane_id: &str) -> bool {
    pane_id.starts_with("plugin:browser:")
}

/// How a page keeps what it logs into.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Kept {
    /// InPrivate: nothing.
    private: bool,
    /// Locked with Windows Hello while Ducky is closed.
    lock: bool,
    /// Cookies without an end date too, which a site means to lose when the browser closes.
    session: bool,
}

/// `words`: the person's choice, as the window sends it with `browser_pane_open`. A private
/// window (`~private…`) and another plugin's web pane are InPrivate whatever it says.
fn kept(pane_id: &str, words: &str) -> Kept {
    let has = |word: &str| words.split_whitespace().any(|w| w == word);
    let window = pane_id.split("::").next().unwrap_or_default();
    let private_window = window.split_once('~').is_some_and(|(_, id)| id.starts_with("private"));
    // The duckies' own profile holds none of the person's logins: their setting is not about it.
    let private = has("private") && profiles::of(pane_id) != profiles::DUCKS;
    Kept { private: private || private_window || !is_browsers(pane_id), lock: has("lock"), session: !has("lasting") }
}

pub(super) fn arg_str(args: &[Value], i: usize) -> String {
    match args.get(i) {
        Some(Value::String(s)) => s.trim().to_string(),
        Some(Value::Null) | None => String::new(),
        Some(v) => v.to_string(),
    }
}

pub(super) fn arg_f64(args: &[Value], i: usize) -> f64 {
    match args.get(i) {
        Some(Value::String(s)) => s.trim().parse().unwrap_or(0.0),
        Some(v) => v.as_f64().filter(|f| f.is_finite()).unwrap_or(0.0),
        None => 0.0,
    }
}

/// Python's `bool(x)` with a default for a missing argument.
pub(super) fn arg_bool(args: &[Value], i: usize, default: bool) -> bool {
    match args.get(i) {
        None => default,
        Some(Value::Bool(b)) => *b,
        Some(Value::Null) => false,
        Some(Value::Number(n)) => n.as_f64() != Some(0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

fn not_open() -> Value {
    json!({"ok": false, "error": "pane not open"})
}

// --- the panes ---------------------------------------------------------------------------

struct Pane {
    id: String,
    /// The launcher window showing it ("main" or a pop-out's id).
    wid: String,
    /// Bumped per control, so a late callback of a closed control changes nothing.
    gen: u64,
    /// InPrivate: its logins are gone when the last such page closes.
    private: bool,
    /// Whose logins it uses ([`profiles`]): "" the main profile.
    profile: String,
    /// The id of the extension whose own page it is, and only that ([`extension_window`]); "" for a
    /// page of the web.
    extension: String,
    /// How big an extension's window wants to be, in CSS px.
    size: [f64; 2],
    host: HWND,
    controller: Option<ICoreWebView2Controller>,
    webview: Option<ICoreWebView2>,
    booting: bool,
    url: String,
    title: String,
    can_back: bool,
    can_forward: bool,
    loading: bool,
    ready: bool,
    failed: String,
    /// What the page waits for before it can start ("" when it doesn't).
    note: String,
    pending_url: String,
    /// The address it goes to now, or went to last.
    opening: String,
    /// The address of the page whose window it is ("" for a tab of the person's own), and for an
    /// extension's window the page the person was on.
    opened_by: String,
    cert_error: String,
    cert_error_status: String,
    /// CSS px in the page, and the page viewport when it was reported.
    css: [f64; 4],
    viewport: [f64; 2],
    visible: bool,
    hidden_why: String,
    /// Ducky's own UI over the page (CSS px on the app page): cut out of the host window.
    holes: Vec<[f64; 4]>,
    /// The host window has a region set (cleared once no hole is left).
    clipped: bool,
    /// Focus on the next show (a new pane, a tab back), never on a move or a cover lift.
    take_focus: bool,
    /// When its page was last reloaded after its renderer died.
    reloaded: Option<Instant>,
    /// An agent works in it while its tab is off screen: until then it draws under the app's
    /// own page, at its last size on screen.
    behind_until: Option<Instant>,
    /// Off screen for a while: the browser keeps little of it in memory ([`rest`]).
    resting: bool,
    last_size: (i32, i32),
    /// Ad and tracker requests blocked since its page started loading.
    blocked: u32,
    /// What the page was last refused while nobody saw it ("camera", "downloading x.exe").
    refused: String,
    /// A saved login is being typed into it ([`accounts`]): agents keep out until it is over.
    signing: bool,
    /// Its window closed: it waits, hidden, for the one its tab opens in next ([`moving`]).
    waits: bool,
    /// Its page is full screen and covers the window ([`fullscreen`]).
    full: Option<fullscreen::Before>,
}

impl Pane {
    /// A page that is starting: no control yet, nothing on it.
    fn new(id: &str, wid: &str, gen: u64, private: bool, host: HWND) -> Pane {
        Pane {
            id: id.to_string(),
            wid: wid.to_string(),
            gen,
            private,
            profile: if private { String::new() } else { profiles::of(id) },
            extension: String::new(),
            size: [0.0; 2],
            host,
            controller: None,
            webview: None,
            booting: true,
            url: String::new(),
            title: String::new(),
            can_back: false,
            can_forward: false,
            loading: false,
            ready: false,
            failed: String::new(),
            note: String::new(),
            pending_url: String::new(),
            opening: String::new(),
            opened_by: String::new(),
            cert_error: String::new(),
            cert_error_status: String::new(),
            css: [0.0; 4],
            viewport: [0.0; 2],
            visible: true,
            hidden_why: String::new(),
            holes: Vec::new(),
            clipped: false,
            take_focus: true,
            reloaded: None,
            behind_until: None,
            resting: false,
            last_size: (0, 0),
            blocked: 0,
            refused: String::new(),
            signing: false,
            waits: false,
            full: None,
        }
    }

    /// What is the pane's own; [`told`] adds the rest.
    fn state(&self) -> Value {
        json!({
            "type": "browser_pane_state",
            "pane_id": self.id,
            "wid": self.wid,
            "url": self.url,
            "title": self.title,
            "can_back": self.can_back,
            "can_forward": self.can_forward,
            "loading": self.loading,
            "ready": self.ready,
            "failed": self.failed,
            "note": self.note,
            "connection": connection_kind(&self.url, &self.cert_error),
            "cert_error": self.cert_error,
            "visible": self.visible && self.css[2] > 0.0,
            "hidden_why": if self.visible { "" } else { self.hidden_why.as_str() },
            "blocked": self.blocked,
            "private": self.private,
            "refused": self.refused,
            "extension": self.extension,
            "size": self.size,
        })
    }

    fn shown(&self) -> bool {
        // Without a control the pane is only its dark window, which would cover what the page
        // says in its place: that it waits, that the logins are locked (with the button to open
        // them), or why it could not start.
        self.controller.is_some() && self.visible && self.css[2] > 2.0 && self.css[3] > 2.0
    }

    /// Off screen, and drawing for an agent.
    fn behind(&self) -> bool {
        !self.shown() && self.behind_until.is_some_and(|t| t > Instant::now())
    }
}

#[derive(Default)]
struct Panes {
    list: Vec<Pane>,
    /// Closed pages that wait, off the screen, for [`session`] to note their cookies, by a number.
    leaving: Vec<(u64, Going)>,
    /// One environment for every pane: one browser process, one profile folder. Saved and
    /// InPrivate pages share it, their cookies and storage stay apart.
    env: Option<ICoreWebView2Environment>,
    env_starting: bool,
    /// Whose profile folder it is: the signed-in Ducky account's id ([`account_is`]).
    account: Option<String>,
    /// Panes waiting for the environment.
    waiting: Vec<String>,
    next_gen: u64,
    /// The person wants the saved logins locked with Windows Hello while Ducky is closed.
    lock: bool,
    /// Cookies without an end date are kept too ([`session`]).
    keep_session: bool,
    /// Where agents may read and use a page: the person's answers in a chat ([`sites_are`]).
    sites: Sites,
    /// [`disk::tidy`] had its turn in this run.
    tidied: bool,
}

#[derive(Default)]
struct Sites {
    /// Every site, until then (unix seconds).
    all_until: f64,
    hosts: Vec<String>,
}

impl Panes {
    fn get(&mut self, id: &str) -> Option<&mut Pane> {
        self.list.iter_mut().find(|p| p.id == id)
    }

    fn live(&mut self, id: &str, gen: u64) -> Option<&mut Pane> {
        self.list.iter_mut().find(|p| p.id == id && p.gen == gen)
    }

    /// These leave the list.
    fn take(&mut self, which: impl Fn(&Pane) -> bool) -> Vec<Pane> {
        let (gone, stay) = std::mem::take(&mut self.list).into_iter().partition(which);
        self.list = stay;
        gone
    }

    /// A pane's control is dead or must close: its late events change nothing any more, and
    /// [`start`] opens the page it showed with a new one.
    fn forget_control(&mut self, id: &str) -> Option<(HWND, Option<ICoreWebView2Controller>)> {
        self.next_gen += 1;
        let gen = self.next_gen;
        let x = self.get(id)?;
        x.gen = gen;
        x.webview = None;
        x.ready = false;
        x.booting = false;
        x.loading = false;
        x.resting = false;
        if x.pending_url.is_empty() {
            x.pending_url = x.url.clone();
        }
        Some((x.host, x.controller.take()))
    }
}

thread_local! {
    static PANES: RefCell<Panes> = RefCell::default();
    /// What [`later`] still has to run.
    static LATER: RefCell<Vec<Box<dyn FnOnce()>>> = const { RefCell::new(Vec::new()) };
}

/// Run `f` on the panes. Never call WebView2 or Win32 inside it (their events re-enter):
/// take what is needed out first.
fn with<R>(f: impl FnOnce(&mut Panes) -> R) -> R {
    PANES.with(|p| f(&mut p.borrow_mut()))
}

/// Run `job` from the message loop, once the WebView2 call under way is over. A page closed inside
/// a reply of its own is gone while WebView2 still uses it: that crashed Ducky's window.
fn later(job: impl FnOnce() + 'static) {
    LATER.with(|l| l.borrow_mut().push(Box::new(job)));
    super::capture::on_ui_from(super::wake_hwnd(), || LATER.take().into_iter().for_each(|job| job()));
}

/// Is `name` a browser pane method? Then answer it (now, or once WebView2 has) and say so.
pub(super) fn call(id: &str, name: &str, args: &[Value]) -> bool {
    if !METHODS.contains(&name) {
        return false;
    }
    let asker = asking_window(id);
    let now = match name {
        "browser_pane_set_bounds" | "browser_pane_close" if is_elsewhere(asker, &arg_str(args, 0)) => {
            json!({"ok": true, "ignored": "other window"})
        }
        "browser_pane_open" => open(&arg_str(args, 0), &arg_str(args, 1), &arg_str(args, 2), &arg_str(args, 3)),
        "browser_pane_set_bounds" => set_bounds(
            &arg_str(args, 0),
            [arg_f64(args, 1), arg_f64(args, 2), arg_f64(args, 3), arg_f64(args, 4)],
            [arg_f64(args, 5), arg_f64(args, 6)],
            arg_bool(args, 7, true),
            &arg_str(args, 8),
            arg_holes(args, 9),
        ),
        "browser_pane_navigate" => navigate(&arg_str(args, 0), &arg_str(args, 1)),
        "browser_pane_command" => match command(id, &arg_str(args, 0), &arg_str(args, 1), args.get(2)) {
            Some(v) => v,
            None => return true,
        },
        "browser_pane_state" => state_of(&arg_str(args, 0)),
        "browser_pane_close" => close(&arg_str(args, 0)),
        "browser_pane_list" => {
            let listed = |x: &&Pane| !downloads::is_unseen(&x.id) && !reader::is_reader(&x.id);
            let open = with(|p| p.list.iter().filter(listed).map(Pane::state).collect::<Vec<_>>());
            let panes: Vec<Value> = open.into_iter().map(told).collect();
            json!({"ok": true, "pane_count": panes.len(), "panes": panes})
        }
        "browser_pane_hide_all" => hide_all(asker),
        "browser_pane_logins" => {
            let (action, arg) = (arg_str(args, 0), arg_str(args, 1));
            let now = if action.starts_with("account") {
                accounts::call(id, &action, &arg)
            } else if action.starts_with("profile") {
                profiles::call(id, &action, &arg)
            } else if action.starts_with("extension") {
                extensions::call(id, &action, &arg)
            } else if action == "google" {
                google::call(id, &action, &arg)
            } else {
                lock::logins(id, &action)
            };
            match now {
                Some(v) => v,
                None => return true,
            }
        }
        "browser_runtime_info" => runtime_info(),
        "browser_pane_snapshot" => match snapshot(id, &arg_str(args, 0)) {
            Some(v) => v,
            None => return true,
        },
        "browser_clear_browsing_data" => {
            let kind = arg_str(args, 0).to_ascii_lowercase();
            let cleared = match profiles::from_arg(&arg_str(args, 1)) {
                Some(profile) => clear_browsing_data(id, if kind.is_empty() { "all" } else { &kind }, &profile),
                None => Some(json!({"ok": false, "error": "no such profile"})),
            };
            match cleared {
                Some(v) => v,
                None => return true,
            }
        }
        _ => match site_security(id, &arg_str(args, 0)) {
            Some(v) => v,
            None => return true,
        },
    };
    super::answer(id, Ok(now));
    true
}

/// The launcher window whose page makes this call. Agents' calls come through the main one's.
fn asking_window(call_id: &str) -> &str {
    norm_wid(shim::untag_id(call_id).0.unwrap_or_default())
}

/// Only the window that shows a page places, hides or closes it: a late word of the one its tab
/// left hid or closed it in its new place. `shown_in`: the windows of the pages the word is about.
fn others_only(asker: &str, shown_in: &[String]) -> bool {
    !shown_in.is_empty() && shown_in.iter().all(|wid| wid != asker)
}

/// `pid` and its page tabs are another window's. A page that died with its window is nobody's.
fn is_elsewhere(asker: &str, pid: &str) -> bool {
    let pages: Vec<(String, HWND)> =
        with(|p| p.list.iter().filter(|x| !pid.is_empty() && owned(pid, &x.id)).map(|x| (x.wid.clone(), x.host)).collect());
    let shown_in: Vec<String> = pages.into_iter().filter(|(_, host)| unsafe { IsWindow(Some(*host)) }.as_bool()).map(|(wid, _)| wid).collect();
    others_only(asker, &shown_in)
}

/// A pane's state with what isn't its own: the lock, the blocker and whether agents may use the
/// page (`person_only`: no answer of the person's changes that, it is an account or payment
/// page). Never inside [`with`]: those ask the panes themselves.
fn told(mut state: Value) -> Value {
    let private = state["private"] == json!(true);
    let url = state["url"].as_str().unwrap_or_default().to_string();
    let (locked, why) = if private || lock::may_start() { ("", String::new()) } else { lock::state() };
    state["locked"] = json!(locked);
    state["locked_why"] = json!(why);
    state["shield"] = json!(shield::mode(private, &url));
    state["agents"] = json!(guard::agents_may(&url));
    state["person_only"] = json!(browser_sites::never(&url));
    state
}

fn state_of(id: &str) -> Value {
    let Some(state) = with(|p| p.get(id).map(|x| x.state())) else { return not_open() };
    let mut state = told(state);
    state["ok"] = json!(true);
    state
}

fn norm_wid(wid: &str) -> &str {
    if wid.is_empty() {
        "main"
    } else {
        wid
    }
}

/// The launcher window `wid` and its page, once loaded.
fn window_of(wid: &str) -> Option<(HWND, Option<ICoreWebView2>)> {
    // A test's windows are ones nobody sees.
    #[cfg(test)]
    if let Some(window) = moving_live::window(wid) {
        return Some((window, None));
    }
    super::window_of(wid)
}

/// The window `wid` came to the front (`windows.rs`): the page on screen in it gets the keyboard.
/// False: it shows none. One that gets its place later takes the keyboard then ([`moving`]).
pub(super) fn takes_keyboard(wid: &str) -> bool {
    let shown = with(|p| {
        let x = p.list.iter_mut().find(|x| x.wid == norm_wid(wid) && x.shown())?;
        x.take_focus = true;
        Some(x.id.clone())
    });
    shown.map(|id| apply(&id)).is_some()
}

/// The window `wid` is about to be destroyed (`windows.rs`), and with it every child window it has.
pub(super) fn window_closing(wid: &str) {
    moving::window_closing(norm_wid(wid));
}

/// Send the pane's state to the page of the window it is in.
fn push_state(id: &str) {
    if reader::is_reader(id) {
        return;
    }
    if let Some((wid, state)) = with(|p| p.get(id).map(|x| (x.wid.clone(), x.state()))) {
        push(&wid, &told(state));
    }
}

fn push(wid: &str, event: &Value) {
    let Some((_, Some(page))) = window_of(wid) else { return };
    let js = format!("window.__uefnPanelPush && window.__uefnPanelPush({event})");
    let done = ExecuteScriptCompletedHandler::create(Box::new(|_, _| Ok(())));
    unsafe {
        let _ = page.ExecuteScript(&HSTRING::from(js), &done);
    }
}

/// Every window of Ducky's hears that something changed, and never what: any plugin's script in a
/// window hears this.
fn tell_windows(event: &str) {
    let event = json!({"type": event});
    push("main", &event);
    for (wid, open) in super::wins::popouts() {
        if open {
            push(&wid, &event);
        }
    }
}

/// `logins`: how the person keeps them ([`kept`]). An open page stays the kind it started as.
fn open(pid: &str, url: &str, wid: &str, logins: &str) -> Value {
    if pid.is_empty() {
        return json!({"ok": false, "error": "pane_id required"});
    }
    let kept = kept(pid, logins);
    let private = kept.private;
    if !private && profiles::of(pid) != profiles::DUCKS {
        with(|p| p.keep_session = kept.session);
        lock::chosen_is(kept.lock);
    }
    let wid = norm_wid(wid).to_string();
    let arrived = moving::arrives(pid, &wid);
    if url.starts_with(extension_window::SCHEME) {
        let same = |x: &mut Pane| !x.extension.is_empty() && x.controller.is_some();
        if arrived && !extension_window::is_popup(pid) && with(|p| p.get(pid).is_some_and(same)) {
            return state_of(pid);
        }
        return open_extension(pid, url, &wid, private);
    }
    let mut target = open_port_url(&normalize_url(url));
    if !target.is_empty() && is_app_ui_url(&target, super::ui_port()) {
        return json!({"ok": false, "error": SELF_EMBED});
    }
    if arrived && with(|p| p.get(pid).is_some_and(|x| !x.url.is_empty() || !x.pending_url.is_empty())) {
        target.clear(); // the page is there as the person left it: never loaded again
    }
    let Some((parent, _)) = window_of(&wid) else {
        return json!({"ok": false, "error": "no host window"});
    };
    // Its host window went with the launcher window it was in: a new control.
    let stale = with(|p| p.get(pid).map(|x| x.wid != wid || !unsafe { IsWindow(Some(x.host)) }.as_bool()));
    if stale == Some(true) {
        if let Some(pane) = with(|p| p.list.iter().position(|x| x.id == pid).map(|i| p.list.remove(i))) {
            // The new control opens on the page the old one showed (the tab asks with no url).
            if target.is_empty() {
                target = if pane.url.is_empty() { pane.pending_url.clone() } else { pane.url.clone() };
            }
            destroy(pane);
        }
    }
    let exists = with(|p| p.get(pid).is_some());
    if !exists {
        // The first page of the main profile takes the control that was started before the click.
        let ready = if private || !profiles::of(pid).is_empty() { None } else { warm::take(parent) };
        let Some(host) = ready.as_ref().map(|(host, _)| *host).or_else(|| make_host(parent)) else {
            return json!({"ok": false, "error": "no host window"});
        };
        let gen = new_pane(pid, &wid, private, host);
        with(|p| p.get(pid).map(|x| x.pending_url = target));
        match ready {
            Some((_, control)) => on_controller(pid, gen, Some(control)),
            None => start(pid),
        }
        return state_of(pid);
    }
    // Never started (or its start failed): start it again.
    let restart = with(|p| {
        let x = p.get(pid)?;
        if x.controller.is_some() || x.booting || x.ready {
            return Some(false);
        }
        x.private = private;
        x.failed.clear();
        if !target.is_empty() {
            x.pending_url = target.clone();
        } else if x.pending_url.is_empty() {
            x.pending_url = x.url.clone();
        }
        Some(true)
    });
    if restart == Some(true) {
        start(pid);
    } else {
        // Empty url = the tab came back (reconnect only); a url = go there.
        let here = with(|p| p.get(pid).map(|x| x.url.clone())).unwrap_or_default();
        if !target.is_empty() && target != here {
            navigate(pid, &target);
        } else {
            push_state(pid);
        }
    }
    state_of(pid)
}

/// A page of an extension the person added: always in a new control, the one before may be another
/// extension's. Never in a private window, which has no extensions, nor for another plugin.
fn open_extension(pid: &str, url: &str, wid: &str, private: bool) -> Value {
    let found = if private || !is_browsers(pid) {
        Err("Extensions don't run in private windows.".to_string())
    } else {
        extension_window::address(url, &profiles::of(pid))
    };
    let page = match found {
        Ok(page) => page,
        Err(why) => return json!({"ok": false, "error": why}),
    };
    let Some((parent, _)) = window_of(wid) else {
        return json!({"ok": false, "error": "no host window"});
    };
    close(pid);
    let Some(host) = make_host(parent) else {
        return json!({"ok": false, "error": "no host window"});
    };
    let window = popup::window_part(pid);
    let site = with(|p| {
        let on = p.list.iter().find(|x| x.shown() && x.extension.is_empty() && popup::window_part(&x.id) == window);
        on.map(|x| x.url.clone()).unwrap_or_default()
    });
    let gen = new_pane(pid, wid, false, host);
    with(|p| {
        if let Some(x) = p.live(pid, gen) {
            (x.extension, x.pending_url, x.opened_by) = (page.extension, page.url, site);
        }
    });
    start(pid);
    state_of(pid)
}

/// Put a page on the list, starting; the control it gets carries the answered number.
fn new_pane(id: &str, wid: &str, private: bool, host: HWND) -> u64 {
    with(|p| {
        p.next_gen += 1;
        p.list.push(Pane::new(id, wid, p.next_gen, private, host));
        p.next_gen
    })
}

/// `why`: what hides the page, or [`KEYBOARD_STAYS`] for one that is shown.
fn set_bounds(pid: &str, css: [f64; 4], viewport: [f64; 2], show: bool, why: &str, holes: Vec<[f64; 4]>) -> Value {
    let found = with(|p| {
        let x = p.get(pid)?;
        x.holes = holes;
        let lifted = x.hidden_why.starts_with("covered_by") || x.hidden_why.starts_with("ui_cover");
        x.take_focus = !(show && why == KEYBOARD_STAYS) && (x.take_focus || (show && !x.visible && !lifted));
        x.hidden_why = if show { String::new() } else if why.is_empty() { "hidden".into() } else { why.to_string() };
        x.css = css;
        x.viewport = viewport;
        x.visible = show;
        Some(())
    });
    if found.is_none() {
        return not_open();
    }
    // A pane already in its place would sit on top of it. An extension's window lies over its page,
    // which has a hole there.
    if show && !extension_window::is_popup(pid) {
        hide_others(pid);
    }
    apply(pid);
    json!({"ok": true})
}

/// Hide the panes in `keep`'s place (its window, its room). Panes apart from it stay: two
/// Browser tabs side by side, a page in a pop-out window. Until Dec 10 2026 every other pane
/// in every window was hidden, and came back only with its page's once-a-minute re-pin.
fn hide_others(keep: &str) {
    let others: Vec<String> = with(|p| {
        let Some((wid, css)) = p.get(keep).map(|x| (x.wid.clone(), x.css)) else {
            return Vec::new();
        };
        p.list
            .iter_mut()
            .filter(|x| x.id != keep && x.visible && x.wid == wid && overlaps(x.css, css) && !extension_window::is_popup(&x.id))
            .map(|x| {
                x.visible = false;
                x.hidden_why = format!("another pane shown ({keep})");
                x.css = [0.0; 4];
                x.id.clone()
            })
            .collect()
    });
    for id in others {
        apply(&id);
    }
}

/// Every page `asker` shows. Another window's stay: the main one minimised, a video in a focus
/// window goes on.
fn hide_all(asker: &str) -> Value {
    let ids: Vec<String> = with(|p| {
        p.list
            .iter_mut()
            .filter(|x| x.wid == asker)
            .map(|x| {
                x.visible = false;
                x.hidden_why = "hidden".into();
                x.css = [0.0; 4];
                x.id.clone()
            })
            .collect()
    });
    for id in &ids {
        apply(id);
    }
    json!({"ok": true, "hidden": ids.len()})
}

/// A launcher window moved on screen (`window::win::set_move_hook`): tell its panes'
/// WebView2s. Each sits at 0,0 in a child window of its own and never sees the move; untold,
/// a page's dropdowns, right-click menus and tooltips open where the window used to be.
pub(super) fn parent_moved(parent: HWND) {
    let panes: Vec<(HWND, ICoreWebView2Controller)> =
        with(|p| p.list.iter().filter_map(|x| Some((x.host, x.controller.clone()?))).collect());
    for (host, ctrl) in panes {
        unsafe {
            if GetParent(host).ok() == Some(parent) {
                let _ = ctrl.NotifyParentWindowPositionChanged();
            }
        }
    }
}

fn navigate(pid: &str, url: &str) -> Value {
    let target = open_port_url(&normalize_url(url));
    let exists = with(|p| p.get(pid).is_some());
    if !exists {
        return not_open();
    }
    if target.is_empty() {
        return json!({"ok": false, "error": format!("not a navigable url: '{url}'")});
    }
    if with(|p| p.get(pid).is_some_and(|x| !x.extension.is_empty())) {
        return json!({"ok": false, "error": "This tab shows an extension's page. Open the address in another tab."});
    }
    if is_app_ui_url(&target, super::ui_port()) {
        with(|p| p.get(pid).map(|x| x.failed = SELF_EMBED.into()));
        push_state(pid);
        return json!({"ok": false, "error": SELF_EMBED});
    }
    let go = with(|p| {
        let x = p.get(pid)?;
        if !x.ready {
            x.pending_url = target.clone();
            return None;
        }
        // Navigating means the tab wants its pane on screen (after a cover or a scrub).
        x.visible = true;
        Some((x.webview.clone(), x.css[2] > 2.0 && x.css[3] > 2.0))
    });
    let Some((webview, pin)) = go else {
        return json!({"ok": true, "queued": true});
    };
    if pin {
        apply(pid);
    }
    if let Some(wv) = webview {
        unsafe {
            let _ = wv.Navigate(&HSTRING::from(target));
        }
    }
    json!({"ok": true})
}

/// `back` / `forward` / `reload` / `stop`, what the Browser's own page asks (`can_adopt`,
/// `can_sleep`, `download`, `shield`, `warm`), and for Ducky's own backend, through the page, `accounts`,
/// `sign_in` (with a login the person saved, by its id), `read` and its kin ([`reader`]), `devtools` and `behind` (a plugin panel's `browser.command` carries no third argument, so it reaches neither
/// a DevTools method nor a time). None: answered later.
fn command(call_id: &str, pid: &str, cmd: &str, arg: Option<&Value>) -> Option<Value> {
    let action = cmd.trim().to_ascii_lowercase();
    if action == "behind" {
        return Some(draw_behind(pid, arg.and_then(Value::as_f64).unwrap_or(60.0)));
    }
    match action.as_str() {
        "can_adopt" => return Some(popup::can_adopt(pid)),
        "can_sleep" => return sleep::can_sleep(call_id, pid),
        "download" => return downloads::command(call_id, pid, arg),
        "shield" => return shield::set_off(call_id, shield_hosts(arg)),
        "warm" => return Some(warm::warm()),
        "accounts" => return Some(accounts::list()),
        "sign_in" => return accounts::sign_in(call_id, pid, arg.and_then(Value::as_str).unwrap_or_default()),
        "read_ready" | "read" | "show_check" => return reader::command(call_id, &action, arg),
        _ => {}
    }
    let Some(wv) = with(|p| p.get(pid).filter(|x| x.ready).and_then(|x| x.webview.clone())) else {
        return Some(not_open());
    };
    if action == "devtools" {
        return accounts::held(pid).or_else(|| devtools(call_id, &wv, arg));
    }
    unsafe {
        let mut can = BOOL::default();
        let _ = match action.as_str() {
            "back" => wv.CanGoBack(&mut can).and_then(|_| if can.as_bool() { wv.GoBack() } else { Ok(()) }),
            "forward" => wv.CanGoForward(&mut can).and_then(|_| if can.as_bool() { wv.GoForward() } else { Ok(()) }),
            "reload" => wv.Reload(),
            "stop" => wv.Stop(),
            _ => return Some(json!({"ok": false, "error": format!("unknown command: '{cmd}'")})),
        };
    }
    Some(json!({"ok": true}))
}

/// Keep a pane drawing for `seconds` while its tab is off screen, for an agent that reads,
/// clicks or pictures it: under the app's own page, so nothing moves for the person. A hidden
/// WebView2 stops drawing (scripts wait on a frame, video pauses, pictures come back blank).
/// A pane on screen stays as it is; calls extend the time.
fn draw_behind(pid: &str, seconds: f64) -> Value {
    let wait = Duration::from_secs_f64(if seconds.is_finite() { seconds.clamp(1.0, 600.0) } else { 60.0 });
    let found = with(|p| {
        let x = p.get(pid)?;
        let asked = Instant::now() + wait;
        let until = x.behind_until.map_or(asked, |t| t.max(asked));
        x.behind_until = Some(until);
        Some((x.host, x.shown(), until))
    });
    let Some((host, on_screen, until)) = found else {
        return not_open();
    };
    apply(pid);
    // Hidden again once the time is up (a later call starts the timer anew).
    let left = until.saturating_duration_since(Instant::now());
    unsafe {
        SetTimer(Some(host), BEHIND_TIMER, left.as_millis() as u32 + 500, None);
    }
    json!({"ok": true, "on_screen": on_screen})
}

fn close(pid: &str) -> Value {
    let full: Vec<String> =
        with(|p| p.list.iter().filter(|x| x.full.is_some() && !pid.is_empty() && owned(pid, &x.id)).map(|x| x.id.clone()).collect());
    full.iter().for_each(|id| fullscreen::leave(id));
    let gone = with(|p| p.take(|x| !pid.is_empty() && owned(pid, &x.id)));
    let closed = !gone.is_empty();
    let gone = if downloads::is_unseen(pid) { gone } else { downloads::keep(gone) };
    leave_profile(gone);
    downloads::settle();
    json!({"ok": true, "closed": closed})
}

/// These pages close, the last one of a profile after its cookies are noted.
fn leave_profile(gone: Vec<Pane>) {
    // The last saved page of a profile: its browser ends with it, or lets go of the profile, and
    // forgets the cookies without an end date. They are noted first; the page is off the screen at
    // once. (A window's pages all are of one profile.)
    let profile = gone.iter().find(|x| !x.private).map(|x| x.profile.clone());
    let others = with(|p| p.list.iter().any(|x| x.ready && !x.private && Some(&x.profile) == profile.as_ref()));
    let last = gone.iter().find(|x| x.ready && !x.private && !others).and_then(|x| x.webview.clone());
    let going = Going(gone);
    let Some(profile) = profile.filter(|_| !others) else { return };
    if let Some(page) = last {
        for pane in &going.0 {
            let _ = unsafe { ShowWindow(pane.host, SW_HIDE) };
        }
        let turn = with(|p| {
            p.next_gen += 1;
            p.leaving.push((p.next_gen, going));
            p.next_gen
        });
        let whose = profile.clone();
        session::note_through(&page, &whose, move || {
            // Taken out first: closing it runs WebView2, never inside `with`.
            let gone = with(|p| p.leaving.iter().position(|(n, _)| *n == turn).map(|i| p.leaving.remove(i)));
            drop(gone);
            session::closed(&profile);
        });
    } else {
        session::closed(&profile);
    }
}

/// Pages that are off the list. Their controls close with this.
struct Going(Vec<Pane>);

impl Drop for Going {
    fn drop(&mut self) {
        self.0.drain(..).for_each(destroy);
    }
}

/// The main window closes and takes its pages with it: what they keep without an end date is
/// noted while they still answer, 1 s at most. When [`close_all`] comes they are gone.
pub(super) fn window_closes() {
    let noted = Rc::new(Cell::new(false));
    let done = Rc::clone(&noted);
    session::note_then(move || done.set(true));
    wait_for(Duration::from_secs(1), || (noted.get() && with(|p| p.leaving.is_empty())).then_some(()));
}

/// Ducky ends: every page closes now, so the browser writes its last files. The answer waits
/// for that, 3 s at most (the next Ducky may open the profile at once, after an update), and
/// locks the logins when the person wants that.
pub(super) fn close_all() -> impl FnOnce() {
    window_closes();
    warm::drop_it();
    let profile = profile_dir();
    let gone = with(std::mem::take);
    let open = !gone.list.is_empty() || !gone.leaving.is_empty();
    drop(gone.leaving);
    drop(Going(gone.list));
    drop(gone.env);
    move || {
        if let Some(profile) = profile.filter(|_| open) {
            wait_free(&profile, Duration::from_secs(3));
        }
        // Also when the last page was closed long ago: its logins are open until now.
        lock::end(gone.lock);
    }
}

/// Windows shuts down: does Ducky need a moment to lock the logins?
pub(super) fn wants_time() -> bool {
    lock::wants_time()
}

/// Every page lets go of its browser and stays, without a control: its dark window goes, and the
/// page's own words show. Their ids, and which are private.
fn let_go() -> Vec<(String, bool)> {
    warm::drop_it();
    drop(with(|p| std::mem::take(&mut p.leaving)));
    drop(Going(with(|p| p.take(|x| downloads::is_unseen(&x.id)))));
    let (pages, controls) = with(|p| {
        p.env = None;
        let pages: Vec<(String, bool)> = p.list.iter().map(|x| (x.id.clone(), x.private)).collect();
        let controls: Vec<_> = pages.iter().filter_map(|(id, _)| p.forget_control(id)?.1).collect();
        (pages, controls)
    });
    for control in controls {
        let _ = unsafe { control.Close() };
    }
    pages.iter().for_each(|(id, _)| apply(id));
    downloads::settle();
    pages
}

/// Run this thread's window messages, which WebView2 answers through, until `done` has a value.
fn wait_for<T>(limit: Duration, mut done: impl FnMut() -> Option<T>) -> Option<T> {
    let end = Instant::now() + limit;
    loop {
        let mut msg = MSG::default();
        while unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool() {
            unsafe { DispatchMessageW(&msg) };
        }
        if let Some(v) = done() {
            return Some(v);
        }
        if Instant::now() > end {
            return None;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Where agents may use a page: the backend's `browser_sites` event, at its start and at each
/// change. The plugin's own settings don't count: any plugin can write those.
pub(super) fn sites_are(data: &Value) {
    let hosts = data["hosts"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_ascii_lowercase).collect();
    let ids: Vec<String> = with(|p| {
        p.sites = Sites { all_until: data["all_until"].as_f64().unwrap_or(0.0), hosts };
        p.list.iter().map(|x| x.id.clone()).collect()
    });
    ids.iter().for_each(|id| push_state(id));
}

/// Who is signed in to Ducky: the backend's `account` event, at its start and at each change.
/// The profile is that account's own folder, so on a change every control closes. The old
/// account's Browser pages go with it; pages opened while nobody was signed in, and other
/// plugins' pages, open again in the new folder.
pub(super) fn account_is(id: &str) {
    let hex = id.strip_prefix("a_").is_some_and(|h| h.len() == 16 && h.bytes().all(|b| b.is_ascii_hexdigit()));
    if !hex && id != LOCAL {
        return; // it names a folder
    }
    let was = with(|p| p.account.clone());
    if was.is_none() {
        // Pages that waited to learn whose folder it is.
        let waiting = with(|p| {
            p.account = Some(id.to_string());
            std::mem::take(&mut p.waiting)
        });
        waiting.iter().for_each(|page| start(page));
    } else if was.as_deref() != Some(id) {
        let id = id.to_string();
        session::note_then(move || switch(&id));
    }
}

fn switch(id: &str) {
    let Some(was) = with(|p| p.account.replace(id.to_string())).filter(|was| was != id) else { return };
    drop(Going(with(|p| p.take(|x| was != LOCAL && is_browsers(&x.id)))));
    let stay = let_go();
    lock::account_changed();
    for (id, _) in &stay {
        push_state(id);
        start(id);
    }
}

fn destroy(pane: Pane) {
    fullscreen::closes(&pane);
    unsafe {
        if let Some(c) = pane.controller {
            let _ = c.Close();
        }
        let _ = DestroyWindow(pane.host);
    }
}

// --- Win32: the host window and pinning ---------------------------------------------------

unsafe extern "system" fn host_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if msg == WM_TIMER {
        // One shot: a pane whose browser died starts again, a page off screen rests, no window
        // came for a page that waits, or an agent's time is up.
        let _ = KillTimer(Some(hwnd), wparam.0);
        if let Some(id) = with(|p| p.list.iter().find(|x| x.host == hwnd).map(|x| x.id.clone())) {
            match wparam.0 {
                RESTART_TIMER if with(|p| p.get(&id).is_some_and(|x| x.controller.is_none() && !x.booting)) => start(&id),
                RESTART_TIMER => {}
                REST_TIMER => rest(&id),
                WAIT_TIMER => moving::waited(&id),
                reader::READ_TIMER => reader::tick(&id),
                _ => apply(&id),
            }
        }
        return LRESULT(0);
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

/// A hidden child of `parent` for one pane's WebView2: dark until the page paints, kept
/// above its siblings (the app's own WebView2) while shown.
fn make_host(parent: HWND) -> Option<HWND> {
    // A window the person closes lets its pages go first.
    window::win::set_close_hook(moving::closes);
    unsafe {
        let instance: HINSTANCE = GetModuleHandleW(None).ok()?.into();
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(host_proc),
            hInstance: instance,
            hbrBackground: HBRUSH(CreateSolidBrush(COLORREF(0x0010_1010)).0),
            lpszClassName: HOST_CLASS,
            ..Default::default()
        };
        // A second registration fails harmlessly: the class is there.
        RegisterClassExW(&wc);
        CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            HOST_CLASS,
            PCWSTR::null(),
            WS_CHILD | WS_CLIPSIBLINGS | WS_CLIPCHILDREN,
            0,
            0,
            1,
            1,
            Some(parent),
            None,
            Some(instance),
            None,
        )
        .ok()
    }
}

/// A page off screen gives its memory back: its caches go, the page stays as it is and shows at
/// once again. Measured with five sites: 2.7 GB down to 0.7 GB. Not one that plays sound.
fn rest(id: &str) {
    let page = with(|p| {
        let x = p.get(id).filter(|x| !x.shown() && !x.behind())?;
        Some((x.host, x.webview.clone()?))
    });
    let Some((host, webview)) = page else { return };
    if webview.cast::<ICoreWebView2_8>().is_ok_and(|w| read_bool(|b| unsafe { w.IsDocumentPlayingAudio(b) })) {
        unsafe { SetTimer(Some(host), REST_TIMER, REST_AFTER_MS, None) };
        return;
    }
    memory_target(&webview, COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW);
    with(|p| p.get(id).map(|x| x.resting = true));
}

fn memory_target(webview: &ICoreWebView2, level: COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL) {
    if let Ok(w19) = webview.cast::<ICoreWebView2_19>() {
        let _ = unsafe { w19.SetMemoryUsageTargetLevel(level) };
    }
}

/// Pin the pane to its CSS rect, draw it under the app's page for an agent, or hide it. A page in
/// full screen covers the window, whatever place it was told; off the screen it leaves that first.
fn apply(id: &str) {
    if with(|p| p.get(id).is_some_and(|x| x.full.is_some() && !x.shown())) {
        return fullscreen::leave(id); // and it comes back here
    }
    let Some((host, ctrl, css, viewport, shown, behind, last, focus, holes, clipped, full, over)) = with(|p| {
        let wid = p.get(id)?.wid.clone();
        // A page beside one in full screen stays under it.
        let over = p.list.iter().find(|x| x.id != id && x.wid == wid && x.full.is_some()).map(|x| x.host);
        let x = p.get(id)?;
        let full = x.full.is_some();
        let (shown, behind) = (x.shown(), x.behind());
        let focus = shown && x.take_focus && x.controller.is_some();
        if focus {
            x.take_focus = false;
        }
        let holes = if shown && !full { x.holes.clone() } else { Vec::new() };
        Some((x.host, x.controller.clone(), x.css, x.viewport, shown, behind, x.last_size, focus, holes, x.clipped, full, over))
    }) else {
        return;
    };
    unsafe {
        if !shown && !behind {
            let _ = ShowWindow(host, SW_HIDE);
            if let Some(c) = &ctrl {
                let _ = c.SetIsVisible(false);
            }
            SetTimer(Some(host), REST_TIMER, REST_AFTER_MS, None);
            return;
        }
        let rested = with(|p| p.get(id).and_then(|x| x.webview.clone().filter(|_| std::mem::take(&mut x.resting))));
        if let Some(webview) = rested {
            memory_target(&webview, COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_NORMAL);
        }
        let mut rc = RECT::default();
        if let Ok(parent) = GetParent(host) {
            let _ = GetClientRect(parent, &mut rc);
        }
        let client = (rc.right - rc.left, rc.bottom - rc.top);
        let (x, y, w, h) = if full {
            (0, 0, client.0.max(1), client.1.max(1))
        } else if shown {
            place(css, viewport, client)
        } else {
            behind_rect(last, client)
        };
        // On screen: above the app's own WebView2. For an agent: under it, drawing unseen.
        let z = if shown { over.unwrap_or(HWND_TOP) } else { HWND_BOTTOM };
        let _ = SetWindowPos(host, Some(z), x, y, w, h, SWP_NOACTIVATE | SWP_SHOWWINDOW);
        // Ducky's own popups over the page (a menu, the tour card, the address bar's list):
        // the page is cut there and stays live around them. Until Dec 11 2026 any of them hid
        // the whole page, or left it drawn on top when its snapshot failed.
        let cut = hole_rects(&holes, (x, y, w, h), viewport, client);
        if !cut.is_empty() {
            let rgn = CreateRectRgn(0, 0, w, h);
            for (l, t, r, b) in cut {
                let hole = CreateRectRgn(l, t, r, b);
                CombineRgn(Some(rgn), Some(rgn), Some(hole), RGN_DIFF);
                let _ = DeleteObject(hole.into());
            }
            // The window owns the region from here on.
            SetWindowRgn(host, Some(rgn), true);
        } else if clipped {
            SetWindowRgn(host, None, true);
        }
        let now_clipped = !holes.is_empty();
        with(|p| p.get(id).map(|pane| pane.clipped = now_clipped));
        if let Some(c) = &ctrl {
            let first = extension_window::first_layout(id).map(|[wide, high]| place([css[0], css[1], wide, high], viewport, client));
            let (right, bottom) = first.map_or((w, h), |(_, _, wide, high)| (wide, high));
            let _ = c.SetBounds(RECT { left: 0, top: 0, right, bottom });
            let _ = c.SetIsVisible(true);
            // It sits at 0,0 in the host and never sees the host move: untold, its page's
            // dropdowns, right-click menus and tooltips open where the pane used to be.
            let _ = c.NotifyParentWindowPositionChanged();
            // Only in the window the person is in: another one would come to the front with it.
            if focus && GetParent(host).is_ok_and(|window| window == GetActiveWindow()) {
                let _ = c.MoveFocus(COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC);
            }
        }
        if shown && !full {
            with(|p| p.get(id).map(|pane| pane.last_size = (w, h)));
        }
    }
}

// --- WebView2: one environment, a controller per pane ---------------------------------------

/// Start a page that has no control: at once, when the account is known, or when its logins are
/// unlocked (its state says so until then).
fn start(id: &str) {
    let Some((private, known)) = with(|p| Some((p.get(id)?.private, p.account.is_some()))) else { return };
    let locked = known && !private && !lock::may_start();
    // A newer WebView2 was installed: with every page closed, the next browser is that one.
    if newer_engine() && with(|p| p.list.iter().all(|x| x.controller.is_none())) {
        with(|p| p.env = None);
    }
    let env = with(|p| {
        if let Some(x) = p.get(id) {
            x.booting = !locked;
        }
        p.env.clone()
    });
    if locked {
        return push_state(id);
    }
    if let Some(env) = env {
        return create_controller(id, &env);
    }
    let first = with(|p| {
        if !p.waiting.iter().any(|w| w == id) {
            p.waiting.push(id.to_string());
        }
        known && !std::mem::replace(&mut p.env_starting, true)
    });
    if first {
        start_env();
    }
}

fn fail(id: &str, gen: u64, why: &str) {
    let hit = with(|p| {
        let x = p.live(id, gen)?;
        x.booting = false;
        x.ready = false;
        x.controller = None;
        x.webview = None;
        x.note.clear();
        x.failed = why.to_string();
        Some(())
    });
    if hit.is_some() {
        // Nothing to show: its dark host goes, so the page's words for the failure are read.
        apply(id);
        push_state(id);
    }
}

/// The browser process behind the panes died: their WebView2s are closed for good (Reload and
/// Navigate do nothing, the pane stayed blank until Ducky was started again). This pane
/// forgets its control and the shared environment, and starts again on the page it showed.
fn browser_gone(id: &str, gen: u64) {
    let gone = with(|p| {
        p.live(id, gen)?;
        Some((p.env.take(), p.forget_control(id)?))
    });
    if let Some((env, (host, control))) = gone {
        apply(id);
        push_state(id);
        unsafe {
            SetTimer(Some(host), RESTART_TIMER, RESTART_AFTER_MS, None);
        }
        later(move || drop((env, control))); // this is an event of theirs
    }
    downloads::died(gen);
}

fn on_controller(id: &str, gen: u64, ctrl: Option<ICoreWebView2Controller>) {
    let Some(ctrl) = ctrl else {
        // The next try starts from the beginning: it waits for whoever has the profile open.
        let env = with(|p| p.env.take_if(|_| p.list.iter().all(|x| x.controller.is_none())));
        later(move || drop(env)); // this is a reply of its own
        return fail(id, gen, INIT_FAILED);
    };
    let Some(page) = attach(id, gen, ctrl) else { return };
    let key = id.to_string();
    let ready = move || page_ready(&key, gen);
    let Some(profile) = with(|p| p.live(id, gen).filter(|x| !x.private).map(|x| x.profile.clone())) else {
        return ready();
    };
    // Once per browser process and profile, before a saved page loads anything.
    let (first, whose) = (page.clone(), profile.clone());
    session::before_first_page(&page, &profile, move || shield::prepare(&first, &whose, ready));
}

/// Lock a new control down and keep it in its pane. None: closed again, because the pane is gone
/// (or was made again) meanwhile, or it isn't the kind of page that was asked for.
fn attach(id: &str, gen: u64, ctrl: ICoreWebView2Controller) -> Option<ICoreWebView2> {
    let wanted = with(|p| p.live(id, gen).is_some());
    let webview = if wanted { unsafe { wire(id, gen, &ctrl) }.ok().flatten() } else { None };
    let Some(webview) = webview else {
        let _ = unsafe { ctrl.Close() };
        fail(id, gen, SESSION_FAILED);
        return None;
    };
    with(|p| {
        let x = p.live(id, gen)?;
        x.controller = Some(ctrl);
        x.webview = Some(webview.clone());
        Some(webview)
    })
}

/// The page is up: show it, load the address that waited for it, and tell the window.
fn page_ready(id: &str, gen: u64) {
    let up = with(|p| {
        let x = p.live(id, gen)?;
        let webview = x.webview.clone()?;
        x.booting = false;
        x.ready = true;
        x.note.clear();
        x.failed.clear();
        Some((webview, std::mem::take(&mut x.pending_url), x.private))
    });
    let Some((webview, target, private)) = up else { return };
    apply(id);
    if is_app_ui_url(&target, super::ui_port()) {
        with(|p| p.live(id, gen).map(|x| x.failed = SELF_EMBED.into()));
    } else if !target.is_empty() {
        let _ = unsafe { webview.Navigate(&HSTRING::from(target)) };
    }
    push_state(id);
    if private {
        return;
    }
    extensions::page_up();
    if !with(|p| std::mem::replace(&mut p.tidied, true)) {
        unsafe { SetTimer(None, 0, TIDY_AFTER_MS, Some(tidy_due)) };
    }
}

unsafe extern "system" fn tidy_due(_: HWND, _: u32, timer: usize, _: u32) {
    let _ = KillTimer(None, timer);
    disk::tidy();
}

fn read_pwstr(get: impl FnOnce(*mut PWSTR) -> windows::core::Result<()>) -> String {
    let mut p = PWSTR::null();
    match get(&mut p) {
        Ok(()) if !p.is_null() => take_pwstr(p),
        _ => String::new(),
    }
}

fn read_bool(get: impl FnOnce(*mut BOOL) -> windows::core::Result<()>) -> bool {
    let mut b = BOOL::default();
    get(&mut b).is_ok() && b.as_bool()
}

/// What shows where a page paints nothing: dark (`DARK`) or white (`WHITE`).
unsafe fn set_backdrop(ctrl: &ICoreWebView2Controller, shade: u8) {
    if let Ok(c2) = ctrl.cast::<ICoreWebView2Controller2>() {
        let _ = c2.SetDefaultBackgroundColor(COREWEBVIEW2_COLOR { A: 255, R: shade, G: shade, B: shade });
    }
}

/// Dark while a page loads, so nothing flashes in Ducky's dark window; white once it is read, as in
/// every browser: a page that names no background has black text.
unsafe fn watch_backdrop(id: &str, gen: u64, webview: &ICoreWebView2) -> windows::core::Result<()> {
    let mut token = Default::default();
    let set = |shade: u8| {
        let key = id.to_string();
        move || {
            let ctrl = with(|p| p.live(&key, gen).and_then(|x| x.controller.clone()));
            if let Some(ctrl) = ctrl {
                set_backdrop(&ctrl, shade);
            }
        }
    };
    let (dark, white) = (set(DARK), set(WHITE));
    let loading = ContentLoadingEventHandler::create(Box::new(move |_, _| {
        dark();
        Ok(())
    }));
    webview.add_ContentLoading(&loading, &mut token)?;
    let read = DOMContentLoadedEventHandler::create(Box::new(move |page: Option<ICoreWebView2>, _| {
        if page.is_some_and(|page| read_pwstr(|p| page.Source(p)) != "about:blank") {
            white();
        }
        Ok(())
    }));
    webview.cast::<ICoreWebView2_2>()?.add_DOMContentLoaded(&read, &mut token)
}

/// Lock the page down and hook its events. None: it isn't the kind of page (saved or InPrivate, and
/// of which profile) that was asked for: fail closed.
unsafe fn wire(id: &str, gen: u64, ctrl: &ICoreWebView2Controller) -> windows::core::Result<Option<ICoreWebView2>> {
    let webview = ctrl.CoreWebView2()?;
    let Some((private, whose, own)) = with(|p| p.live(id, gen).map(|x| (x.private, x.profile.clone(), x.extension.clone()))) else {
        return Ok(None);
    };
    let Ok(profile) = webview.cast::<ICoreWebView2_13>().and_then(|w| w.Profile()) else {
        return Ok(None);
    };
    if read_bool(|b| profile.IsInPrivateModeEnabled(b)) != private {
        return Ok(None);
    }
    let name = read_pwstr(|p| profile.ProfileName(p));
    if !private && whose != if profiles::is_added(&name) { name.as_str() } else { "" } {
        return Ok(None);
    }
    set_backdrop(ctrl, DARK);
    watch_backdrop(id, gen, &webview)?;
    guard::lock_down(&webview)?;
    guard::watch(id, gen, &webview)?;
    reader::watch(id, &webview)?;
    if own.is_empty() {
        shield::watch(id, gen, &webview, &profile)?;
    } else {
        extension_window::watch(id, gen, ctrl, &webview)?;
    }
    let web = own.is_empty();
    let mut token = Default::default();
    let key = id.to_string();
    let source = SourceChangedEventHandler::create(Box::new(move |sender: Option<ICoreWebView2>, _| {
        if let Some(wv) = sender {
            let url = read_pwstr(|p| wv.Source(p));
            if with(|s| s.live(&key, gen).map(|x| x.url = url)).is_some() {
                push_state(&key);
                session::changed();
            }
        }
        Ok(())
    }));
    webview.add_SourceChanged(&source, &mut token)?;
    let key = id.to_string();
    let title = DocumentTitleChangedEventHandler::create(Box::new(move |sender: Option<ICoreWebView2>, _| {
        if let Some(wv) = sender {
            let title = read_pwstr(|p| wv.DocumentTitle(p));
            if with(|s| s.live(&key, gen).map(|x| x.title = title)).is_some() {
                push_state(&key);
            }
        }
        Ok(())
    }));
    webview.add_DocumentTitleChanged(&title, &mut token)?;
    let key = id.to_string();
    let history = HistoryChangedEventHandler::create(Box::new(move |sender: Option<ICoreWebView2>, _| {
        if let Some(wv) = sender {
            let (back, fwd) = (read_bool(|b| wv.CanGoBack(b)), read_bool(|b| wv.CanGoForward(b)));
            if with(|s| s.live(&key, gen).map(|x| (x.can_back, x.can_forward) = (back, fwd))).is_some() {
                push_state(&key);
            }
        }
        Ok(())
    }));
    webview.add_HistoryChanged(&history, &mut token)?;
    let key = id.to_string();
    let starting = NavigationStartingEventHandler::create(Box::new(
        move |_, args: Option<ICoreWebView2NavigationStartingEventArgs>| {
            let Some(a) = args else { return Ok(()) };
            let uri = read_pwstr(|p| a.Uri(p));
            let port = super::ui_port();
            let mut way = 0;
            let _ = a.NavigationId(&mut way);
            if reader::holds(&key, gen, &uri, way) {
                return a.SetCancel(true);
            }
            if is_app_ui_url(&uri, port) {
                a.SetCancel(true)?;
                with(|s| s.live(&key, gen).map(|x| x.failed = SELF_EMBED.into()));
                push_state(&key);
                return Ok(());
            }
            if web && store_page::asked(&key, gen, &uri, read_bool(|b| a.IsUserInitiated(b))) {
                return a.SetCancel(true);
            }
            if !web && !extension_window::may_go(&own, &uri) {
                // An extension's pane stays its own: where it goes opens as a page tab.
                a.SetCancel(true)?;
                if is_allowed_url(&uri, port) && read_bool(|b| a.IsUserInitiated(b)) {
                    popup::as_tab(&key, gen, &uri);
                }
                return Ok(());
            }
            if web && (!is_allowed_url(&uri, port) || popup::became_an_ad(&key, gen, &uri)) {
                return a.SetCancel(true);
            }
            if let Some(clean) = clean_tracking(&uri).filter(|_| web && !shield::cleans_itself(private)) {
                // Loaded again without its tracking parameters (after this event returns).
                a.SetCancel(true)?;
                let pid = key.clone();
                super::capture::on_ui_from(super::wake_hwnd(), move || {
                    navigate(&pid, &clean);
                });
                return Ok(());
            }
            let hit = with(|s| {
                s.live(&key, gen).map(|x| {
                    x.opening = uri;
                    x.blocked = 0;
                    x.refused.clear();
                    x.failed.clear();
                    x.cert_error.clear();
                    x.cert_error_status.clear();
                    x.loading = true;
                })
            });
            if hit.is_some() {
                push_state(&key);
            }
            Ok(())
        },
    ));
    webview.add_NavigationStarting(&starting, &mut token)?;
    let key = id.to_string();
    let completed = NavigationCompletedEventHandler::create(Box::new(move |_, _| {
        if with(|s| s.live(&key, gen).map(|x| x.loading = false)).is_some() {
            push_state(&key);
            session::changed();
        }
        Ok(())
    }));
    webview.add_NavigationCompleted(&completed, &mut token)?;
    let key = id.to_string();
    // A page that has the whole monitor keeps F11: it leaves its own full screen first.
    super::wins::hook_f11(ctrl, move || with(|p| p.live(&key, gen).filter(|x| x.full.is_none()).map(|x| x.wid.clone())))?;
    popup::watch(id, gen, &webview)?;
    dialogs::watch(id, gen, &webview)?;
    fullscreen::watch(id, gen, &webview)?;
    if web {
        store_page::watch(id, gen, &webview)?;
        google::watch(id, gen, &webview)?;
    }
    downloads::watch(id, gen, &webview)?; // after the store's page, which takes its own files
    if let Ok(w14) = webview.cast::<ICoreWebView2_14>() {
        let key = id.to_string();
        let cert = ServerCertificateErrorDetectedEventHandler::create(Box::new(
            move |_, args: Option<ICoreWebView2ServerCertificateErrorDetectedEventArgs>| {
                // As Chrome: a bad certificate is never trusted silently; the request stops.
                let Some(a) = args else { return Ok(()) };
                let mut status = COREWEBVIEW2_WEB_ERROR_STATUS::default();
                let _ = a.ErrorStatus(&mut status);
                let uri = read_pwstr(|p| a.RequestUri(p));
                let _ = a.SetAction(COREWEBVIEW2_SERVER_CERTIFICATE_ERROR_ACTION_CANCEL);
                let hit = with(|s| {
                    s.live(&key, gen).map(|x| {
                        let on = if uri.is_empty() { x.url.clone() } else { uri };
                        x.cert_error = format!("Certificate error on {on}").trim().to_string();
                        x.cert_error_status = web_error_name(status);
                        x.failed = x.cert_error.clone();
                    })
                });
                if hit.is_some() {
                    push_state(&key);
                }
                Ok(())
            },
        ));
        w14.add_ServerCertificateErrorDetected(&cert, &mut token)?;
    }
    let key = id.to_string();
    let died = ProcessFailedEventHandler::create(Box::new(
        move |sender: Option<ICoreWebView2>, args: Option<ICoreWebView2ProcessFailedEventArgs>| {
            // Until Dec 10 2026 any failed process (the GPU's too, which starts again by itself)
            // hid the pane for good and nothing loaded its page again.
            let Some(a) = args else { return Ok(()) };
            let mut kind = COREWEBVIEW2_PROCESS_FAILED_KIND::default();
            a.ProcessFailedKind(&mut kind)?;
            match failed_kind(kind.0) {
                Failed::Ignore => {}
                Failed::Reload => {
                    let id = key.clone();
                    later(move || fullscreen::leave(&id));
                    let due = with(|s| {
                        let x = s.live(&key, gen)?;
                        if x.reloaded.is_some_and(|t| t.elapsed() < RELOAD_GAP) {
                            return None;
                        }
                        x.reloaded = Some(Instant::now());
                        Some(())
                    });
                    if let (Some(()), Some(wv)) = (due, sender) {
                        let _ = wv.Reload();
                    }
                }
                Failed::Rebuild => browser_gone(&key, gen),
            }
            Ok(())
        },
    ));
    webview.add_ProcessFailed(&died, &mut token)?;
    Ok(Some(webview))
}

// --- answers that wait for WebView2 ----------------------------------------------------------

/// A JPEG of the pane (data URL), painted in its place while HTML sits over it. Pixels for
/// Ducky's own UI only. None: answered when the picture is ready.
fn snapshot(call_id: &str, pid: &str) -> Option<Value> {
    let Some(wv) = with(|p| p.get(pid).filter(|x| x.ready).and_then(|x| x.webview.clone())) else {
        return Some(not_open());
    };
    let Some(stream) = (unsafe { SHCreateMemStream(None) }) else {
        return Some(json!({"ok": false, "error": "could not start the snapshot: no memory stream"}));
    };
    let key = call_id.to_string();
    let read_from = stream.clone();
    let done = CapturePreviewCompletedHandler::create(Box::new(move |res: windows::core::Result<()>| {
        let answer = match res {
            Err(e) => json!({"ok": false, "error": e.message()}),
            Ok(()) => match read_stream(&read_from) {
                Some(bytes) if !bytes.is_empty() => {
                    let data = base64::engine::general_purpose::STANDARD.encode(bytes);
                    json!({"ok": true, "data": format!("data:image/jpeg;base64,{data}")})
                }
                _ => json!({"ok": false, "error": "empty snapshot"}),
            },
        };
        super::answer(&key, Ok(answer));
        Ok(())
    }));
    match unsafe { wv.CapturePreview(COREWEBVIEW2_CAPTURE_PREVIEW_IMAGE_FORMAT_JPEG, &stream, &done) } {
        Ok(()) => None,
        Err(e) => Some(json!({"ok": false, "error": format!("could not start the snapshot: {}", e.message())})),
    }
}

fn read_stream(stream: &IStream) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut buf = [0u8; 64 * 1024];
    unsafe {
        stream.Seek(0, STREAM_SEEK_SET, None).ok()?;
        loop {
            let mut got = 0u32;
            stream.Read(buf.as_mut_ptr().cast(), buf.len() as u32, Some(&mut got)).ok().ok()?;
            if got == 0 {
                break;
            }
            out.extend_from_slice(&buf[..got as usize]);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn holes_cut_only_the_popup_out_of_the_pane() {
        // Pane at 100,50 (200 x 100 px), window = page viewport (scale 1).
        let pane = (100, 50, 200, 100);
        let (vp, client) = ([800.0, 600.0], (800, 600));
        // A menu over the pane's top-left corner, reaching outside it: clipped to the pane.
        assert_eq!(hole_rects(&[[80.0, 40.0, 60.0, 30.0]], pane, vp, client), vec![(0, 0, 40, 20)]);
        // A popup beside the pane cuts nothing.
        assert!(hole_rects(&[[400.0, 50.0, 50.0, 50.0]], pane, vp, client).is_empty());
        // At 150 % the CSS rect scales like the pane does.
        let scaled = hole_rects(&[[100.0, 50.0, 20.0, 10.0]], (150, 75, 300, 150), vp, (1200, 900));
        assert_eq!(scaled, vec![(0, 0, 30, 15)]);
    }

    #[test]
    fn holes_arg_takes_rects_and_skips_junk() {
        let args = vec![json!("p"), json!(0), json!(0), json!(0), json!(0), json!(0), json!(0), json!(true), json!(""),
            json!([[1, 2, 3, 4], [1, 2], "x", [0, 0, 0, 5]])];
        assert_eq!(arg_holes(&args, 9), vec![[1.0, 2.0, 3.0, 4.0]]);
        assert!(arg_holes(&args, 10).is_empty());
    }

    #[test]
    fn urls_normalize_like_the_python_pane() {
        assert_eq!(normalize_url("  example.com "), "https://example.com");
        assert_eq!(normalize_url("HTTP://x.y"), "HTTP://x.y");
        assert_eq!(normalize_url("about:blank"), "about:blank");
        assert_eq!(normalize_url("two words.com"), "");
        assert_eq!(normalize_url("localhost"), "");
        assert_eq!(normalize_url(""), "");
    }

    #[test]
    fn a_bad_scale_is_one_and_pixels_follow_the_viewport() {
        assert_eq!(sane_scale(1.5, 1.5), (1.5, 1.5));
        assert_eq!(sane_scale(0.1, 0.1), (1.0, 1.0));
        assert_eq!(sane_scale(1.0, 2.0), (1.0, 1.0));
        // A 150% screen: 1000 css px wide page in a 1500 px client.
        assert_eq!(place([10.0, 20.0, 100.0, 50.0], [1000.0, 800.0], (1500, 1200)), (15, 30, 150, 75));
        assert_eq!(place([10.0, 20.0, 0.0, 0.0], [0.0, 0.0], (1500, 1200)), (10, 20, 1, 1));
    }

    #[test]
    fn only_panes_in_each_others_place_hide_one_another() {
        let a = [0.0, 100.0, 600.0, 500.0];
        assert!(overlaps(a, a));
        assert!(overlaps(a, [300.0, 200.0, 600.0, 500.0]));
        // Side by side with the split line between them, or one under the other.
        assert!(!overlaps(a, [604.0, 100.0, 600.0, 500.0]));
        assert!(!overlaps(a, [0.0, 600.0, 600.0, 300.0]));
        // A pane never placed, or squeezed to nothing, takes no room.
        assert!(!overlaps(a, [0.0; 4]));
        assert!(!overlaps(a, [100.0, 200.0, 0.0, 0.0]));
    }

    #[test]
    fn only_a_dead_page_or_a_dead_browser_is_acted_on() {
        assert_eq!(failed_kind(COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED.0), Failed::Rebuild);
        assert_eq!(failed_kind(COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_EXITED.0), Failed::Reload);
        for alive in [
            COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_UNRESPONSIVE,
            COREWEBVIEW2_PROCESS_FAILED_KIND_GPU_PROCESS_EXITED,
            COREWEBVIEW2_PROCESS_FAILED_KIND_UTILITY_PROCESS_EXITED,
        ] {
            assert_eq!(failed_kind(alive.0), Failed::Ignore);
        }
    }

    #[test]
    fn an_agents_pane_draws_at_its_last_size_under_the_page() {
        assert_eq!(behind_rect((900, 700), (1500, 1200)), (0, 0, 900, 700));
        assert_eq!(behind_rect((0, 0), (1500, 1200)), (0, 0, 1500, 1200));
        assert_eq!(behind_rect((0, 0), (0, 0)), (0, 0, 320, 240));
    }

    #[test]
    fn tabs_own_their_page_tabs_only() {
        assert!(owned("b1", "b1"));
        assert!(owned("b1", "b1::p2"));
        assert!(!owned("b1", "b10"));
        assert!(!owned("b1", "b1:p2"));
    }

    #[test]
    fn only_the_window_that_shows_a_page_has_a_say() {
        let in_windows = |wids: &[&str]| wids.iter().map(|w| w.to_string()).collect::<Vec<_>>();
        assert_eq!(asking_window("js-1"), "main");
        assert_eq!(asking_window(&shim::tag_id("focus-1", "js-1")), "focus-1");
        assert!(others_only("main", &in_windows(&["focus-1"])));
        assert!(others_only("focus-1", &in_windows(&["main", "main"])));
        assert!(!others_only("focus-1", &in_windows(&["focus-1"])));
        assert!(!others_only("main", &[]), "no such page: answered as before");
    }

    /// A page without a control in a window that is only a number: what a word of a window changes.
    #[test]
    fn a_late_hide_of_the_window_a_page_left_is_ignored() {
        let seen = |id: &str| with(|p| p.get(id).map(|x| x.visible)).unwrap();
        for (id, wid) in [("b::t1", "focus-1"), ("c::t1", "main")] {
            new_pane(id, wid, true, HWND::default());
        }
        assert_eq!(hide_all(asking_window("js-1"))["hidden"], json!(1));
        assert!(seen("b::t1") && !seen("c::t1"));
        assert_eq!(hide_all(asking_window(&shim::tag_id("focus-1", "js-2")))["hidden"], json!(1));
        assert!(!seen("b::t1"));
        with(|p| p.list.clear());
    }

    /// Dec 25 2026: an agent opened a page beside the chat, and the rest of the person's sentence went
    /// into it.
    #[test]
    fn a_page_an_agent_shows_leaves_the_keyboard() {
        let place = |show, why| set_bounds("b::t1", [0.0, 0.0, 900.0, 600.0], [900.0, 600.0], show, why, Vec::new());
        let wants = || with(|p| p.get("b::t1").map(|x| x.take_focus)).unwrap();
        new_pane("b::t1", "main", true, HWND::default());
        assert!(wants());
        place(true, KEYBOARD_STAYS);
        assert!(!wants());
        place(true, "");
        assert!(!wants(), "it was on screen already");
        place(false, "tab_off_screen");
        place(true, "");
        assert!(wants(), "the person came back to it");
        with(|p| p.list.clear());
    }

    #[test]
    fn only_the_browsers_own_pages_keep_logins() {
        let page = "plugin:browser:browser::t1";
        let all = Kept { private: false, lock: false, session: true };
        assert_eq!(kept(page, "keep"), all);
        assert_eq!(kept("plugin:browser:browser~2::t1", ""), all, "kept unless the person chose private");
        assert_eq!(kept(page, "keep lasting"), Kept { session: false, ..all });
        assert_eq!(kept(page, "lock"), Kept { lock: true, ..all });
        assert!(kept(page, "private").private);
        for other in ["plugin:maps:map", "plugin:browser2:browser", "browser", "", "plugin:browser:browser~privatek3x9q::t1"] {
            assert!(kept(other, "keep").private, "{other}");
        }
    }

    #[test]
    fn args_read_like_python() {
        let args = [json!("p"), json!(1.5), json!("2"), Value::Null];
        assert_eq!(arg_str(&args, 0), "p");
        assert_eq!(arg_f64(&args, 1), 1.5);
        assert_eq!(arg_f64(&args, 2), 2.0);
        assert!(!arg_bool(&args, 3, true));
        assert!(arg_bool(&args, 9, true));
        assert_eq!(arg_str(&args, 9), "");
    }

    #[test]
    fn a_sandbox_app_opens_on_its_open_port() {
        let pairs = [(5173, 61544), (3000, 3000)];
        assert_eq!(to_open_port("http://localhost:5173/a?b#c", &pairs), "http://localhost:61544/a?b#c");
        assert_eq!(to_open_port("http://127.0.0.1:5173", &pairs), "http://127.0.0.1:61544");
        assert_eq!(to_open_port("http://localhost:3000/", &pairs), "http://localhost:3000/", "open loopback: the same port");
        assert_eq!(to_open_port("http://localhost:8080/", &pairs), "http://localhost:8080/", "not a sandbox app");
        assert_eq!(to_open_port("http://example.com:5173/", &pairs), "http://example.com:5173/", "only this PC's loopback");
        assert_eq!(to_open_port("https://localhost:5173/", &pairs), "https://localhost:5173/");
    }

    #[test]
    fn every_method_is_one_the_page_calls() {
        let bridge = include_str!("../../../ducky_app/frontend/ui_web/web/src/plugin-ui/bridge.ts");
        let panel = include_str!("../../../ducky_app/frontend/ui_web/web/src/types/panel/api/window.ts");
        for name in METHODS {
            assert!(bridge.contains(name) || panel.contains(name), "{name}");
        }
    }
}
