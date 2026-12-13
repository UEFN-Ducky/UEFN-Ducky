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
//! port or Vite's :5173) is refused, so no shell shows inside itself. Panes run InPrivate
//! in their own profile folder: nothing a page logs into reaches the disk. With the Browser
//! pref `keepLogins` (the page passes it to `browser_pane_open`) the first pane of the run
//! asks Windows Hello and the panes use the saved profile instead (`account_vault.rs`): its
//! cookie key is on disk only while Ducky runs, and Hello holds it the rest of the time.
//! ponytail: the `enableCdp` pref is not read here (CDP: `UEFN_DUCKY_BROWSER_CDP=1` only).
//!
//! Privacy, always on: Edge's Strict tracking prevention, requests to the ad / tracker hosts in
//! `browser_blocklist.txt` answered 403 before they leave (never YouTube, Google sign-in or
//! bot checks: [`NEVER_BLOCK`]), tracking parameters (`utm_*`, `fbclid`...) cut from page
//! addresses, `Sec-GPC: 1` on every request, WebRTC kept off local IPs, SmartScreen on,
//! autofill and password saving off.
//! The Browser's shield button turns blocking off for one site: `browser_pane_command(_, "shield",
//! {off: [hosts]})` sets those sites for every pane (pages on them load ads and trackers).
//!
//! Ducky's own backend reaches the panes through the page (`launcher_panes.py` asks
//! `UiRpcBridge.tsx`'s `browser_pane`). For the Browser plugin's agent tools
//! `browser_pane_command` also takes `devtools` (one DevTools method on the page) and `behind`
//! (keep drawing while the tab is off screen).
//!
//! A child of `ui`: page calls come in through [`call`], answers go out through `ui`.

use std::cell::RefCell;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use backend::api::account::vault;
use base64::Engine;
use serde_json::{json, Value};
use webview2_com::Microsoft::Web::WebView2::Win32::*;
use webview2_com::{
    take_pwstr, AddScriptToExecuteOnDocumentCreatedCompletedHandler, CallDevToolsProtocolMethodCompletedHandler, CapturePreviewCompletedHandler, ClearBrowsingDataCompletedHandler,
    CoreWebView2EnvironmentOptions, CreateCoreWebView2ControllerCompletedHandler,
    CreateCoreWebView2EnvironmentCompletedHandler, DocumentTitleChangedEventHandler, ExecuteScriptCompletedHandler,
    GetCookiesCompletedHandler, HistoryChangedEventHandler, NavigationCompletedEventHandler,
    NavigationStartingEventHandler, NewWindowRequestedEventHandler, ProcessFailedEventHandler,
    ServerCertificateErrorDetectedEventHandler, SourceChangedEventHandler, WebResourceRequestedEventHandler,
};
use windows::core::{w, Interface, BOOL, HSTRING, PCWSTR, PWSTR};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::{CombineRgn, CreateRectRgn, CreateSolidBrush, DeleteObject, SetWindowRgn, HBRUSH, RGN_DIFF};
use windows::Win32::System::Com::{IStream, STREAM_SEEK_SET};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Shell::SHCreateMemStream;
use windows::Win32::UI::WindowsAndMessaging::*;

pub(super) const SELF_EMBED: &str = "Cannot navigate to the app's own UI (self-embed blocked)";
const PRIVATE_FAILED: &str = "The Browser couldn't start a private session. Update WebView2 and try again.";
const LOCKED_NOTE: &str = "Saved logins stayed locked";
const INIT_FAILED: &str = "WebView2 runtime failed to initialize";
const VITE_PORT: u16 = 5173;
const PROFILE_FOLDER: &str = "webview2_browser_private";
const CDP_ENV: &str = "UEFN_DUCKY_BROWSER_CDP";
/// WebRTC may use the public address only: a page can't read the PC's local network IPs.
const WEBRTC_ARG: &str = "--force-webrtc-ip-handling-policy=default_public_interface_only";
/// Ad, tracker and malvertising hosts, one per line (`#` comments); subdomains are blocked too.
const BLOCKLIST: &str = include_str!("browser_blocklist.txt");
/// Never blocked, whatever the list says: video, sign-in and the bot checks sites need.
const NEVER_BLOCK: &[&str] = &[
    "youtube.com", "youtu.be", "youtube-nocookie.com", "googlevideo.com", "ytimg.com", "ggpht.com",
    "accounts.google.com", "gstatic.com", "recaptcha.net", "challenges.cloudflare.com", "hcaptcha.com",
];
/// Query keys that only track the click (cut from page addresses), besides every `utm_*`.
const TRACKING_PARAMS: &[&str] = &[
    "fbclid", "gclid", "dclid", "gbraid", "wbraid", "msclkid", "yclid", "twclid", "ttclid", "igshid",
    "mc_cid", "mc_eid", "_hsenc", "_hsmi", "mkt_tok", "oly_enc_id", "oly_anon_id", "vero_id",
];
const HOST_CLASS: PCWSTR = w!("DuckyBrowserPane");
/// A page whose renderer died is reloaded at most this often: one that dies on load must not spin.
const RELOAD_GAP: Duration = Duration::from_secs(3);
/// A dead browser's processes get this long to exit before the profile is opened again.
const RESTART_AFTER_MS: u32 = 1500;
/// The host window's one-shot timers ([`host_proc`]).
const RESTART_TIMER: usize = 1;
const BEHIND_TIMER: usize = 2;

/// The page methods answered here (never sent to a backend).
pub(super) const METHODS: &[&str] = &[
    "browser_pane_open",
    "browser_pane_close",
    "browser_pane_command",
    "browser_pane_hide_all",
    "browser_pane_list",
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

/// `host` and every domain above it (`a.b.com`, `b.com`, `com`).
fn suffixes(host: &str) -> impl Iterator<Item = &str> {
    std::iter::successors(Some(host), |h| h.split_once('.').map(|(_, rest)| rest))
}

/// A request to `host` is an ad or a tracker: it is on [`BLOCKLIST`] (itself or a domain
/// above it) and nothing on [`NEVER_BLOCK`] covers it.
pub(super) fn blocked_host(host: &str) -> bool {
    static LIST: OnceLock<HashSet<&'static str>> = OnceLock::new();
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    if host.is_empty() || suffixes(&host).any(|h| NEVER_BLOCK.contains(&h)) {
        return false;
    }
    let list = LIST.get_or_init(|| {
        BLOCKLIST.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')).collect()
    });
    let listed = suffixes(&host).any(|h| list.contains(h));
    listed
}

/// The page at `page_url` is on a site the person turned the blocker off for.
pub(super) fn site_off(page_url: &str, off: &HashSet<String>) -> bool {
    let host = url_parts(page_url).map(|(_, h, _)| h).unwrap_or_default();
    let on_list = !host.is_empty() && suffixes(&host).any(|h| off.contains(h));
    on_list
}

/// The `shield` command's `{off: [hosts]}`: bare lowercase hosts, no `www.`, at most 500.
pub(super) fn shield_hosts(arg: Option<&Value>) -> HashSet<String> {
    let list = arg.and_then(|a| a.get("off")).and_then(Value::as_array);
    list.into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(|h| h.trim().trim_end_matches('.').to_ascii_lowercase())
        .map(|h| h.strip_prefix("www.").map(str::to_string).unwrap_or(h))
        .filter(|h| !h.is_empty() && !h.contains(['/', ':', ' ']))
        .take(500)
        .collect()
}

/// `url` without its tracking parameters, or None when it has none.
pub(super) fn clean_tracking(url: &str) -> Option<String> {
    let (head, frag) = url.split_once('#').map_or((url, None), |(h, f)| (h, Some(f)));
    let (base, query) = head.split_once('?')?;
    let tracking = |kv: &&str| {
        let key = kv.split('=').next().unwrap_or("").to_ascii_lowercase();
        key.starts_with("utm_") || TRACKING_PARAMS.contains(&key.as_str())
    };
    if !query.split('&').any(|kv| tracking(&kv)) {
        return None;
    }
    let kept: Vec<&str> = query.split('&').filter(|kv| !tracking(kv)).collect();
    let mut out = base.to_string();
    if !kept.is_empty() {
        out = format!("{out}?{}", kept.join("&"));
    }
    if let Some(f) = frag {
        out = format!("{out}#{f}");
    }
    Some(out)
}

/// `url` is Ducky's own UI (`ui_port`, or the Vite dev server): a pane showing it would
/// show the app inside itself.
pub(super) fn is_app_ui_url(url: &str, ui_port: u16) -> bool {
    match url_parts(url) {
        Some((_, host, port)) => {
            matches!(host.as_str(), "127.0.0.1" | "localhost" | "::1") && (port == ui_port || port == VITE_PORT)
        }
        None => false,
    }
}

/// Only http(s) and about:, never Ducky's own UI: a hostile page can't reach local content.
pub(super) fn is_allowed_url(url: &str, ui_port: u16) -> bool {
    let low = url.trim().to_ascii_lowercase();
    (low.starts_with("http://") || low.starts_with("https://") || low.starts_with("about:")) && !is_app_ui_url(url, ui_port)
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

fn connection_kind(url: &str, cert_error: &str) -> &'static str {
    let u = url.trim().to_ascii_lowercase();
    if !cert_error.is_empty() {
        "cert_error"
    } else if u.starts_with("https://") {
        "secure"
    } else if u.starts_with("http://") {
        "not_secure"
    } else {
        "neutral"
    }
}

/// A Browser tab's own panes: its id, or `<tab>::<page tab>` for the tabs inside it.
pub(super) fn owned(app_tab: &str, pane_id: &str) -> bool {
    pane_id == app_tab || pane_id.strip_prefix(app_tab).is_some_and(|rest| rest.starts_with("::"))
}

/// `browser_clear_browsing_data` kinds: what WebView2 clears, and the profile folders a
/// wipe on disk removes. None for an unknown kind.
fn clear_kinds(kind: &str) -> Option<(COREWEBVIEW2_BROWSING_DATA_KINDS, &'static [&'static str])> {
    const CACHE: &[&str] = &["Cache", "Code Cache", "GPUCache", "Service Worker", "GrShaderCache", "ShaderCache"];
    const COOKIES: &[&str] = &["Cookies", "Cookies-journal", "Network"];
    const HISTORY: &[&str] = &["History", "History-journal", "Visited Links", "Top Sites", "Top Sites-journal"];
    const ALL: &[&str] = &[
        "Cache", "Code Cache", "GPUCache", "Service Worker", "GrShaderCache", "ShaderCache", "Cookies",
        "Cookies-journal", "Network", "History", "History-journal", "Visited Links", "Top Sites", "Top Sites-journal",
    ];
    let or = |a: COREWEBVIEW2_BROWSING_DATA_KINDS, b: COREWEBVIEW2_BROWSING_DATA_KINDS| COREWEBVIEW2_BROWSING_DATA_KINDS(a.0 | b.0);
    Some(match kind {
        "all" => (COREWEBVIEW2_BROWSING_DATA_KINDS_ALL_PROFILE, ALL),
        "cache" => (or(COREWEBVIEW2_BROWSING_DATA_KINDS_DISK_CACHE, COREWEBVIEW2_BROWSING_DATA_KINDS_CACHE_STORAGE), CACHE),
        "cookies" => (COREWEBVIEW2_BROWSING_DATA_KINDS_COOKIES, COOKIES),
        "history" => (
            or(COREWEBVIEW2_BROWSING_DATA_KINDS_BROWSING_HISTORY, COREWEBVIEW2_BROWSING_DATA_KINDS_DOWNLOAD_HISTORY),
            HISTORY,
        ),
        _ => return None,
    })
}

/// The padlock's words for a connection kind: (headline, detail, certificate).
fn security_words<'a>(kind: &str, cert_error: &'a str, cert_status: &'a str) -> (&'a str, &'a str, &'a str) {
    match kind {
        "secure" => (
            "Connection is secure",
            "Your information (for example passwords or credit cards) is private when it is sent to this site.",
            "Certificate is valid",
        ),
        "not_secure" => (
            "Your connection to this site is not secure",
            "You should not enter any sensitive information on this site (for example, passwords or credit cards), because it could be stolen by attackers.",
            "No certificate (HTTP)",
        ),
        "cert_error" => (
            "Your connection is not private",
            if cert_error.is_empty() { "Attackers might be trying to steal your information from this site." } else { cert_error },
            if cert_status.is_empty() { "Certificate error" } else { cert_status },
        ),
        _ => ("Connection", "This page does not use a standard web connection.", "—"),
    }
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
    pending_url: String,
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
    last_size: (i32, i32),
    /// Ad and tracker requests blocked since its page started loading.
    blocked: u32,
}

impl Pane {
    fn state(&self) -> Value {
        json!({
            "type": "browser_pane_state",
            "pane_id": self.id,
            "url": self.url,
            "title": self.title,
            "can_back": self.can_back,
            "can_forward": self.can_forward,
            "loading": self.loading,
            "ready": self.ready,
            "failed": self.failed,
            "connection": connection_kind(&self.url, &self.cert_error),
            "cert_error": self.cert_error,
            "visible": self.visible && self.css[2] > 0.0,
            "hidden_why": if self.visible { "" } else { self.hidden_why.as_str() },
            "blocked": self.blocked,
        })
    }

    fn shown(&self) -> bool {
        // A pane that could not start shows nothing: the page says why in its place (the dark
        // host window covered those words).
        let dead = self.controller.is_none() && !self.failed.is_empty();
        self.visible && !dead && self.css[2] > 2.0 && self.css[3] > 2.0
    }

    /// Off screen, and drawing for an agent.
    fn behind(&self) -> bool {
        !self.shown() && self.behind_until.is_some_and(|t| t > Instant::now())
    }
}

#[derive(Default)]
struct Panes {
    list: Vec<Pane>,
    /// One environment for every pane: one browser process, one InPrivate profile folder.
    env: Option<ICoreWebView2Environment>,
    env_starting: bool,
    /// Panes waiting for the environment.
    waiting: Vec<String>,
    next_gen: u64,
    /// A page asked for the saved-logins profile (`keepLogins`) before the environment started.
    keep: bool,
    /// How this run keeps logins, once decided (for the whole run: the environment is one per
    /// folder): `Some(true)` the saved profile, `Some(false)` InPrivate.
    saved: Option<bool>,
    /// Why saved logins stayed locked this run ("" when they didn't).
    note: String,
    /// Sites the blocker is off for (the Browser's shield button).
    shield_off: HashSet<String>,
}

impl Panes {
    fn get(&mut self, id: &str) -> Option<&mut Pane> {
        self.list.iter_mut().find(|p| p.id == id)
    }

    fn live(&mut self, id: &str, gen: u64) -> Option<&mut Pane> {
        self.list.iter_mut().find(|p| p.id == id && p.gen == gen)
    }
}

thread_local! {
    static PANES: RefCell<Panes> = RefCell::default();
}

/// Run `f` on the panes. Never call WebView2 or Win32 inside it (their events re-enter):
/// take what is needed out first.
fn with<R>(f: impl FnOnce(&mut Panes) -> R) -> R {
    PANES.with(|p| f(&mut p.borrow_mut()))
}

/// Is `name` a browser pane method? Then answer it (now, or once WebView2 has) and say so.
pub(super) fn call(id: &str, name: &str, args: &[Value]) -> bool {
    if !METHODS.contains(&name) {
        return false;
    }
    let now = match name {
        "browser_pane_open" => open(&arg_str(args, 0), &arg_str(args, 1), &arg_str(args, 2), arg_bool(args, 3, false)),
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
        "browser_pane_state" => {
            let pid = arg_str(args, 0);
            with(|p| p.get(&pid).map(|x| with_ok(x.state()))).unwrap_or_else(not_open)
        }
        "browser_pane_close" => close(&arg_str(args, 0)),
        "browser_pane_list" => {
            let panes: Vec<Value> = with(|p| p.list.iter().map(Pane::state).collect());
            json!({"ok": true, "pane_count": panes.len(), "panes": panes})
        }
        "browser_pane_hide_all" => hide_all(),
        "browser_runtime_info" => runtime_info(),
        "browser_pane_snapshot" => match snapshot(id, &arg_str(args, 0)) {
            Some(v) => v,
            None => return true,
        },
        "browser_clear_browsing_data" => {
            let kind = arg_str(args, 0).to_ascii_lowercase();
            match clear_browsing_data(id, if kind.is_empty() { "all" } else { &kind }) {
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

fn with_ok(mut state: Value) -> Value {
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

/// Send the pane's state to the page of the window it is in.
fn push_state(id: &str) {
    if let Some((wid, state)) = with(|p| p.get(id).map(|x| (x.wid.clone(), x.state()))) {
        push(&wid, &state);
    }
}

fn push(wid: &str, event: &Value) {
    let Some((_, Some(page))) = super::window_of(wid) else { return };
    let js = format!("window.__uefnPanelPush && window.__uefnPanelPush({event})");
    let done = ExecuteScriptCompletedHandler::create(Box::new(|_, _| Ok(())));
    unsafe {
        let _ = page.ExecuteScript(&HSTRING::from(js), &done);
    }
}

fn open(pid: &str, url: &str, wid: &str, keep: bool) -> Value {
    if pid.is_empty() {
        return json!({"ok": false, "error": "pane_id required"});
    }
    if keep {
        with(|p| p.keep = true);
    }
    let mut target = open_port_url(&normalize_url(url));
    if !target.is_empty() && is_app_ui_url(&target, super::ui_port()) {
        return json!({"ok": false, "error": SELF_EMBED});
    }
    let wid = norm_wid(wid).to_string();
    let Some((parent, _)) = super::window_of(&wid) else {
        return json!({"ok": false, "error": "no host window"});
    };
    // A tab moved to another window, or its window was made again: a new control there.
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
        let Some(host) = make_host(parent) else {
            return json!({"ok": false, "error": "no host window"});
        };
        with(|p| {
            p.next_gen += 1;
            p.list.push(Pane {
                id: pid.to_string(),
                wid,
                gen: p.next_gen,
                host,
                controller: None,
                webview: None,
                booting: false,
                url: String::new(),
                title: String::new(),
                can_back: false,
                can_forward: false,
                loading: false,
                ready: false,
                failed: String::new(),
                pending_url: target,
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
                last_size: (0, 0),
                blocked: 0,
            })
        });
        start(pid);
        return with(|p| p.get(pid).map(|x| with_ok(x.state()))).unwrap_or_else(not_open);
    }
    // Never started (or its start failed): start it again.
    let restart = with(|p| {
        let x = p.get(pid)?;
        if x.controller.is_some() || x.booting || x.ready {
            return Some(false);
        }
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
    with(|p| p.get(pid).map(|x| with_ok(x.state()))).unwrap_or_else(not_open)
}

fn set_bounds(pid: &str, css: [f64; 4], viewport: [f64; 2], show: bool, why: &str, holes: Vec<[f64; 4]>) -> Value {
    let found = with(|p| {
        let x = p.get(pid)?;
        x.holes = holes;
        let lifted = x.hidden_why.starts_with("covered_by") || x.hidden_why.starts_with("ui_cover");
        x.take_focus = x.take_focus || (show && !x.visible && !lifted);
        x.hidden_why = if show { String::new() } else if why.is_empty() { "hidden".into() } else { why.to_string() };
        x.css = css;
        x.viewport = viewport;
        x.visible = show;
        Some(())
    });
    if found.is_none() {
        return not_open();
    }
    // A pane already in its place would sit on top of it.
    if show {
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
            .filter(|x| x.id != keep && x.visible && x.wid == wid && overlaps(x.css, css))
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

fn hide_all() -> Value {
    let ids: Vec<String> = with(|p| {
        p.list
            .iter_mut()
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

/// `back` / `forward` / `reload` / `stop`; and for Ducky's own backend, through the page,
/// `devtools` and `behind` (a plugin panel's `browser.command` carries no third argument, so
/// it reaches neither a DevTools method nor a time). None: answered when the page has.
fn command(call_id: &str, pid: &str, cmd: &str, arg: Option<&Value>) -> Option<Value> {
    let action = cmd.trim().to_ascii_lowercase();
    if action == "behind" {
        return Some(draw_behind(pid, arg.and_then(Value::as_f64).unwrap_or(60.0)));
    }
    if action == "shield" {
        let off = shield_hosts(arg);
        let count = off.len();
        with(|p| p.shield_off = off);
        return Some(json!({"ok": true, "off": count}));
    }
    let Some(wv) = with(|p| p.get(pid).filter(|x| x.ready).and_then(|x| x.webview.clone())) else {
        return Some(not_open());
    };
    if action == "devtools" {
        return devtools(call_id, &wv, arg);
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

/// One DevTools method on the pane's page (`{method, params}`), over the control's own
/// channel, so remote debugging stays off. The caller (`launcher_panes.py`) lets only fixed
/// methods through, on pages agents may use. None: answered when the page has.
fn devtools(call_id: &str, wv: &ICoreWebView2, arg: Option<&Value>) -> Option<Value> {
    let method = arg.and_then(|a| a.get("method")).and_then(Value::as_str).unwrap_or_default();
    if method.is_empty() {
        return Some(json!({"ok": false, "error": "devtools needs {method, params}"}));
    }
    let params = arg.and_then(|a| a.get("params")).filter(|p| p.is_object()).map_or_else(|| "{}".to_string(), |p| p.to_string());
    let key = call_id.to_string();
    let done = CallDevToolsProtocolMethodCompletedHandler::create(Box::new(move |res: windows::core::Result<()>, reply: String| {
        let answer = match res {
            Err(e) => json!({"ok": false, "error": e.message()}),
            Ok(()) => match serde_json::from_str::<Value>(&reply) {
                Ok(v) if v.is_object() => json!({"ok": true, "reply": v}),
                _ => json!({"ok": false, "error": "the page sent back something that isn't JSON"}),
            },
        };
        super::answer(&key, Ok(answer));
        Ok(())
    }));
    match unsafe { wv.CallDevToolsProtocolMethod(&HSTRING::from(method), &HSTRING::from(params), &done) } {
        Ok(()) => None,
        Err(e) => Some(json!({"ok": false, "error": format!("could not start {method}: {}", e.message())})),
    }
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
    let gone: Vec<Pane> = with(|p| {
        let (gone, keep) = std::mem::take(&mut p.list).into_iter().partition(|x| !pid.is_empty() && owned(pid, &x.id));
        p.list = keep;
        gone
    });
    let closed = !gone.is_empty();
    for pane in gone {
        destroy(pane);
    }
    json!({"ok": true, "closed": closed})
}

fn destroy(pane: Pane) {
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
        // One shot: a pane whose browser died starts again, or an agent's time is up.
        let _ = KillTimer(Some(hwnd), wparam.0);
        if let Some(id) = with(|p| p.list.iter().find(|x| x.host == hwnd).map(|x| x.id.clone())) {
            if wparam.0 != RESTART_TIMER {
                apply(&id);
            } else if with(|p| p.get(&id).is_some_and(|x| x.controller.is_none() && !x.booting)) {
                start(&id);
            }
        }
        return LRESULT(0);
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

/// A hidden child of `parent` for one pane's WebView2: dark until the page paints, kept
/// above its siblings (the app's own WebView2) while shown.
fn make_host(parent: HWND) -> Option<HWND> {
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

/// Pin the pane to its CSS rect, draw it under the app's page for an agent, or hide it.
fn apply(id: &str) {
    let Some((host, ctrl, css, viewport, shown, behind, last, focus, holes, clipped)) = with(|p| {
        let x = p.get(id)?;
        let (shown, behind) = (x.shown(), x.behind());
        let focus = shown && x.take_focus && x.controller.is_some();
        if focus {
            x.take_focus = false;
        }
        let holes = if shown { x.holes.clone() } else { Vec::new() };
        Some((x.host, x.controller.clone(), x.css, x.viewport, shown, behind, x.last_size, focus, holes, x.clipped))
    }) else {
        return;
    };
    unsafe {
        if !shown && !behind {
            let _ = ShowWindow(host, SW_HIDE);
            if let Some(c) = &ctrl {
                let _ = c.SetIsVisible(false);
            }
            return;
        }
        let mut rc = RECT::default();
        if let Ok(parent) = GetParent(host) {
            let _ = GetClientRect(parent, &mut rc);
        }
        let client = (rc.right - rc.left, rc.bottom - rc.top);
        let (x, y, w, h) = if shown { place(css, viewport, client) } else { behind_rect(last, client) };
        // On screen: above the app's own WebView2. For an agent: under it, drawing unseen.
        let z = if shown { HWND_TOP } else { HWND_BOTTOM };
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
            let _ = c.SetBounds(RECT { left: 0, top: 0, right: w, bottom: h });
            let _ = c.SetIsVisible(true);
            // It sits at 0,0 in the host and never sees the host move: untold, its page's
            // dropdowns, right-click menus and tooltips open where the pane used to be.
            let _ = c.NotifyParentWindowPositionChanged();
            if focus {
                let _ = c.MoveFocus(COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC);
            }
        }
        if shown {
            with(|p| p.get(id).map(|pane| pane.last_size = (w, h)));
        }
    }
}

// --- WebView2: one environment, a controller per pane ---------------------------------------

/// The folder this run's panes use: the saved-logins profile, or the InPrivate one.
fn profile_dir() -> PathBuf {
    if with(|p| p.saved == Some(true)) {
        return vault::profile_dir("saved");
    }
    let dir = super::app_data().join(PROFILE_FOLDER);
    let _ = std::fs::create_dir_all(&dir);
    dir
}

/// How this run keeps logins: (saved profile, note). `keep` asks `unlock` (Windows Hello:
/// "" or why it stayed locked); without it, logins an old Ducky left unlocked are deleted.
fn pick_profile(keep: bool, unlock: impl FnOnce() -> String, forget: impl FnOnce()) -> (bool, String) {
    if !keep {
        forget();
        return (false, String::new());
    }
    match unlock() {
        why if why.is_empty() => (true, String::new()),
        why => (false, format!("{LOCKED_NOTE} ({why}). This run keeps logins in memory only.")),
    }
}

/// Remote debugging for chrome-devtools-mcp, off by default (it makes Cloudflare loop).
fn cdp_enabled() -> bool {
    std::env::var(CDP_ENV).is_ok_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"))
}

fn start(id: &str) {
    let env = with(|p| {
        if let Some(x) = p.get(id) {
            x.booting = true;
        }
        p.env.clone()
    });
    if let Some(env) = env {
        return create_controller(id, &env);
    }
    let first = with(|p| {
        if !p.waiting.iter().any(|w| w == id) {
            p.waiting.push(id.to_string());
        }
        !std::mem::replace(&mut p.env_starting, true)
    });
    if first {
        start_env();
    }
}

/// Decide (once a run) how logins are kept, then start the environment. Hello's prompt and
/// the vault's file work run on their own thread, never the UI thread.
fn start_env() {
    let (keep, saved) = with(|p| (p.keep, p.saved));
    if saved.is_some() {
        return start_env_now();
    }
    let wake = super::wake_hwnd();
    let hwnd = super::window_of("main").map_or(0, |(h, _)| h.0 as isize);
    std::thread::spawn(move || {
        let (saved, note) = pick_profile(keep, || vault::unlock(hwnd), vault::forget_unlocked_logins);
        super::capture::on_ui_from(wake, move || {
            with(|p| {
                p.saved = Some(saved);
                p.note = note;
            });
            start_env_now();
        });
    });
}

fn start_env_now() {
    let options = CoreWebView2EnvironmentOptions::default();
    let mut args = WEBRTC_ARG.to_string();
    if cdp_enabled() {
        // port 0: the OS picks one; DevToolsActivePort is written under EBWebView.
        args.push_str(" --remote-debugging-port=0");
    }
    unsafe { options.set_additional_browser_arguments(args) };
    let options: ICoreWebView2EnvironmentOptions = options.into();
    let done = CreateCoreWebView2EnvironmentCompletedHandler::create(Box::new(
        |res: windows::core::Result<()>, env: Option<ICoreWebView2Environment>| {
            on_env(res.ok().and(env));
            Ok(())
        },
    ));
    let dir = HSTRING::from(profile_dir().as_os_str());
    if unsafe { CreateCoreWebView2EnvironmentWithOptions(PCWSTR::null(), &dir, &options, &done) }.is_err() {
        on_env(None);
    }
}

fn on_env(env: Option<ICoreWebView2Environment>) {
    let waiting = with(|p| {
        p.env_starting = false;
        p.env = env.clone();
        std::mem::take(&mut p.waiting)
    });
    for id in waiting {
        match &env {
            Some(e) => create_controller(&id, e),
            None => {
                let gen = with(|p| p.get(&id).map(|x| x.gen));
                if let Some(gen) = gen {
                    fail(&id, gen, INIT_FAILED);
                }
            }
        }
    }
}

fn create_controller(id: &str, env: &ICoreWebView2Environment) {
    let Some((host, gen)) = with(|p| p.get(id).filter(|x| x.controller.is_none()).map(|x| (x.host, x.gen))) else {
        return;
    };
    let saved = with(|p| p.saved == Some(true));
    let started = (|| unsafe {
        // InPrivate unless this run unlocked the saved profile: a pane that kept its logins
        // anywhere else would write them to disk unsealed.
        let env10 = env.cast::<ICoreWebView2Environment10>()?;
        let opts = env10.CreateCoreWebView2ControllerOptions()?;
        opts.SetIsInPrivateModeEnabled(!saved)?;
        let key = id.to_string();
        let done = CreateCoreWebView2ControllerCompletedHandler::create(Box::new(
            move |res: windows::core::Result<()>, ctrl: Option<ICoreWebView2Controller>| {
                on_controller(&key, gen, res.ok().and(ctrl));
                Ok(())
            },
        ));
        env10.CreateCoreWebView2ControllerWithOptions(host, &opts, &done)
    })();
    if started.is_err() {
        fail(id, gen, PRIVATE_FAILED);
    }
}

fn fail(id: &str, gen: u64, why: &str) {
    let hit = with(|p| {
        let x = p.live(id, gen)?;
        x.booting = false;
        x.ready = false;
        x.controller = None;
        x.webview = None;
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
    let host = with(|p| {
        p.live(id, gen)?;
        p.env = None;
        p.next_gen += 1;
        let next = p.next_gen;
        let x = p.get(id)?;
        // A late event of the dead control changes nothing.
        x.gen = next;
        x.controller = None;
        x.webview = None;
        x.ready = false;
        x.booting = false;
        x.loading = false;
        if x.pending_url.is_empty() {
            x.pending_url = x.url.clone();
        }
        Some(x.host)
    });
    if let Some(host) = host {
        push_state(id);
        unsafe {
            SetTimer(Some(host), RESTART_TIMER, RESTART_AFTER_MS, None);
        }
    }
}

fn on_controller(id: &str, gen: u64, ctrl: Option<ICoreWebView2Controller>) {
    let Some(ctrl) = ctrl else {
        return fail(id, gen, INIT_FAILED);
    };
    // Closed (or made again) while it started.
    if with(|p| p.live(id, gen).is_none()) {
        unsafe {
            let _ = ctrl.Close();
        }
        return;
    }
    match unsafe { wire(id, gen, &ctrl) } {
        Ok(Some(webview)) => {
            let target = with(|p| {
                let x = p.live(id, gen)?;
                x.controller = Some(ctrl.clone());
                x.webview = Some(webview.clone());
                x.booting = false;
                x.ready = true;
                x.failed.clear();
                Some(std::mem::take(&mut x.pending_url))
            })
            .unwrap_or_default();
            apply(id);
            if !target.is_empty() {
                if is_app_ui_url(&target, super::ui_port()) {
                    with(|p| p.live(id, gen).map(|x| x.failed = SELF_EMBED.into()));
                } else {
                    unsafe {
                        let _ = webview.Navigate(&HSTRING::from(target));
                    }
                }
            }
            push_state(id);
        }
        Ok(None) | Err(_) => {
            unsafe {
                let _ = ctrl.Close();
            }
            fail(id, gen, PRIVATE_FAILED);
        }
    }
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

/// Lock the page down and hook its events. None: the session is not the one this run picked
/// (InPrivate, or the saved profile Hello unlocked): fail closed.
unsafe fn wire(id: &str, gen: u64, ctrl: &ICoreWebView2Controller) -> windows::core::Result<Option<ICoreWebView2>> {
    let webview = ctrl.CoreWebView2()?;
    let saved = with(|p| p.saved == Some(true));
    let Ok(profile) = webview.cast::<ICoreWebView2_13>().and_then(|w| w.Profile()) else {
        return Ok(None);
    };
    if read_bool(|b| profile.IsInPrivateModeEnabled(b)) == saved {
        return Ok(None);
    }
    if let Ok(p3) = profile.cast::<ICoreWebView2Profile3>() {
        let _ = p3.SetPreferredTrackingPreventionLevel(COREWEBVIEW2_TRACKING_PREVENTION_LEVEL_STRICT);
    }
    if let Ok(c2) = ctrl.cast::<ICoreWebView2Controller2>() {
        let _ = c2.SetDefaultBackgroundColor(COREWEBVIEW2_COLOR { A: 255, R: 16, G: 16, B: 16 });
    }
    let settings = webview.Settings()?;
    settings.SetAreHostObjectsAllowed(false)?;
    settings.SetIsWebMessageEnabled(false)?;
    // WebView2 gives this page chrome.webview too, so a Ducky page shown here (a sandbox test
    // copy) took itself for the desktop window and waited forever for its bridge (Dec 13 2026).
    let marked = AddScriptToExecuteOnDocumentCreatedCompletedHandler::create(Box::new(|_, _| Ok(())));
    let _ = webview.AddScriptToExecuteOnDocumentCreated(w!("window.__duckyBrowserTab = true;"), &marked);
    if let Ok(s4) = settings.cast::<ICoreWebView2Settings4>() {
        let _ = s4.SetIsPasswordAutosaveEnabled(false);
        let _ = s4.SetIsGeneralAutofillEnabled(false);
    }
    if let Ok(s8) = settings.cast::<ICoreWebView2Settings8>() {
        let _ = s8.SetIsReputationCheckingRequired(true);
    }
    let mut token = Default::default();
    // Every request of the page and its frames passes the blocker.
    match webview.cast::<ICoreWebView2_22>() {
        Ok(w22) => w22.AddWebResourceRequestedFilterWithRequestSourceKinds(
            w!("*"),
            COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL,
            COREWEBVIEW2_WEB_RESOURCE_REQUEST_SOURCE_KINDS_ALL,
        )?,
        Err(_) => webview.AddWebResourceRequestedFilter(w!("*"), COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL)?,
    }
    let key = id.to_string();
    let requested = WebResourceRequestedEventHandler::create(Box::new(
        move |_, args: Option<ICoreWebView2WebResourceRequestedEventArgs>| {
            let Some(a) = args else { return Ok(()) };
            let req = a.Request()?;
            let host = url_parts(&read_pwstr(|p| req.Uri(p))).map(|(_, h, _)| h).unwrap_or_default();
            let blocked = blocked_host(&host).then(|| {
                with(|s| {
                    let page = s.live(&key, gen).map(|x| x.url.clone()).unwrap_or_default();
                    if site_off(&page, &s.shield_off) {
                        return None;
                    }
                    if let Some(x) = s.live(&key, gen) {
                        x.blocked += 1;
                    }
                    Some(s.env.clone())
                })
            });
            if let Some(Some(env)) = blocked {
                if let Some(env) = env {
                    a.SetResponse(&env.CreateWebResourceResponse(None, 403, w!("Blocked"), w!(""))?)?;
                }
                return Ok(());
            }
            if let Ok(headers) = req.Headers() {
                let _ = headers.SetHeader(w!("Sec-GPC"), w!("1"));
            }
            Ok(())
        },
    ));
    webview.add_WebResourceRequested(&requested, &mut token)?;
    let key = id.to_string();
    let source = SourceChangedEventHandler::create(Box::new(move |sender: Option<ICoreWebView2>, _| {
        if let Some(wv) = sender {
            let url = read_pwstr(|p| wv.Source(p));
            if with(|s| s.live(&key, gen).map(|x| x.url = url)).is_some() {
                push_state(&key);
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
            if is_app_ui_url(&uri, port) {
                a.SetCancel(true)?;
                with(|s| s.live(&key, gen).map(|x| x.failed = SELF_EMBED.into()));
                push_state(&key);
                return Ok(());
            }
            if !is_allowed_url(&uri, port) {
                return a.SetCancel(true);
            }
            if let Some(clean) = clean_tracking(&uri) {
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
                    x.blocked = 0;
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
        }
        Ok(())
    }));
    webview.add_NavigationCompleted(&completed, &mut token)?;
    let key = id.to_string();
    let popup = NewWindowRequestedEventHandler::create(Box::new(
        move |_, args: Option<ICoreWebView2NewWindowRequestedEventArgs>| {
            // Popups, target=_blank and middle clicks open a new app tab at that url.
            let Some(a) = args else { return Ok(()) };
            a.SetHandled(true)?;
            let uri = read_pwstr(|p| a.Uri(p));
            if is_allowed_url(&uri, super::ui_port()) {
                if let Some(wid) = with(|s| s.live(&key, gen).map(|x| x.wid.clone())) {
                    push(&wid, &json!({"type": "browser_pane_new_window", "pane_id": key, "url": uri}));
                }
            }
            Ok(())
        },
    ));
    webview.add_NewWindowRequested(&popup, &mut token)?;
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

/// `kind` = all | cache | cookies | history. With a pane open WebView2 clears it (never the
/// live folder on disk: that froze the app); with none, the profile folders are wiped.
fn clear_browsing_data(call_id: &str, kind: &str) -> Option<Value> {
    let Some((kinds, names)) = clear_kinds(kind) else {
        return Some(json!({"ok": false, "error": format!("unknown kinds: '{kind}'")}));
    };
    let ready = with(|p| p.list.iter().find(|x| x.ready).and_then(|x| x.webview.clone()));
    if let Some(wv) = ready {
        let profile = unsafe { wv.cast::<ICoreWebView2_13>().and_then(|w| w.Profile()).and_then(|p| p.cast::<ICoreWebView2Profile2>()) };
        let Ok(profile) = profile else {
            return Some(json!({"ok": false, "error": "ClearBrowsingDataAsync unavailable", "kinds": kind, "via": "webview2"}));
        };
        let (key, k) = (call_id.to_string(), kind.to_string());
        let done = ClearBrowsingDataCompletedHandler::create(Box::new(move |res: windows::core::Result<()>| {
            let answer = match res {
                Ok(()) => json!({"ok": true, "via": "webview2", "kinds": k}),
                Err(e) => json!({"ok": false, "error": e.message(), "kinds": k, "via": "webview2"}),
            };
            super::answer(&key, Ok(answer));
            Ok(())
        }));
        return match unsafe { profile.ClearBrowsingData(kinds, &done) } {
            Ok(()) => None,
            Err(e) => Some(json!({"ok": false, "error": e.message(), "kinds": kind, "via": "webview2"})),
        };
    }
    let dir = profile_dir();
    let busy = with(|p| !p.list.is_empty() || p.env.is_some() || p.env_starting);
    if busy || dir.join("EBWebView").join("DevToolsActivePort").is_file() {
        return Some(json!({
            "ok": false,
            "error": "close all Browser tabs first (profile still locked) — disk wipe while WebView2 runs freezes the app",
            "kinds": kind,
        }));
    }
    Some(wipe(&dir.join("EBWebView"), kind, names))
}

fn wipe(eb: &Path, kind: &str, names: &[&str]) -> Value {
    let (mut removed, mut errors) = (Vec::<String>::new(), Vec::<String>::new());
    let profiles = std::fs::read_dir(eb).map(|r| r.flatten().map(|e| e.path()).collect::<Vec<_>>()).unwrap_or_default();
    for profile in profiles {
        let hidden = profile.file_name().is_some_and(|n| n.to_string_lossy().starts_with('.'));
        if !profile.is_dir() || hidden {
            continue;
        }
        for name in names {
            let path = profile.join(name);
            let done = if path.is_dir() {
                std::fs::remove_dir_all(&path)
            } else if path.is_file() {
                std::fs::remove_file(&path)
            } else {
                continue;
            };
            match done {
                Ok(()) => removed.push(path.to_string_lossy().into_owned()),
                Err(e) => errors.push(format!("{}: {e}", path.display())),
            }
        }
    }
    json!({"ok": errors.is_empty() || !removed.is_empty(), "via": "disk", "kinds": kind, "removed": removed, "errors": errors})
}

/// The DevTools port the profile's browser wrote, when remote debugging is on.
fn cdp_info() -> Value {
    let ud = profile_dir();
    let eb = ud.join("EBWebView");
    let text = std::fs::read_to_string(eb.join("DevToolsActivePort")).unwrap_or_default();
    let mut lines = text.trim().lines();
    let port = lines.next().and_then(|l| l.trim().parse::<u16>().ok());
    let path = lines.next().map(|l| l.trim().to_string());
    let enabled = cdp_enabled();
    let eb_s = eb.to_string_lossy().into_owned();
    json!({
        "user_data_dir": ud.to_string_lossy(),
        "ebwebview_dir": eb_s,
        "devtools_port": port,
        "devtools_path": path,
        "cdp_enabled": enabled,
        "chrome_devtools_mcp_args": if enabled { json!(["--autoConnect", format!("--user-data-dir={eb_s}")]) } else { json!([]) },
        "hint": if enabled { Value::Null } else { json!("CDP off (Cloudflare-safe). Set UEFN_DUCKY_BROWSER_CDP=1, then restart the app.") },
    })
}

/// The engine, its version and the pane protections, for the Browser's trust panel.
fn runtime_info() -> Value {
    let (env, wv, started, saved, note) = with(|p| {
        let wv = p.list.iter().find(|x| x.ready).and_then(|x| x.webview.clone());
        (p.env.clone(), wv, p.env.is_some() || p.env_starting || !p.list.is_empty(), p.saved, p.note.clone())
    });
    let mut version = env.map(|e| read_pwstr(|p| unsafe { e.BrowserVersionString(p) })).unwrap_or_default();
    if version.is_empty() {
        version = read_pwstr(|p| unsafe { GetAvailableCoreWebView2BrowserVersionString(PCWSTR::null(), p) });
    }
    let agent = wv
        .and_then(|w| unsafe { w.Settings() }.ok())
        .and_then(|s| s.cast::<ICoreWebView2Settings2>().ok())
        .map(|s| read_pwstr(|p| unsafe { s.UserAgent(p) }))
        .unwrap_or_default();
    let major = version.split('.').next().unwrap_or("").trim().to_string();
    let cdp = cdp_enabled();
    let mut protections = vec![
        "Isolated WebView2 profile (not system Chrome)",
        "Host objects disabled in the visited page",
        "WebMessage bridge disabled (page cannot call the app)",
        "App UI self-embed / Droste navigations blocked",
        "Bad TLS certificates cancelled (not auto-trusted)",
        "Only http(s) and about: navigations allowed",
        "Password saving and autofill off",
        "Strict tracking prevention (Edge's highest level)",
        "Ad and tracker hosts blocked before they load (YouTube, Google sign-in and bot checks never)",
        "Tracking parameters (utm_*, fbclid, gclid...) cut from page addresses",
        "Global Privacy Control (Sec-GPC: 1) sent: sites are told not to sell or share your data",
        "WebRTC can't reveal your local network IPs",
        "SmartScreen checks pages and downloads for phishing and malware",
        if saved == Some(true) {
            "Logins saved, sealed with Windows Hello while Ducky is closed"
        } else {
            "Logins kept in memory only (InPrivate), nothing written to disk"
        },
        "Plugin scripts and captures only on sandbox localhost pages, YouTube and sites you let agents use",
    ];
    protections.push(if cdp {
        "Remote debugging ON — Cloudflare / bot checks may fail; disable enableCdp for normal browsing"
    } else {
        "Remote debugging OFF (default) — closer to real Chrome for Cloudflare checks"
    });
    let mut out = cdp_info();
    let extra = json!({
        "ok": true,
        "engine": "WebView2 (Chromium)",
        "browser_version": version,
        "chrome_major": major,
        "user_agent": agent,
        "secure_profile": true,
        "isolation": "Separate UserDataFolder — not your system Chrome profile",
        "https_only_nav": false,
        "self_embed_blocked": true,
        "host_objects": false,
        "web_message": false,
        "cdp_enabled": cdp,
        "logins": match (started, saved) {
            (_, Some(true)) => "saved",
            (true, _) => "memory",
            _ => "not started",
        },
        "logins_note": note,
        "protections": protections,
    });
    if let (Some(o), Value::Object(e)) = (out.as_object_mut(), extra) {
        o.extend(e);
    }
    out
}

/// `pick_pane_id`: `wanted` itself, else a page tab inside the Browser tab it names; with
/// nothing wanted, the pane on screen, else any.
fn pick_pane(wanted: &str) -> Option<String> {
    with(|p| {
        if !wanted.is_empty() {
            if p.get(wanted).is_some() {
                return Some(wanted.to_string());
            }
            let pool: Vec<&Pane> = p.list.iter().filter(|x| owned(wanted, &x.id)).collect();
            // A pane that is not open never borrows a sibling's padlock.
            return pool.iter().find(|x| x.visible && x.css[2] > 0.0).or(pool.first()).map(|x| x.id.clone());
        }
        p.list.iter().find(|x| x.visible && x.css[2] > 0.0).or(p.list.first()).map(|x| x.id.clone())
    })
}

/// The padlock: connection, certificate and the page's cookies. None: answered once
/// WebView2 has listed the cookies.
fn site_security(call_id: &str, wanted: &str) -> Option<Value> {
    let runtime = runtime_info();
    let protections = runtime["protections"].clone();
    let Some(pid) = pick_pane(wanted) else {
        let error = if wanted.is_empty() { "no browser pane open".to_string() } else { format!("pane not open: {wanted}") };
        return Some(json!({"ok": false, "error": error, "runtime": runtime}));
    };
    let (url, title, cert_error, cert_status, wv) = with(|p| {
        let x = p.get(&pid)?;
        Some((x.url.clone(), x.title.clone(), x.cert_error.clone(), x.cert_error_status.clone(), x.webview.clone().filter(|_| x.ready)))
    })?;
    let Some(wv) = wv else {
        let site = json!({
            "url": url, "title": title, "connection": connection_kind(&url, &cert_error),
            "headline": "Connection", "detail": "Browser pane is still starting…", "certificate": "—",
            "cookies": [], "cookie_count": 0, "is_playing_audio": false, "is_muted": false,
            "host": "", "scheme": "", "cert_error": cert_error, "cert_error_status": cert_status, "cookie_error": "",
        });
        return Some(json!({"ok": true, "pane_id": pid, "site": site, "runtime": runtime, "protections": protections}));
    };
    let live_url = read_pwstr(|p| unsafe { wv.Source(p) });
    let url = if live_url.is_empty() { url } else { live_url };
    let live_title = read_pwstr(|p| unsafe { wv.DocumentTitle(p) });
    let title = if live_title.is_empty() { title } else { live_title };
    let w8 = wv.cast::<ICoreWebView2_8>().ok();
    let playing = w8.as_ref().is_some_and(|w| read_bool(|b| unsafe { w.IsDocumentPlayingAudio(b) }));
    let muted = w8.as_ref().is_some_and(|w| read_bool(|b| unsafe { w.IsMuted(b) }));
    let kind = connection_kind(&url, &cert_error);
    let (headline, detail, certificate) = security_words(kind, &cert_error, &cert_status);
    let (scheme, host) = url_parts(&url).map(|(s, h, _)| (s, h)).unwrap_or_default();
    let site = json!({
        "url": url, "title": title, "host": host, "scheme": scheme, "connection": kind,
        "headline": headline, "detail": detail, "certificate": certificate,
        "cert_error": cert_error, "cert_error_status": cert_status,
        "cookies": [], "cookie_count": 0, "cookie_error": "",
        "is_playing_audio": playing, "is_muted": muted,
    });
    let answer = move |site: Value| json!({"ok": true, "pane_id": pid, "site": site, "runtime": runtime, "protections": protections});
    let manager = wv.cast::<ICoreWebView2_2>().and_then(|w| unsafe { w.CookieManager() });
    let (Ok(manager), false) = (manager, url.is_empty()) else {
        return Some(answer(site));
    };
    // The handler answers in every case: a GetCookies that fails to start calls it here.
    let key = call_id.to_string();
    let done = GetCookiesCompletedHandler::create(Box::new(
        move |res: windows::core::Result<()>, list: Option<ICoreWebView2CookieList>| {
            let mut site = site;
            match res.and_then(|_| list.ok_or_else(|| windows::core::Error::from(E_POINTER))) {
                Ok(list) => {
                    let rows = cookie_rows(&list);
                    site["cookie_count"] = json!(rows.len());
                    site["cookies"] = Value::Array(rows);
                }
                Err(e) => site["cookie_error"] = json!(e.message()),
            }
            super::answer(&key, Ok(answer(site)));
            Ok(())
        },
    ));
    if let Err(e) = unsafe { manager.GetCookies(&HSTRING::from(url.as_str()), &done) } {
        unsafe {
            let _ = done.Invoke(e.code(), None);
        }
    }
    None
}

fn cookie_rows(list: &ICoreWebView2CookieList) -> Vec<Value> {
    let mut count = 0u32;
    if unsafe { list.Count(&mut count) }.is_err() {
        return Vec::new();
    }
    (0..count)
        .filter_map(|i| unsafe { list.GetValueAtIndex(i) }.ok())
        .map(|c| unsafe {
            json!({
                "name": read_pwstr(|p| c.Name(p)),
                "domain": read_pwstr(|p| c.Domain(p)),
                "path": read_pwstr(|p| c.Path(p)),
                "secure": read_bool(|b| c.IsSecure(b)),
                "http_only": read_bool(|b| c.IsHttpOnly(b)),
                "session": read_bool(|b| c.IsSession(b)),
            })
        })
        .collect()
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
    fn saved_logins_only_after_hello_unlocks_them() {
        let mut forgot = false;
        assert_eq!(pick_profile(false, || panic!("never asks Hello"), || forgot = true), (false, String::new()));
        assert!(forgot, "memory mode deletes logins an old Ducky left unlocked");
        assert_eq!(pick_profile(true, String::new, || panic!("keeps the saved profile")), (true, String::new()));
        let (saved, note) = pick_profile(true, || "cancelled".into(), || panic!("keeps the saved profile"));
        assert!(!saved && note.starts_with(LOCKED_NOTE) && note.contains("cancelled"));
    }

    #[test]
    fn ads_and_trackers_are_blocked_never_youtube_or_sign_in() {
        for host in ["doubleclick.net", "googleads.g.doubleclick.net", "WWW.Google-Analytics.com.", "cdn.taboola.com", "bat.bing.com"] {
            assert!(blocked_host(host), "{host} is blocked");
        }
        for host in ["www.youtube.com", "rr3---sn-abc.googlevideo.com", "i.ytimg.com", "accounts.google.com", "www.google.com",
            "bing.com", "fullstory.com", "github.com", "", "com"] {
            assert!(!blocked_host(host), "{host} loads");
        }
        // A name that only starts like YouTube is still the ad host it is.
        assert!(blocked_host("youtube.com.doubleclick.net"));
        assert!(BLOCKLIST.lines().all(|l| l == l.trim() && !l.contains("://")), "one bare host per line");
    }

    #[test]
    fn the_shield_turns_blocking_off_for_listed_sites_only() {
        let off = shield_hosts(Some(&json!({"off": [" WWW.News.com ", "shop.example.org.", "", "a/b", "x:1", 5]})));
        assert_eq!(off, HashSet::from(["news.com".to_string(), "shop.example.org".to_string()]));
        assert!(site_off("https://www.news.com/story", &off));
        assert!(site_off("https://shop.example.org/", &off));
        assert!(!site_off("https://example.org/", &off), "a parent of a listed site stays protected");
        assert!(!site_off("https://notnews.com/", &off));
        assert!(!site_off("about:blank", &off));
        assert!(shield_hosts(None).is_empty() && shield_hosts(Some(&json!({"off": "x"}))).is_empty());
    }

    #[test]
    fn tracking_parameters_are_cut_from_addresses() {
        assert_eq!(clean_tracking("https://x.com/a?utm_source=y&id=2&fbclid=z#top").as_deref(), Some("https://x.com/a?id=2#top"));
        assert_eq!(clean_tracking("https://x.com/a?UTM_Medium=1&gclid=2").as_deref(), Some("https://x.com/a"));
        assert_eq!(clean_tracking("https://x.com/a?id=2&utmost=1"), None);
        assert_eq!(clean_tracking("https://x.com/a#utm_source=y"), None);
        assert_eq!(clean_tracking("https://www.youtube.com/watch?v=abc"), None);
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
    fn ducky_own_ui_is_never_shown_in_a_pane() {
        assert!(is_app_ui_url("http://127.0.0.1:4199/", 4199));
        assert!(is_app_ui_url("http://localhost:5173/x", 4199));
        assert!(is_app_ui_url("http://[::1]:4199", 4199));
        assert!(is_app_ui_url("http://user@LOCALHOST:4199", 4199));
        assert!(!is_app_ui_url("http://127.0.0.1:8080/", 4199));
        assert!(!is_app_ui_url("https://example.com:4199/", 4199));
        assert!(!is_app_ui_url("http://127.0.0.1:99999/", 4199));
        assert!(!is_app_ui_url("about:blank", 4199));
        assert!(is_app_ui_url("http://127.0.0.1/", 80));
    }

    #[test]
    fn only_web_and_about_pages_are_allowed() {
        assert!(is_allowed_url("https://example.com", 4199));
        assert!(is_allowed_url("about:blank", 4199));
        assert!(!is_allowed_url("file:///C:/x", 4199));
        assert!(!is_allowed_url("javascript:alert(1)", 4199));
        assert!(!is_allowed_url("http://localhost:4199/", 4199));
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
    fn connection_and_padlock_words() {
        assert_eq!(connection_kind("https://a.b", ""), "secure");
        assert_eq!(connection_kind("http://a.b", ""), "not_secure");
        assert_eq!(connection_kind("about:blank", ""), "neutral");
        assert_eq!(connection_kind("https://a.b", "bad"), "cert_error");
        assert_eq!(security_words("cert_error", "", "").2, "Certificate error");
        assert_eq!(security_words("cert_error", "x", "CertificateExpired").1, "x");
        assert_eq!(security_words("neutral", "", "").2, "—");
    }

    #[test]
    fn clear_kinds_are_webview2_flags() {
        assert_eq!(clear_kinds("cookies").unwrap().0, COREWEBVIEW2_BROWSING_DATA_KINDS_COOKIES);
        assert!(clear_kinds("all").unwrap().1.contains(&"Network"));
        assert!(clear_kinds("everything").is_none());
    }

    #[test]
    fn a_disk_wipe_removes_only_the_kind_s_folders() {
        let eb = std::env::temp_dir().join(format!("ducky-pane-wipe-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&eb);
        std::fs::create_dir_all(eb.join("Default").join("Cache")).unwrap();
        std::fs::write(eb.join("Default").join("History"), b"h").unwrap();
        std::fs::create_dir_all(eb.join(".hidden").join("Cache")).unwrap();
        let out = wipe(&eb, "cache", clear_kinds("cache").unwrap().1);
        assert_eq!(out["ok"], json!(true));
        assert_eq!(out["removed"].as_array().unwrap().len(), 1);
        assert!(!eb.join("Default").join("Cache").exists());
        assert!(eb.join("Default").join("History").exists());
        assert!(eb.join(".hidden").join("Cache").exists());
        let _ = std::fs::remove_dir_all(&eb);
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
        let panel = include_str!("../../../ducky_app/frontend/ui_web/web/src/types/panel.ts");
        for name in METHODS {
            assert!(bridge.contains(name) || panel.contains(name), "{name}");
        }
    }
}
