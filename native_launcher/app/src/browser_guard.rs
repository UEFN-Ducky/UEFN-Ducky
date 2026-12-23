//! What a page in the Browser may load and reach: http(s) and about: only and never Ducky's
//! own UI, no host objects or web messages, no saved passwords or autofill ([`lock_down`]);
//! camera, screen, downloads and other programs only while the person sees the page
//! ([`watch`]); the one DevTools channel Ducky's own backend has to a page ([`devtools`]), on
//! pages agents may use ([`agents_may`]); and the question before something is deleted
//! ([`confirmed`]).
//!
//! A child of `browser_pane.rs`, which holds the panes.

use backend::api::browser_sites;
use serde_json::{json, Map, Value};
use webview2_com::Microsoft::Web::WebView2::Win32::*;
use webview2_com::{
    AddScriptToExecuteOnDocumentCreatedCompletedHandler, CallDevToolsProtocolMethodCompletedHandler, DownloadStartingEventHandler,
    LaunchingExternalUriSchemeEventHandler, PermissionRequestedEventHandler, ScreenCaptureStartingEventHandler,
};
use windows::core::{w, Interface, HSTRING};

use super::{push, push_state, read_pwstr, url_parts, with};

pub(super) const SELF_EMBED: &str = "Cannot navigate to the app's own UI (self-embed blocked)";
const VITE_PORT: u16 = 5173;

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

/// What every page gets, before its first document: no path into Ducky, nothing filled in or
/// saved, SmartScreen on.
pub(super) unsafe fn lock_down(webview: &ICoreWebView2) -> windows::core::Result<()> {
    let settings = webview.Settings()?;
    settings.SetAreHostObjectsAllowed(false)?;
    settings.SetIsWebMessageEnabled(false)?;
    // WebView2 gives this page chrome.webview too, so a Ducky page shown here (a sandbox test
    // copy) took itself for the desktop window and waited forever for its bridge (Dec 13 2026).
    // On this PC's own pages only: on the web it told every site who runs this browser.
    let marked = AddScriptToExecuteOnDocumentCreatedCompletedHandler::create(Box::new(|_, _| Ok(())));
    let mark = w!("if (['localhost', '127.0.0.1', '[::1]'].includes(location.hostname)) window.__duckyBrowserTab = true;");
    let _ = webview.AddScriptToExecuteOnDocumentCreated(mark, &marked);
    if let Ok(s4) = settings.cast::<ICoreWebView2Settings4>() {
        let _ = s4.SetIsPasswordAutosaveEnabled(false);
        let _ = s4.SetIsGeneralAutofillEnabled(false);
    }
    if let Ok(s8) = settings.cast::<ICoreWebView2Settings8>() {
        let _ = s8.SetIsReputationCheckingRequired(true);
    }
    Ok(())
}

// Permission kinds newer than the Rust library, as SDK 1.0.4402's `WebView2.idl` numbers them.
const LOCAL_NETWORK: COREWEBVIEW2_PERMISSION_KIND = COREWEBVIEW2_PERMISSION_KIND(14);
const LOOPBACK_NETWORK: COREWEBVIEW2_PERMISSION_KIND = COREWEBVIEW2_PERMISSION_KIND(15);

/// What a page's request for a permission gets.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Grant {
    Never,
    /// WebView2 asks the person, at each visit again.
    AskEachTime,
    /// What WebView2 does by itself: ask, or allow what no browser asks for.
    Usual,
}

/// `seen`: the page is on screen. One in a background tab, or an agent's, asks nobody.
fn grant(kind: COREWEBVIEW2_PERMISSION_KIND, seen: bool) -> Grant {
    match kind {
        _ if !seen => Grant::Never,
        // A website has no business with programs on this PC (Ducky, UEFN, dev servers) or its
        // network. A page of this PC itself isn't asked: it is no website.
        LOCAL_NETWORK | LOOPBACK_NETWORK => Grant::Never,
        COREWEBVIEW2_PERMISSION_KIND_OTHER_SENSORS | COREWEBVIEW2_PERMISSION_KIND_MIDI_SYSTEM_EXCLUSIVE_MESSAGES => Grant::Never,
        COREWEBVIEW2_PERMISSION_KIND_CAMERA | COREWEBVIEW2_PERMISSION_KIND_MICROPHONE | COREWEBVIEW2_PERMISSION_KIND_GEOLOCATION => Grant::AskEachTime,
        _ => Grant::Usual,
    }
}

fn permission_name(kind: COREWEBVIEW2_PERMISSION_KIND) -> &'static str {
    match kind {
        LOCAL_NETWORK | LOOPBACK_NETWORK => "this PC and its network",
        COREWEBVIEW2_PERMISSION_KIND_CAMERA => "camera",
        COREWEBVIEW2_PERMISSION_KIND_MICROPHONE => "microphone",
        COREWEBVIEW2_PERMISSION_KIND_GEOLOCATION => "location",
        COREWEBVIEW2_PERMISSION_KIND_NOTIFICATIONS => "notifications",
        COREWEBVIEW2_PERMISSION_KIND_CLIPBOARD_READ => "clipboard",
        _ => "a permission",
    }
}

/// File types that run something when opened.
const PROGRAMS: &[&str] = &[
    "exe", "msi", "msix", "appx", "bat", "cmd", "com", "ps1", "vbs", "vbe", "js", "jse", "wsf", "hta", "scr", "pif", "cpl", "dll", "lnk",
    "url", "iso", "img", "vhd", "vhdx", "jar", "reg",
];

fn is_program(name: &str) -> bool {
    name.trim_end_matches(['.', ' ']).rsplit_once('.').is_some_and(|(_, ext)| PROGRAMS.contains(&ext.to_ascii_lowercase().as_str()))
}

/// The page is on screen, in a tab the person looks at.
fn seen(id: &str, gen: u64) -> bool {
    with(|p| p.live(id, gen).is_some_and(|x| x.shown()))
}

/// Note what the page was refused, for the padlock's bubble.
fn refused(id: &str, gen: u64, what: String) {
    if with(|p| p.live(id, gen).map(|x| x.refused = what)).is_some() {
        push_state(id);
    }
}

/// What a page asks the PC for: devices, the screen, saving a file, starting another program.
pub(super) unsafe fn watch(id: &str, gen: u64, webview: &ICoreWebView2) -> windows::core::Result<()> {
    let mut token = Default::default();
    let key = id.to_string();
    let asked = PermissionRequestedEventHandler::create(Box::new(move |_, args: Option<ICoreWebView2PermissionRequestedEventArgs>| {
        let Some(a) = args else { return Ok(()) };
        let mut kind = COREWEBVIEW2_PERMISSION_KIND::default();
        a.PermissionKind(&mut kind)?;
        let grant = grant(kind, seen(&key, gen));
        if grant != Grant::Usual {
            // A remembered answer would skip this rule at the next visit.
            if let Ok(a3) = a.cast::<ICoreWebView2PermissionRequestedEventArgs3>() {
                let _ = a3.SetSavesInProfile(false);
            }
        }
        if grant == Grant::Never {
            a.SetState(COREWEBVIEW2_PERMISSION_STATE_DENY)?;
            refused(&key, gen, permission_name(kind).into());
        }
        Ok(())
    }));
    webview.add_PermissionRequested(&asked, &mut token)?;
    if let Ok(w27) = webview.cast::<ICoreWebView2_27>() {
        let key = id.to_string();
        let capture = ScreenCaptureStartingEventHandler::create(Box::new(move |_, args: Option<ICoreWebView2ScreenCaptureStartingEventArgs>| {
            if let Some(a) = args.filter(|_| !seen(&key, gen)) {
                a.SetCancel(true)?;
                refused(&key, gen, "screen".into());
            }
            Ok(())
        }));
        w27.add_ScreenCaptureStarting(&capture, &mut token)?;
    }
    if let Ok(w4) = webview.cast::<ICoreWebView2_4>() {
        let key = id.to_string();
        let download = DownloadStartingEventHandler::create(Box::new(move |_, args: Option<ICoreWebView2DownloadStartingEventArgs>| {
            let Some(a) = args else { return Ok(()) };
            let path = read_pwstr(|p| a.ResultFilePath(p));
            let name = path.rsplit(['\\', '/']).next().unwrap_or_default().to_string();
            if !seen(&key, gen) {
                a.SetCancel(true)?;
                refused(&key, gen, format!("downloading {name}"));
            } else if let Some(wid) = with(|p| p.live(&key, gen).map(|x| x.wid.clone())) {
                push(&wid, &json!({"type": "browser_pane_download", "pane_id": key, "name": name, "program": is_program(&name)}));
            }
            Ok(())
        }));
        w4.add_DownloadStarting(&download, &mut token)?;
    }
    if let Ok(w18) = webview.cast::<ICoreWebView2_18>() {
        let key = id.to_string();
        let launch = LaunchingExternalUriSchemeEventHandler::create(Box::new(move |_, args: Option<ICoreWebView2LaunchingExternalUriSchemeEventArgs>| {
            if let Some(a) = args.filter(|_| !seen(&key, gen)) {
                a.SetCancel(true)?;
                refused(&key, gen, "opening another program".into());
            }
            Ok(())
        }));
        w18.add_LaunchingExternalUriScheme(&launch, &mut token)?;
    }
    Ok(())
}

const PERSON_ONLY: &str = "This is an account or payment page: only the person uses it";
const NOT_ALLOWED: &str = "DevTools only runs on sandbox localhost pages, YouTube and sites the person allowed";

/// `host` is `site` or below it.
fn within(host: &str, site: &str) -> bool {
    host == site || host.strip_suffix(site).is_some_and(|above| above.ends_with('.'))
}

/// May agents read and use this page? A page this PC serves itself (a sandbox app), YouTube (its
/// frames) and what the person allowed in a chat; an account or payment page never.
pub(super) fn agents_may(url: &str) -> bool {
    let Some((scheme, host, _)) = url_parts(url).filter(|_| !browser_sites::never(url)) else { return false };
    if !matches!(scheme.as_str(), "http" | "https") {
        return false;
    }
    if matches!(host.as_str(), "127.0.0.1" | "localhost" | "::1") || within(&host, "youtube.com") {
        return true;
    }
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(f64::MAX, |d| d.as_secs_f64());
    with(|p| p.sites.all_until > now || p.sites.hosts.iter().any(|site| within(&host, site)))
}

/// Ducky asks the person itself, in a box of its own: No unless they press Yes. Every caller
/// passes here (the settings, an agent, any plugin's script in the window), and no script can
/// press a button in it.
pub(super) fn confirmed(question: &str) -> bool {
    #[cfg(test)]
    return super::live::person_says(question);
    #[cfg(not(test))]
    {
        use windows::Win32::UI::WindowsAndMessaging::{MessageBoxW, IDYES, MB_DEFBUTTON2, MB_ICONWARNING, MB_YESNO};
        let owner = super::super::window_of("main").map(|(hwnd, _)| hwnd);
        unsafe { MessageBoxW(owner, &HSTRING::from(question), w!("UEFN Ducky"), MB_YESNO | MB_DEFBUTTON2 | MB_ICONWARNING) == IDYES }
    }
}

/// The DevTools methods the Browser and Playtester plugins use, and no other: DevTools hands
/// any page's caller every site's cookies (`Network.getAllCookies`), files and other targets.
const DEVTOOLS: &[&str] = &[
    "Runtime.evaluate",
    "Page.captureScreenshot",
    "Page.getLayoutMetrics",
    "Input.dispatchMouseEvent",
    "Input.dispatchKeyEvent",
    "Input.insertText",
    "Emulation.setDeviceMetricsOverride",
    "Emulation.clearDeviceMetricsOverride",
    "Emulation.setFocusEmulationEnabled",
];

/// `{method, params}` as it may run, or why not.
fn devtools_call(arg: Option<&Value>) -> Result<(&str, String), String> {
    let method = arg.and_then(|a| a.get("method")).and_then(Value::as_str).unwrap_or_default();
    if !DEVTOOLS.contains(&method) {
        return Err(format!("DevTools method not allowed: {method}"));
    }
    let mut params = arg.and_then(|a| a.get("params")).and_then(Value::as_object).cloned().unwrap_or_else(Map::new);
    if method == "Runtime.evaluate" {
        // Not another frame's context, nor the console's own helpers.
        params.retain(|name, _| matches!(name.as_str(), "expression" | "awaitPromise" | "returnByValue"));
    }
    Ok((method, Value::Object(params).to_string()))
}

/// One DevTools method on the pane's page (`{method, params}`), over the control's own
/// channel, so remote debugging stays off. Checked here, whoever asks: every plugin's start-up
/// script runs in the app's page and reaches this. None: answered when the page has.
pub(super) fn devtools(call_id: &str, wv: &ICoreWebView2, arg: Option<&Value>) -> Option<Value> {
    let (method, params) = match devtools_call(arg) {
        Ok(call) => call,
        Err(why) => return Some(json!({"ok": false, "error": why})),
    };
    // Where the page is at this moment, not what the caller or the last event said.
    let here = read_pwstr(|p| unsafe { wv.Source(p) });
    if !agents_may(&here) {
        let why = if browser_sites::never(&here) { PERSON_ONLY } else { NOT_ALLOWED };
        return Some(json!({"ok": false, "error": why}));
    }
    let key = call_id.to_string();
    let done = CallDevToolsProtocolMethodCompletedHandler::create(Box::new(move |res: windows::core::Result<()>, reply: String| {
        let answer = match res {
            Err(e) => json!({"ok": false, "error": e.message()}),
            Ok(()) => match serde_json::from_str::<Value>(&reply) {
                Ok(v) if v.is_object() => json!({"ok": true, "reply": v}),
                _ => json!({"ok": false, "error": "the page sent back something that isn't JSON"}),
            },
        };
        super::super::answer(&key, Ok(answer));
        Ok(())
    }));
    match unsafe { wv.CallDevToolsProtocolMethod(&HSTRING::from(method), &HSTRING::from(params), &done) } {
        Ok(()) => None,
        Err(e) => Some(json!({"ok": false, "error": format!("could not start {method}: {}", e.message())})),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn a_page_nobody_sees_gets_nothing() {
        use Grant::*;
        for (kind, on_screen) in [
            (COREWEBVIEW2_PERMISSION_KIND_CAMERA, AskEachTime),
            (COREWEBVIEW2_PERMISSION_KIND_MICROPHONE, AskEachTime),
            (COREWEBVIEW2_PERMISSION_KIND_GEOLOCATION, AskEachTime),
            (COREWEBVIEW2_PERMISSION_KIND_CLIPBOARD_READ, Usual),
            (COREWEBVIEW2_PERMISSION_KIND_FILE_READ_WRITE, Usual),
            (COREWEBVIEW2_PERMISSION_KIND_OTHER_SENSORS, Never),
            (COREWEBVIEW2_PERMISSION_KIND_MIDI_SYSTEM_EXCLUSIVE_MESSAGES, Never),
            (LOCAL_NETWORK, Never),
            (LOOPBACK_NETWORK, Never),
        ] {
            assert_eq!((grant(kind, true), grant(kind, false)), (on_screen, Never), "{}", kind.0);
        }
    }

    #[test]
    fn downloads_that_run_something_are_known() {
        for name in ["setup.exe", "Setup.EXE", "invoice.pdf.js", "a.lnk", "run.ps1 ", "x.msi."] {
            assert!(is_program(name), "{name}");
        }
        for name in ["duck.png", "exe", "notes.txt", "", "a.exe.zip"] {
            assert!(!is_program(name), "{name}");
        }
    }

    #[test]
    fn devtools_runs_only_what_the_tools_use() {
        for method in ["Network.getAllCookies", "Storage.getCookies", "Page.navigate", "Target.getTargets", "runtime.evaluate", ""] {
            let refused = devtools_call(Some(&json!({"method": method}))).unwrap_err();
            assert_eq!(refused, format!("DevTools method not allowed: {method}"));
        }
        assert!(devtools_call(None).is_err());
        assert_eq!(devtools_call(Some(&json!({"method": "Page.getLayoutMetrics"}))), Ok(("Page.getLayoutMetrics", "{}".into())));
        let call = json!({"method": "Runtime.evaluate", "params": {"expression": "1", "awaitPromise": true, "contextId": 7, "includeCommandLineAPI": true}});
        let (_, params) = devtools_call(Some(&call)).unwrap();
        assert_eq!(serde_json::from_str::<Value>(&params).unwrap(), json!({"expression": "1", "awaitPromise": true}));
    }

    #[test]
    fn agents_use_only_what_the_person_allowed() {
        let may = |url: &str| agents_may(url);
        let all = |until: f64| super::super::sites_are(&json!({"all_until": until, "hosts": ["X.com"]}));
        assert!(may("http://localhost:5173/a") && may("https://www.youtube.com/watch?v=1"));
        assert!(!may("https://x.com/home") && !may("about:blank") && !may(""));
        all(0.0);
        assert!(may("https://x.com/home") && may("https://api.x.com/"));
        assert!(!may("https://notx.com/") && !may("https://x.com.evil.org/") && !may("https://news.example/"));
        all(9e12);
        assert!(may("https://news.example/"));
        assert!(!may("https://accounts.google.com/") && !may("https://www.paypal.com/"), "not even with every site allowed");
        all(1.0); // long over
        assert!(!may("https://news.example/"));
    }

    #[test]
    fn only_web_and_about_pages_are_allowed() {
        assert!(is_allowed_url("https://example.com", 4199));
        assert!(is_allowed_url("about:blank", 4199));
        assert!(!is_allowed_url("file:///C:/x", 4199));
        assert!(!is_allowed_url("javascript:alert(1)", 4199));
        assert!(!is_allowed_url("http://localhost:4199/", 4199));
    }
}
