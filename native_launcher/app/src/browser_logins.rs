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
use super::with;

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

/// `kind` = all | cache | cookies | history. With a pane open WebView2 clears it (never the
/// live folder on disk: that froze the app); with none, the profile folders are wiped.
pub(super) fn clear_browsing_data(call_id: &str, kind: &str) -> Option<Value> {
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

#[cfg(test)]
mod tests {
    use super::*;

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
}
