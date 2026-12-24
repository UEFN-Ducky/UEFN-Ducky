//! What the Browser keeps on this PC's disk: the account folder's size for the settings, a page
//! cache kept under [`CACHE_LIMIT`], and the profile folders older Duckies left behind.
//!
//! Never cookies, site data or another account's folder: only WebView2's own disk cache, asked
//! of WebView2, and the two old folders nothing has opened since `browser_logins` took over.
//!
//! A child of `browser_pane.rs`, which holds the panes.

use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use backend::api::account::vault::browser_running;
use serde_json::{json, Value};
use webview2_com::ClearBrowsingDataCompletedHandler;
use webview2_com::Microsoft::Web::WebView2::Win32::*;
use windows::core::Interface;

use super::environment::{account_dir, profile_dir};
use super::profiles;

const MB: u64 = 1024 * 1024;
/// Above this the page cache is cleared (at most once a week). Well over what the browser may
/// keep of pages (`FLAGS` in `browser_env.rs`): clearing a cache that is only full makes every
/// site slow again.
const CACHE_LIMIT: u64 = 500 * MB;
const WEEK: u64 = 7 * 24 * 3600;
/// The page cache in a WebView2 profile. `Service Worker/CacheStorage` is site data: offline
/// copies a site keeps on purpose, so it is neither counted nor cleared.
const CACHES: &[&str] = &["Cache", "Code Cache", "GPUCache"];
/// Where a Ducky up to 1.2.551 kept the Browser's profile. Its cookies can't be read any more
/// (their key went with that version), yet a step back to it would open the folder again.
const OLD_FOLDERS: &[&str] = &["webview2_browser", "webview2_browser_private"];
const LOGINS: &str = "browser_logins";
/// Two weeks of the new folder: nobody steps back that far any more.
const OLD_AFTER: Duration = Duration::from_secs(14 * 24 * 3600);
/// When the cache was last cleared, in the account's folder.
const STAMP: &str = "tidied.json";
/// A size asked for again within this long is the last count.
const RECOUNT_GAP: Duration = Duration::from_secs(60);

static SIZE: AtomicU64 = AtomicU64::new(0);
static COUNTING: AtomicBool = AtomicBool::new(false);

thread_local! {
    static COUNTED: Cell<Option<Instant>> = const { Cell::new(None) };
}

/// The account folder's size in MB as last counted (0 before the first count); a new count
/// starts on a thread, so this never waits on the disk.
pub(super) fn size_mb() -> u64 {
    let fresh = COUNTED.get().is_some_and(|at| at.elapsed() < RECOUNT_GAP);
    if let (false, Some(dir)) = (fresh, account_dir()) {
        COUNTED.set(Some(Instant::now()));
        count(dir);
    }
    SIZE.load(Ordering::Relaxed) / MB
}

fn count(dir: PathBuf) {
    if COUNTING.swap(true, Ordering::AcqRel) {
        return;
    }
    std::thread::spawn(move || {
        SIZE.store(folder_bytes(&dir), Ordering::Relaxed);
        COUNTING.store(false, Ordering::Release);
    });
}

/// The old folders go, and a page cache over the limit is cleared through a saved page. Once per
/// run, a while after the first saved page (`TIDY_AFTER_MS`).
pub(super) fn tidy() {
    let (Some(account), Some(profile)) = (account_dir(), profile_dir()) else { return };
    let (data, wake) = (super::super::app_data(), super::super::wake_hwnd());
    std::thread::spawn(move || {
        remove_old(&data, folder_age(&data.join(LOGINS)));
        if due(last_tidied(&account), now_secs()) && cache_bytes(&profile.join("EBWebView")) > CACHE_LIMIT {
            super::super::capture::on_ui_from(wake, move || clear_cache(account));
        }
    });
}

/// Ask WebView2 to drop its disk cache, through a saved page of each open profile (an InPrivate one
/// has a profile of its own). The date is kept once the last is done; when one failed, or nothing
/// saved is open now, the next run tries again.
pub(super) fn clear_cache(account: PathBuf) {
    let pages = profiles::open_ones();
    let left = Rc::new(Cell::new(pages.len()));
    for (_, page) in pages {
        let profile = unsafe { page.cast::<ICoreWebView2_13>().and_then(|w| w.Profile()).and_then(|p| p.cast::<ICoreWebView2Profile2>()) };
        let Ok(profile) = profile else { continue };
        let (left, account) = (Rc::clone(&left), account.clone());
        let done = ClearBrowsingDataCompletedHandler::create(Box::new(move |res: windows::core::Result<()>| {
            if res.is_ok() {
                left.set(left.get() - 1);
                if left.get() == 0 {
                    stamp(&account, now_secs());
                    COUNTED.set(Some(Instant::now()));
                    count(account);
                }
            }
            Ok(())
        }));
        unsafe {
            let _ = profile.ClearBrowsingData(COREWEBVIEW2_BROWSING_DATA_KINDS_DISK_CACHE, &done);
        }
    }
}

fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// A week since the last clear, or never cleared. A date ahead of the clock (it was set back)
/// counts as due, or the cache would grow until the clock caught up.
fn due(last: Option<u64>, now: u64) -> bool {
    last.is_none_or(|at| at > now || now - at >= WEEK)
}

fn last_tidied(account: &Path) -> Option<u64> {
    let text = std::fs::read_to_string(account.join(STAMP)).ok()?;
    serde_json::from_str::<Value>(&text).ok()?.get("at")?.as_u64()
}

fn stamp(account: &Path, at: u64) {
    let _ = std::fs::write(account.join(STAMP), json!({"at": at}).to_string());
}

/// How long ago the folder was made. None: it isn't there.
fn folder_age(dir: &Path) -> Option<Duration> {
    let made = std::fs::metadata(dir).and_then(|m| m.created()).ok()?;
    Some(SystemTime::now().duration_since(made).unwrap_or_default())
}

/// The old folders that may go: there, `browser_logins` (aged `logins_age`) in use for two
/// weeks, and no browser has them open.
fn may_go(dir: &Path, logins_age: Option<Duration>) -> bool {
    dir.is_dir() && logins_age.is_some_and(|age| age >= OLD_AFTER) && !browser_running(dir)
}

/// Remove the old folders under Ducky's data folder `data`; the ones gone.
fn remove_old(data: &Path, logins_age: Option<Duration>) -> Vec<PathBuf> {
    let dirs = OLD_FOLDERS.iter().map(|name| data.join(name));
    // A folder half removed (a file still open) goes the rest of the way next run.
    dirs.filter(|dir| may_go(dir, logins_age) && std::fs::remove_dir_all(dir).is_ok()).collect()
}

/// The page cache's bytes of every profile in an account's `EBWebView` folder.
pub(super) fn cache_bytes(eb: &Path) -> u64 {
    profiles::folders(eb).iter().map(|folder| CACHES.iter().map(|name| folder_bytes(&folder.join(name))).sum::<u64>()).sum()
}

/// Every file's bytes under `dir`. Links aren't followed: they lead out of the folder.
fn folder_bytes(dir: &Path) -> u64 {
    let Ok(list) = std::fs::read_dir(dir) else { return 0 };
    list.flatten()
        .filter_map(|e| Some((e.path(), std::fs::symlink_metadata(e.path()).ok()?)))
        .map(|(path, meta)| match meta.file_type() {
            kind if kind.is_symlink() => 0,
            kind if kind.is_dir() => folder_bytes(&path),
            _ => meta.len(),
        })
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: Duration = Duration::from_secs(24 * 3600);

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("ducky-disk-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn file(path: PathBuf, bytes: usize) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, vec![7u8; bytes]).unwrap();
    }

    #[test]
    fn old_folders_go_after_two_weeks_once_no_browser_has_them() {
        use std::os::windows::fs::OpenOptionsExt;
        let data = scratch("old");
        file(data.join("webview2_browser").join("EBWebView").join("Default").join("Cookies"), 10);
        file(data.join("webview2_browser_private").join("EBWebView").join("x"), 10);
        file(data.join(LOGINS).join("a_1").join("EBWebView").join("Default").join("Cookies"), 10);
        file(data.join(LOGINS).join("a_2").join("tidied.json"), 10);
        assert!(remove_old(&data, None).is_empty());
        assert!(remove_old(&data, Some(13 * DAY)).is_empty());
        // An older Ducky still has the first one open: its lockfile can't be moved.
        let lock = data.join("webview2_browser").join("EBWebView").join("lockfile");
        let held = std::fs::OpenOptions::new().write(true).create(true).truncate(true).share_mode(0).open(&lock).unwrap();
        assert_eq!(remove_old(&data, Some(14 * DAY)), vec![data.join("webview2_browser_private")]);
        assert!(data.join("webview2_browser").is_dir());
        drop(held);
        assert_eq!(remove_old(&data, Some(30 * DAY)), vec![data.join("webview2_browser")]);
        // Every account's own folder stays as it was.
        assert!(data.join(LOGINS).join("a_1").join("EBWebView").join("Default").join("Cookies").is_file());
        assert!(data.join(LOGINS).join("a_2").join("tidied.json").is_file());
        assert!(remove_old(&data, Some(30 * DAY)).is_empty());
        let _ = std::fs::remove_dir_all(&data);
    }

    #[test]
    fn the_cache_is_cleared_once_a_week_at_most() {
        let now = 1_800_000_000;
        assert!(due(None, now));
        assert!(!due(Some(now), now));
        assert!(!due(Some(now - WEEK + 60), now));
        assert!(due(Some(now - WEEK), now));
        assert!(due(Some(now + 3600), now), "a clock set back doesn't hold it off");
        let account = scratch("stamp");
        assert_eq!(last_tidied(&account), None);
        stamp(&account, now);
        assert_eq!(last_tidied(&account), Some(now));
        assert!(!due(last_tidied(&account), now + 3600));
        std::fs::write(account.join(STAMP), "not json").unwrap();
        assert_eq!(last_tidied(&account), None);
        let _ = std::fs::remove_dir_all(&account);
    }

    #[test]
    fn sizes_add_up_and_the_cache_leaves_site_data_out() {
        let eb = scratch("size");
        let default = eb.join("Default");
        file(default.join("Cache").join("Cache_Data").join("f_000001"), 3000);
        file(default.join("Code Cache").join("js").join("a"), 200);
        file(default.join("GPUCache").join("data_0"), 100);
        file(default.join("Service Worker").join("CacheStorage").join("b"), 5000);
        file(default.join("Network").join("Cookies"), 40);
        file(default.join("Local Storage").join("leveldb").join("c"), 7);
        assert_eq!(cache_bytes(&eb), 3300);
        assert_eq!(folder_bytes(&eb), 8347);
        assert_eq!(folder_bytes(&eb.join("nothing here")), 0);
        let _ = std::fs::remove_dir_all(&eb);
    }

    #[test]
    fn the_caches_of_every_profile_add_up() {
        let eb = scratch("two");
        let work = profiles::folder(&eb, "ducky-work1a");
        file(eb.join("Default").join("Cache").join("a"), 1000);
        file(work.join("Cache").join("b"), 200);
        file(work.join("Code Cache").join("js").join("c"), 30);
        file(work.join("Network").join("Cookies"), 7);
        file(eb.join("ShaderCache").join("Cache").join("d"), 5); // the browser's own, no profile
        assert_eq!(cache_bytes(&eb), 1230);
        let _ = std::fs::remove_dir_all(&eb);
    }

    #[test]
    fn the_size_is_zero_before_the_first_count() {
        // No account on this thread's panes yet: nothing is counted, nothing waits.
        assert_eq!(size_mb(), 0);
        assert!(COUNTED.get().is_none());
    }
}
