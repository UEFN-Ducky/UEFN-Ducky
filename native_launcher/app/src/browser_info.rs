//! What the Browser tells the person about itself and the page on screen: the engine and its
//! protections (Settings), and the padlock's connection, certificate and cookies.
//!
//! A child of `browser_pane.rs`, which holds the panes.

use serde_json::{json, Value};
use webview2_com::GetCookiesCompletedHandler;
use webview2_com::Microsoft::Web::WebView2::Win32::*;
use windows::core::{Interface, HSTRING, PCWSTR};
use windows::Win32::Foundation::E_POINTER;

use super::environment::{cdp_enabled, newer_engine, profile_dir};
use super::{disk, downloads, lock, owned, read_bool, read_pwstr, shield, url_parts, with, Pane};

pub(super) fn connection_kind(url: &str, cert_error: &str) -> &'static str {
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

/// The DevTools port the profile's browser wrote, when remote debugging is on.
fn cdp_info() -> Value {
    let ud = profile_dir().unwrap_or_default();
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

/// What is on right now, in words for the person. `logins`: how the open pages keep them;
/// `blocker`: [`shield::mode`] of a page that isn't on the person's list.
fn protections(logins: &str, locks: bool, blocker: &str, cdp: bool) -> Vec<&'static str> {
    let mut on = vec![
        "Its own browser profile, apart from your Chrome and Edge",
        "Websites can't call into Ducky, open Ducky inside itself or reach other programs on this PC",
        "Bad certificates are refused, never trusted silently",
        "Only web pages open: no files, no scripts typed as addresses",
        "Passwords and forms are never saved or filled in",
        if blocker == "on" {
            "Ads and trackers are blocked by the browser engine itself (never YouTube, Google sign-in or bot checks)"
        } else {
            "Ads and trackers are blocked before they load (never YouTube, Google sign-in or bot checks)"
        },
        "Tracking parameters (utm_*, fbclid, gclid...) are cut from page addresses",
        "Sites are told not to sell or share your data (Global Privacy Control)",
        "Video calls can't reveal your local network addresses",
        "SmartScreen checks pages and downloads for phishing and malware",
        "Camera, microphone, location, downloads and other programs only for a page you see",
        "Extensions come from the Chrome Web Store only, checked against its signature, and only you add one",
        "Other plugins' web pages are private: they never see your logins",
        "Agents use only sites you allowed, never banks, payment or account pages",
    ];
    match logins {
        "memory" => on.push("Nothing is kept: logins are gone when the Browser closes"),
        _ if cdp => {}
        _ => {
            on.push("Logins are kept on this PC only, their cookies encrypted for your Windows account");
            on.push("No other program can join the Browser's session (one that reads this PC's files or memory directly still could)");
            if locks {
                on.push("Logins are locked with Windows Hello while Ducky is closed");
            }
        }
    }
    if cdp {
        on.push("Remote debugging is ON: every program on this PC can control these pages. They run without your logins");
    }
    on
}

/// The engine, its version and the pane protections, for the Browser's trust panel.
pub(super) fn runtime_info() -> Value {
    let (env, wv, logins) = with(|p| {
        let wv = p.list.iter().find(|x| x.ready).and_then(|x| x.webview.clone());
        let logins = match (p.list.is_empty(), p.list.iter().any(|x| !x.private)) {
            (true, _) => "not started",
            (_, true) => "saved",
            _ => "memory",
        };
        (p.env.clone(), wv, logins)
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
    let protections = protections(logins, lock::will_lock(), shield::mode(logins == "memory", ""), cdp);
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
        "logins": logins,
        "protections": protections,
        "newer_engine": newer_engine(),
        // What the Browser plugin may offer: it also runs on a Ducky without these.
        "features": ["profiles", "extensions", "store_page", "google", "downloads", "moves"],
        "disk_mb": disk::size_mb(),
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
        let any = || p.list.iter().find(|x| !downloads::is_unseen(&x.id) && !super::reader::is_reader(&x.id));
        p.list.iter().find(|x| x.visible && x.css[2] > 0.0).or_else(any).map(|x| x.id.clone())
    })
}

/// The padlock: connection, certificate and the page's cookies. None: answered once
/// WebView2 has listed the cookies.
pub(super) fn site_security(call_id: &str, wanted: &str) -> Option<Value> {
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
            super::super::answer(&key, Ok(answer(site)));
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
    fn the_trust_panel_claims_only_what_is_on() {
        let has = |list: &[&str], words: &str| list.iter().any(|line| line.contains(words));
        let kept = protections("saved", false, "on", false);
        assert!(has(&kept, "Logins are kept on this PC") && !has(&kept, "Windows Hello") && !has(&kept, "debugging"));
        assert!(has(&protections("saved", true, "on", false), "locked with Windows Hello"));
        let private = protections("memory", true, "basic", false);
        assert!(has(&private, "Nothing is kept") && !has(&private, "kept on this PC") && !has(&private, "Windows Hello"));
        assert!(!has(&private, "engine itself"), "private pages have the basic blocker");
        let remote = protections("saved", false, "on", true);
        assert!(has(&remote, "debugging is ON") && !has(&remote, "kept on this PC") && !has(&remote, "No other program"));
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
}
