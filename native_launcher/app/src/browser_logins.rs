//! What the Browser's websites leave on this PC (logins, cookies, cache, history) and how the
//! person clears it.
//!
//! A child of `browser_pane.rs`, which holds the panes.

use std::path::Path;

use serde_json::{json, Value};
use webview2_com::ClearBrowsingDataCompletedHandler;
use webview2_com::Microsoft::Web::WebView2::Win32::*;
use windows::core::Interface;

use super::ask::Ask;
use super::environment::profile_dir;
use super::{google, guard, lock, profiles, session, with};

const SIGN_OUT: &str = "Sign out of every website in the Browser on this PC?";
/// The same for a profile the person added.
const SIGN_OUT_ADDED: &str = "Sign out of every website in this Browser profile?";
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
    /// A ready page of the profile.
    Page(T),
    /// Only private pages are open: they reach none of the saved data.
    OnlyPrivate,
    /// No page to ask: the folders on disk.
    Disk,
}

/// `pages`: (ready, private, its profile, its page) of every pane.
fn through<T>(pages: impl IntoIterator<Item = (bool, bool, String, Option<T>)>, profile: &str) -> Through<T> {
    let (mut any, mut all_private) = (false, true);
    for (ready, private, whose, page) in pages {
        any = true;
        all_private &= private;
        if let Some(page) = page.filter(|_| ready && !private && whose == profile) {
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

/// `kind` = all | cache | cookies | history, of `profile` ("" the main one) and no other. With a
/// page of it open WebView2 clears it (never the live folder on disk: that froze the app); with no
/// page at all, its folders are wiped. Signing out of every site asks the person first: any agent
/// or plugin can call this.
pub(super) fn clear_browsing_data(call_id: &str, kind: &str, profile: &str) -> Option<Value> {
    if clear_kinds(kind).is_none() || !signs_out(kind) {
        return clear(call_id, kind, profile);
    }
    if lock::locked() {
        return Some(json!({"ok": false, "error": STILL_LOCKED, "kinds": kind}));
    }
    let plain = if profile.is_empty() { SIGN_OUT } else { SIGN_OUT_ADDED };
    let what = if kind == "all" { "Cookies, logins, history and the cache are deleted." } else { "Cookies are deleted." };
    let fields = json!({"title": plain, "lines": [what], "ok": "Clear and sign out", "danger": true});
    let (id, kind, profile) = (call_id.to_string(), kind.to_string(), profile.to_string());
    let account = with(|p| p.account.clone());
    guard::ask(Ask { kind: "confirm", pane: String::new(), fields, plain: plain.into() }, move |yes| {
        if let Some(answer) = refused(yes, account.as_deref(), &kind).or_else(|| clear(&id, &kind, &profile)) {
            super::super::answer(&id, Ok(answer));
        }
    });
    None
}

/// Why the person's answer clears nothing: a no, or what came while it was asked. `account`: whose
/// logins the question was about.
fn refused(yes: bool, account: Option<&str>, kind: &str) -> Option<Value> {
    let why = if !yes || with(|p| p.account.as_deref() != account) {
        "cancelled"
    } else if lock::locked() {
        STILL_LOCKED
    } else {
        return None;
    };
    Some(json!({"ok": false, "error": why, "kinds": kind}))
}

/// Clear it now. None: answered when WebView2 has.
fn clear(call_id: &str, kind: &str, profile: &str) -> Option<Value> {
    let Some((kinds, names)) = clear_kinds(kind) else {
        return Some(json!({"ok": false, "error": format!("unknown kinds: '{kind}'")}));
    };
    let pages = with(|p| p.list.iter().map(|x| (x.ready, x.private, x.profile.clone(), x.webview.clone())).collect::<Vec<_>>());
    let wv = match through(pages, profile) {
        Through::Page(wv) => Some(wv),
        Through::OnlyPrivate => return Some(json!({"ok": false, "error": PRIVATE_ONLY, "kinds": kind})),
        Through::Disk => None,
    };
    if let Some(wv) = wv {
        let clears = unsafe { wv.cast::<ICoreWebView2_13>().and_then(|w| w.Profile()).and_then(|p| p.cast::<ICoreWebView2Profile2>()) };
        let Ok(clears) = clears else {
            return Some(json!({"ok": false, "error": "ClearBrowsingDataAsync unavailable", "kinds": kind, "via": "webview2"}));
        };
        let (key, k, whose) = (call_id.to_string(), kind.to_string(), profile.to_string());
        let done = ClearBrowsingDataCompletedHandler::create(Box::new(move |res: windows::core::Result<()>| {
            let answer = match res {
                Ok(()) => {
                    if signs_out(&k) {
                        session::forget(&whose);
                        session::changed(); // a note under way could still bring them back
                        google::forget(&whose);
                    }
                    json!({"ok": true, "via": "webview2", "kinds": k})
                }
                Err(e) => json!({"ok": false, "error": e.message(), "kinds": k, "via": "webview2"}),
            };
            super::super::answer(&key, Ok(answer));
            Ok(())
        }));
        return match unsafe { clears.ClearBrowsingData(kinds, &done) } {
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
    Some(wipe_profile(&dir, profile, kind, names))
}

/// The kind's folders of `profile` in the account's folder `dir`, and its noted session cookies with
/// the logins.
fn wipe_profile(dir: &Path, profile: &str, kind: &str, names: &[&str]) -> Value {
    let out = wipe(&profiles::folder(&dir.join("EBWebView"), profile), kind, names);
    if signs_out(kind) {
        session::forget_in(dir, profile);
        google::forget_in(dir, profile);
    }
    out
}

fn wipe(folder: &Path, kind: &str, names: &[&str]) -> Value {
    let (mut removed, mut errors) = (Vec::<String>::new(), Vec::<String>::new());
    for name in names {
        let path = folder.join(name);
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
        let work = profiles::folder(&eb, "ducky-work1a");
        std::fs::create_dir_all(work.join("Cache")).unwrap();
        let out = wipe(&eb.join("Default"), "cache", clear_kinds("cache").unwrap().1);
        assert_eq!(out["ok"], json!(true));
        assert_eq!(out["removed"].as_array().unwrap().len(), 1);
        assert!(!eb.join("Default").join("Cache").exists());
        assert!(eb.join("Default").join("History").exists());
        assert!(work.join("Cache").exists());
        let _ = std::fs::remove_dir_all(&eb);
    }

    #[test]
    fn only_a_ready_saved_page_clears_the_saved_data() {
        let page = |ready, private, name| (ready, private, String::new(), Some(name));
        assert_eq!(through([page(true, true, "private"), page(true, false, "saved")], ""), Through::Page("saved"));
        assert_eq!(through([page(false, false, "starting"), page(true, false, "saved")], ""), Through::Page("saved"));
        assert_eq!(through([page(true, true, "a"), page(true, true, "b")], ""), Through::OnlyPrivate);
        assert_eq!(through([page(true, true, "private"), page(false, false, "starting")], ""), Through::Disk);
        assert_eq!(through(Vec::<(bool, bool, String, Option<&str>)>::new(), ""), Through::Disk);
    }

    #[test]
    fn a_profile_is_cleared_through_a_page_of_its_own() {
        let page = |whose: &str, name| (true, false, whose.to_string(), Some(name));
        let both = || [page("", "main"), page("ducky-work1a", "work")];
        assert_eq!(through(both(), ""), Through::Page("main"));
        assert_eq!(through(both(), "ducky-work1a"), Through::Page("work"));
        assert_eq!(through(both(), "ducky-home22"), Through::Disk);
        let private = (true, true, String::new(), Some("private"));
        assert_eq!(through([private, page("", "main")], "ducky-work1a"), Through::Disk);
    }

    #[test]
    fn only_signing_out_asks_first() {
        assert!(signs_out("cookies") && signs_out("all"));
        assert!(!signs_out("cache") && !signs_out("history"));
    }

    #[test]
    fn only_a_yes_of_the_same_account_signs_out() {
        with(|p| p.account = None);
        assert_eq!(refused(false, None, "cookies"), Some(json!({"ok": false, "error": "cancelled", "kinds": "cookies"})));
        assert_eq!(refused(true, None, "cookies"), None);
        with(|p| p.account = Some("a_2".into()));
        assert_eq!(refused(true, Some("a_1"), "all").unwrap()["error"], json!("cancelled"), "someone else signed in");
        with(|p| p.account = None);
        assert_eq!(refused(true, Some("a_1"), "all").unwrap()["error"], json!("cancelled"));
    }

    #[test]
    fn a_disk_wipe_of_cookies_forgets_the_session_cookies_and_of_cache_keeps_them() {
        let dir = std::env::temp_dir().join(format!("ducky-pane-wipe-session-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("EBWebView").join("Default").join("Network")).unwrap();
        std::fs::write(dir.join(session::FILE), b"sealed").unwrap();
        wipe_profile(&dir, "", "cache", clear_kinds("cache").unwrap().1);
        assert!(dir.join(session::FILE).exists());
        let out = wipe_profile(&dir, "", "cookies", clear_kinds("cookies").unwrap().1);
        assert_eq!(out["ok"], json!(true));
        assert!(!dir.join(session::FILE).exists());
        assert!(!dir.join("EBWebView").join("Default").join("Network").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_disk_wipe_of_one_profile_leaves_the_others_as_they_were() {
        const WORK: &str = "ducky-work1a";
        let dir = std::env::temp_dir().join(format!("ducky-pane-wipe-two-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let folder = |profile: &str| profiles::folder(&dir.join("EBWebView"), profile);
        for profile in ["", WORK] {
            std::fs::create_dir_all(folder(profile).join("Network")).unwrap();
            std::fs::write(folder(profile).join("Network").join("Cookies"), b"c").unwrap();
            std::fs::write(folder(profile).join("History"), b"h").unwrap();
            std::fs::write(dir.join(session::file(profile)), b"sealed").unwrap();
        }
        let has = |profile: &str| {
            let (cookies, history) = (folder(profile).join("Network").join("Cookies"), folder(profile).join("History"));
            (cookies.exists(), history.exists(), dir.join(session::file(profile)).exists())
        };
        wipe_profile(&dir, WORK, "cookies", clear_kinds("cookies").unwrap().1);
        assert_eq!((has(""), has(WORK)), ((true, true, true), (false, true, false)));
        wipe_profile(&dir, "", "all", clear_kinds("all").unwrap().1);
        assert_eq!((has(""), has(WORK)), ((false, false, false), (false, true, false)));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
