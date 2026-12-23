//! What the Browser's websites leave on this PC (logins, cookies, cache, history) and how the
//! person clears it.
//!
//! A child of `browser_pane.rs`, which holds the panes.

use std::path::Path;

use serde_json::{json, Value};
use webview2_com::ClearBrowsingDataCompletedHandler;
use webview2_com::Microsoft::Web::WebView2::Win32::*;
use windows::core::Interface;

use super::environment::profile_dir;
use super::{guard, lock, session, with};

const SIGN_OUT: &str = "Sign out of every website in the Browser on this PC?";
/// A private page's browser clears only its own, which is gone when it closes anyway.
const PRIVATE_ONLY: &str = "Close the private pages first";
const STILL_LOCKED: &str = "Your logins are locked. Unlock them first.";

/// The kinds that sign the person out of websites.
fn signs_out(kind: &str) -> bool {
    matches!(kind, "cookies" | "all")
}

/// Where the saved data is cleared from.
#[derive(Debug, PartialEq)]
enum Through<T> {
    /// A ready page of the saved profile.
    Page(T),
    /// Only private pages are open: they reach none of the saved data.
    OnlyPrivate,
    /// No page to ask: the folders on disk.
    Disk,
}

/// `pages`: (ready, private, its page) of every pane.
fn through<T>(pages: impl IntoIterator<Item = (bool, bool, Option<T>)>) -> Through<T> {
    let (mut any, mut all_private) = (false, true);
    for (ready, private, page) in pages {
        any = true;
        all_private &= private;
        if let Some(page) = page.filter(|_| ready && !private) {
            return Through::Page(page);
        }
    }
    if any && all_private {
        Through::OnlyPrivate
    } else {
        Through::Disk
    }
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
        // Many sites keep the sign-in in here, not in a cookie.
        "Local Storage", "Session Storage", "IndexedDB", "WebStorage", "databases", "File System", "Login Data", "Web Data",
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

/// `kind` = all | cache | cookies | history. With a saved page open WebView2 clears it (never
/// the live folder on disk: that froze the app); with none, the profile folders are wiped.
/// Signing out of every site asks the person first: any agent or plugin can call this.
pub(super) fn clear_browsing_data(call_id: &str, kind: &str) -> Option<Value> {
    let Some((kinds, names)) = clear_kinds(kind) else {
        return Some(json!({"ok": false, "error": format!("unknown kinds: '{kind}'")}));
    };
    if signs_out(kind) {
        if lock::locked() {
            return Some(json!({"ok": false, "error": STILL_LOCKED, "kinds": kind}));
        }
        if !guard::confirmed(SIGN_OUT) {
            return Some(json!({"ok": false, "error": "cancelled", "kinds": kind}));
        }
    }
    let pages = with(|p| p.list.iter().map(|x| (x.ready, x.private, x.webview.clone())).collect::<Vec<_>>());
    let wv = match through(pages) {
        Through::Page(wv) => Some(wv),
        Through::OnlyPrivate => return Some(json!({"ok": false, "error": PRIVATE_ONLY, "kinds": kind})),
        Through::Disk => None,
    };
    if let Some(wv) = wv {
        let profile = unsafe { wv.cast::<ICoreWebView2_13>().and_then(|w| w.Profile()).and_then(|p| p.cast::<ICoreWebView2Profile2>()) };
        let Ok(profile) = profile else {
            return Some(json!({"ok": false, "error": "ClearBrowsingDataAsync unavailable", "kinds": kind, "via": "webview2"}));
        };
        let (key, k) = (call_id.to_string(), kind.to_string());
        let done = ClearBrowsingDataCompletedHandler::create(Box::new(move |res: windows::core::Result<()>| {
            let answer = match res {
                Ok(()) => {
                    if signs_out(&k) {
                        session::forget();
                        session::changed(); // a note under way could still bring them back
                    }
                    json!({"ok": true, "via": "webview2", "kinds": k})
                }
                Err(e) => json!({"ok": false, "error": e.message(), "kinds": k, "via": "webview2"}),
            };
            super::super::answer(&key, Ok(answer));
            Ok(())
        }));
        return match unsafe { profile.ClearBrowsingData(kinds, &done) } {
            Ok(()) => None,
            Err(e) => Some(json!({"ok": false, "error": e.message(), "kinds": kind, "via": "webview2"})),
        };
    }
    let Some(dir) = profile_dir() else {
        return Some(json!({"ok": false, "error": "Ducky is still starting. Try again in a moment.", "kinds": kind}));
    };
    let busy = with(|p| !p.list.is_empty() || p.env.is_some() || p.env_starting);
    if busy || dir.join("EBWebView").join("DevToolsActivePort").is_file() {
        return Some(json!({
            "ok": false,
            "error": "close all Browser tabs first (profile still locked) — disk wipe while WebView2 runs freezes the app",
            "kinds": kind,
        }));
    }
    Some(wipe_profile(&dir, kind, names))
}

/// The kind's folders of every profile in `dir`, and the noted session cookies with the logins.
fn wipe_profile(dir: &Path, kind: &str, names: &[&str]) -> Value {
    let out = wipe(&dir.join("EBWebView"), kind, names);
    if signs_out(kind) {
        session::forget_in(dir);
    }
    out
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clear_kinds_are_webview2_flags() {
        assert_eq!(clear_kinds("cookies").unwrap().0, COREWEBVIEW2_BROWSING_DATA_KINDS_COOKIES);
        for signed_in in ["Network", "Local Storage", "IndexedDB"] {
            assert!(clear_kinds("all").unwrap().1.contains(&signed_in), "{signed_in}");
        }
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
    fn only_a_ready_saved_page_clears_the_saved_data() {
        let page = |ready, private, name| (ready, private, Some(name));
        assert_eq!(through([page(true, true, "private"), page(true, false, "saved")]), Through::Page("saved"));
        assert_eq!(through([page(false, false, "starting"), page(true, false, "saved")]), Through::Page("saved"));
        assert_eq!(through([page(true, true, "a"), page(true, true, "b")]), Through::OnlyPrivate);
        assert_eq!(through([page(true, true, "private"), page(false, false, "starting")]), Through::Disk);
        assert_eq!(through(Vec::<(bool, bool, Option<&str>)>::new()), Through::Disk);
    }

    #[test]
    fn only_signing_out_asks_first() {
        assert!(signs_out("cookies") && signs_out("all"));
        assert!(!signs_out("cache") && !signs_out("history"));
    }

    #[test]
    fn a_disk_wipe_of_cookies_forgets_the_session_cookies_and_of_cache_keeps_them() {
        let dir = std::env::temp_dir().join(format!("ducky-pane-wipe-session-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("EBWebView").join("Default").join("Network")).unwrap();
        std::fs::write(dir.join(session::FILE), b"sealed").unwrap();
        wipe_profile(&dir, "cache", clear_kinds("cache").unwrap().1);
        assert!(dir.join(session::FILE).exists());
        let out = wipe_profile(&dir, "cookies", clear_kinds("cookies").unwrap().1);
        assert_eq!(out["ok"], json!(true));
        assert!(!dir.join(session::FILE).exists());
        assert!(!dir.join("EBWebView").join("Default").join("Network").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
