//! Cookies without an end date, kept across restarts. Every browser drops them when it closes,
//! so a site without "remember me" signed people out at each Ducky start; Chrome's "Continue
//! where you left off" keeps them, and its flag does nothing in WebView2.
//!
//! They are noted, sealed for this Windows user, in a file for each profile ([`file`]) a moment
//! after a page changed ([`changed`]), and set again before the profile's first page of the next
//! browser shows ([`before_first_page`]). Never those of account and payment pages, never a private
//! page's, and none at all when the person chose `lasting`.
//!
//! A child of `browser_pane.rs`, which holds the panes.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::Path;
use std::rc::Rc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use backend::api::browser_sites;
use backend::store::seal;
use serde_json::{json, Map, Value};
use webview2_com::CallDevToolsProtocolMethodCompletedHandler;
use webview2_com::Microsoft::Web::WebView2::Win32::*;
use windows::core::HSTRING;
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::WindowsAndMessaging::{IsWindow, KillTimer, SetTimer};

use super::environment::profile_dir;
use super::{later, profiles, with, Pane};

/// The main profile's.
pub(super) const FILE: &str = "session.bin";
/// After a file's name while it is being written.
const HALF: &str = ".new";
/// The second secret of the seal: no other sealed Ducky file opens as this one.
const ENTROPY: &[u8] = b"browser-session";
/// A sign-in nobody used for this long is not brought back.
const MAX_AGE: Duration = Duration::from_secs(14 * 24 * 3600);
/// Pages change cookies in bursts (a sign-in sets several): one note after the last.
const NOTE_AFTER_MS: u32 = if cfg!(test) { 300 } else { 10_000 };
/// The cookies of the page's own profile. `Storage.getCookies` and `Storage.setCookies` mean the main
/// profile's, whatever page they are asked of.
pub(super) const LIST: &str = "Network.getAllCookies";
const SET: &str = "Network.setCookies";
/// What a cookie to set again keeps of the cookie as the browser listed it.
const FIELDS: &[&str] = &["name", "value", "path", "secure", "httpOnly", "sameSite", "priority", "sourceScheme", "sourcePort", "partitionKey"];

/// The file in the account's folder with the cookies of `profile`.
pub(super) fn file(profile: &str) -> String {
    if profile.is_empty() { FILE.into() } else { format!("session-{profile}.bin") }
}

/// `name` is one of [`file`]'s, whole or half written.
fn is_note(name: &str) -> bool {
    let whole = name.strip_suffix(HALF).unwrap_or(name);
    let added = whole.strip_prefix("session-").and_then(|rest| rest.strip_suffix(".bin"));
    whole == FILE || added.is_some_and(profiles::is_added)
}

/// Runs `then` once: with the answer, or with None when WebView2 drops the handler unanswered.
struct Then(Option<Box<dyn FnOnce(Option<Value>)>>);

impl Then {
    fn give(mut self, answer: Option<Value>) {
        if let Some(then) = self.0.take() {
            then(answer);
        }
    }
}

impl Drop for Then {
    fn drop(&mut self) {
        if let Some(then) = self.0.take() {
            then(None);
        }
    }
}

/// One DevTools method on `page` over Ducky's own channel; `then` gets its reply, None when
/// it failed or never came.
pub(super) fn ask(page: &ICoreWebView2, method: &str, params: Value, then: impl FnOnce(Option<Value>) + 'static) {
    let mut then = Some(Then(Some(Box::new(then))));
    let done = CallDevToolsProtocolMethodCompletedHandler::create(Box::new(move |res: windows::core::Result<()>, reply: String| {
        let answer = res.ok().and_then(|()| serde_json::from_str::<Value>(&reply).ok()).filter(Value::is_object);
        if let Some(then) = then.take() {
            then.give(answer);
        }
        Ok(())
    }));
    // Refused at once: dropping `done` answers None.
    let _ = unsafe { page.CallDevToolsProtocolMethod(&HSTRING::from(method), &HSTRING::from(params.to_string()), &done) };
}

/// A cookie of [`LIST`] as [`SET`] takes it again, when it is one to keep: no end date, not in a
/// partition nobody can name, not of an account or payment page.
fn kept(cookie: &Value) -> Option<Value> {
    if cookie.get("session") != Some(&json!(true)) || cookie.get("partitionKeyOpaque") == Some(&json!(true)) {
        return None;
    }
    let domain = cookie.get("domain").and_then(Value::as_str)?;
    let host = domain.trim_start_matches('.');
    if host.is_empty() || browser_sites::never(&format!("https://{host}/")) {
        return None;
    }
    let mut out = Map::new();
    for name in FIELDS {
        if let Some(value) = cookie.get(*name).filter(|v| !v.is_null()) {
            out.insert((*name).into(), value.clone());
        }
    }
    if domain.starts_with('.') {
        out.insert("domain".into(), json!(domain));
    } else {
        // A domain, even without the dot, would hand a one-host cookie to every subdomain.
        out.insert("url".into(), json!(url_for(host, &out)));
    }
    Some(Value::Object(out))
}

fn url_for(host: &str, cookie: &Map<String, Value>) -> String {
    let scheme = if cookie.get("secure") == Some(&json!(true)) { "https" } else { "http" };
    let path = cookie.get("path").and_then(Value::as_str).filter(|p| p.starts_with('/')).unwrap_or("/");
    format!("{scheme}://{host}{path}")
}

/// The same cookie in the other form of [`kept`]: some browsers refuse one of them.
fn other_form(cookie: &Value) -> Option<Value> {
    let mut out = cookie.as_object()?.clone();
    if let Some(domain) = out.remove("domain") {
        let host = domain.as_str()?.trim_start_matches('.').to_string();
        let url = url_for(&host, &out);
        out.insert("url".into(), json!(url));
    } else {
        let url = out.remove("url")?;
        let host = url.as_str()?.split_once("://")?.1.split(['/', ':']).next()?.to_string();
        out.insert("domain".into(), json!(host));
    }
    Some(Value::Object(out))
}

/// What makes two cookies the same one: name, where it goes, path and partition.
fn identity(cookie: &Value) -> String {
    let text = |name: &str| cookie.get(name).and_then(Value::as_str).unwrap_or_default().to_string();
    let place = match cookie.get("url").and_then(Value::as_str) {
        Some(url) => url.split_once("://").map_or("", |(_, rest)| rest.split(['/', ':']).next().unwrap_or_default()).to_string(),
        None => text("domain"),
    };
    let partition = cookie.get("partitionKey").map(Value::to_string).unwrap_or_default();
    format!("{}\n{place}\n{}\n{partition}", text("name"), text("path"))
}

/// The noted cookies the browser doesn't have.
fn missing(noted: Vec<Value>, there: &[Value]) -> Vec<Value> {
    let have: HashSet<String> = there.iter().map(identity).collect();
    noted.into_iter().filter(|c| !have.contains(&identity(c))).collect()
}

fn unix(at: SystemTime) -> u64 {
    at.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// Note the `cookies` of `profile` in `dir`, sealed; none: no file.
fn write(dir: &Path, profile: &str, cookies: &[Value]) -> std::io::Result<()> {
    if cookies.is_empty() {
        return remove(dir, profile);
    }
    let name = file(profile);
    let half = dir.join(format!("{name}{HALF}"));
    let body = json!({"noted": unix(SystemTime::now()), "cookies": cookies}).to_string();
    let sealed = seal::protect(body.as_bytes(), Some(ENTROPY)).map_err(|_| std::io::Error::other("sealing failed"))?;
    // Never half a file: a Ducky killed while writing, or a power cut, leaves the last whole one.
    let mut out = std::fs::File::create(&half)?;
    out.write_all(&sealed)?;
    out.sync_all()?;
    drop(out);
    std::fs::rename(&half, dir.join(name))
}

fn remove(dir: &Path, profile: &str) -> std::io::Result<()> {
    let name = file(profile);
    let _ = std::fs::remove_file(dir.join(format!("{name}{HALF}")));
    match std::fs::remove_file(dir.join(name)) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// The cookies of `profile` noted in `dir`, as of `now`. A file too old goes unread.
fn read(dir: &Path, profile: &str, now: SystemTime) -> Vec<Value> {
    let path = dir.join(file(profile));
    let Ok(changed) = std::fs::metadata(&path).and_then(|m| m.modified()) else { return Vec::new() };
    let old = |at: SystemTime| now.duration_since(at).is_ok_and(|age| age > MAX_AGE);
    if old(changed) {
        let _ = remove(dir, profile);
        return Vec::new();
    }
    let opened = std::fs::read(&path).ok().and_then(|raw| seal::unprotect(&raw, Some(ENTROPY)).ok());
    let Some(body) = opened.and_then(|b| serde_json::from_slice::<Value>(&b).ok()) else {
        let _ = remove(dir, profile); // another user's, or broken: of no use to anybody
        return Vec::new();
    };
    let noted = UNIX_EPOCH + Duration::from_secs(body["noted"].as_u64().unwrap_or(0));
    if old(noted) {
        let _ = remove(dir, profile);
        return Vec::new();
    }
    body["cookies"].as_array().cloned().unwrap_or_default()
}

/// The saved logins of `profile` are gone: their session cookies too.
pub(super) fn forget(profile: &str) {
    if let Some(dir) = profile_dir() {
        forget_in(&dir, profile);
    }
}

/// [`forget`] in the account's folder `dir`.
pub(super) fn forget_in(dir: &Path, profile: &str) {
    let _ = remove(dir, profile);
}

/// The person wants none kept: every profile's note goes, also of those that aren't open.
fn forget_all(dir: &Path) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        if is_note(&entry.file_name().to_string_lossy()) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

thread_local! {
    /// The one timer of [`changed`], while it runs.
    static TIMER: Cell<usize> = const { Cell::new(0) };
    /// By profile.
    static RESTORE: RefCell<HashMap<String, Restore>> = RefCell::default();
}

/// [`before_first_page`] of one profile in the browser running now.
#[derive(Default)]
struct Restore {
    /// The browser process it was done for.
    done_for: Option<u32>,
    busy: bool,
    /// What waits for it to end.
    waiting: Vec<Box<dyn FnOnce()>>,
}

fn turn_of<R>(profile: &str, f: impl FnOnce(&mut Restore) -> R) -> R {
    RESTORE.with(|r| f(r.borrow_mut().entry(profile.to_string()).or_default()))
}

/// A page changed what it keeps: note the cookies a moment later, once for all pages.
pub(super) fn changed() {
    if TIMER.get() != 0 {
        return;
    }
    let id = unsafe { SetTimer(None, 0, NOTE_AFTER_MS, Some(on_timer)) };
    TIMER.set(id);
}

unsafe extern "system" fn on_timer(_: HWND, _: u32, id: usize, _: u32) {
    let _ = unsafe { KillTimer(None, id) };
    TIMER.set(0);
    note_then(|| {});
}

/// Note the cookies to keep of every open profile, then `then`, once. With no saved page open there
/// is nothing new: what was noted stays, also when Ducky ends without the Browser having been
/// opened. A page whose window is gone answers nothing any more.
pub(super) fn note_then(then: impl FnOnce() + 'static) {
    let answers = |x: &Pane| x.ready && !x.private && unsafe { IsWindow(Some(x.host)) }.as_bool();
    let page_of = |name: &str| with(|p| p.list.iter().find(|x| x.profile == name && answers(x)).and_then(|x| x.webview.clone()));
    let pages: Vec<(String, ICoreWebView2)> =
        profiles::open_ones().into_iter().filter_map(|(name, _)| page_of(&name).map(|page| (name, page))).collect();
    if pages.is_empty() {
        return then();
    }
    let left = Rc::new(Cell::new(pages.len()));
    let then = Rc::new(Cell::new(Some(then)));
    for (name, page) in pages {
        let (left, then) = (Rc::clone(&left), Rc::clone(&then));
        note(&page, &name, move || {
            left.set(left.get() - 1);
            if left.get() == 0 {
                if let Some(then) = then.take() {
                    later(then);
                }
            }
        });
    }
}

/// [`note_then`] for `profile` alone, through `page`, a saved one of it: its last page while it
/// closes. `then` may close it: it never runs inside the page's own reply.
pub(super) fn note_through(page: &ICoreWebView2, profile: &str, then: impl FnOnce() + 'static) {
    note(page, profile, move || later(then));
}

fn note(page: &ICoreWebView2, profile: &str, then: impl FnOnce() + 'static) {
    let dir = profile_dir();
    if !with(|p| p.keep_session) {
        if let Some(dir) = dir {
            forget_all(&dir);
        }
        return then();
    }
    let whose = profile.to_string();
    // Noted while the last ones are still being set, half of them would be lost.
    if turn_of(profile, |r| r.busy) {
        let page = page.clone();
        return turn_of(profile, |r| r.waiting.push(Box::new(move || note(&page, &whose, then))));
    }
    let Some(dir) = dir else { return then() };
    ask(page, LIST, json!({}), move |reply| {
        if let Some(list) = reply.as_ref().and_then(|r| r["cookies"].as_array()) {
            let keep: Vec<Value> = list.iter().filter_map(kept).collect();
            if write(&dir, &whose, &keep).is_err() {
                eprintln!("[browser] could not note the session cookies");
            }
        }
        then();
    });
}

/// Set the noted cookies of `profile` that the browser of `page` doesn't have yet, then `then`. Once
/// per browser process and profile: a later call only waits for the first.
pub(super) fn before_first_page(page: &ICoreWebView2, profile: &str, then: impl FnOnce() + 'static) {
    let mut pid = 0u32;
    let _ = unsafe { page.BrowserProcessId(&mut pid) };
    if turn_of(profile, |r| r.busy) {
        // Looked at again after it: the page it went through may have closed meanwhile.
        let (page, whose) = (page.clone(), profile.to_string());
        return turn_of(profile, |r| r.waiting.push(Box::new(move || before_first_page(&page, &whose, then))));
    }
    if is_done(profile, pid) {
        return then();
    }
    begin(profile, pid, then);
    restore(page, profile);
}

fn is_done(profile: &str, pid: u32) -> bool {
    turn_of(profile, |r| r.done_for == Some(pid))
}

fn begin(profile: &str, pid: u32, then: impl FnOnce() + 'static) {
    turn_of(profile, |r| {
        r.waiting.push(Box::new(then));
        (r.done_for, r.busy) = (Some(pid), true);
    });
}

/// The last page of `profile` closed, and the browser may let go of its cookies: they are set again
/// before its next first page. Not when that page came up while the last one was being noted.
pub(super) fn closed(profile: &str) {
    if !with(|p| p.list.iter().any(|x| !x.private && x.profile == profile && x.webview.is_some())) {
        turn_of(profile, |r| r.done_for = None);
    }
}

fn restore(page: &ICoreWebView2, profile: &str) {
    let noted = match (profile_dir(), with(|p| p.keep_session)) {
        (Some(dir), true) => read(&dir, profile, SystemTime::now()),
        (Some(dir), false) => {
            forget_all(&dir);
            Vec::new()
        }
        (None, _) => Vec::new(),
    };
    if noted.is_empty() {
        return restored(profile);
    }
    let (on, whose) = (page.clone(), profile.to_string());
    ask(page, LIST, json!({}), move |reply| {
        let Some(there) = reply.as_ref().and_then(|r| r["cookies"].as_array()).cloned() else { return restored(&whose) };
        let to_set = missing(noted, &there);
        if to_set.is_empty() {
            return restored(&whose);
        }
        // All in one call: the first page waits for this. One the browser refuses refuses the
        // whole list; then each goes alone.
        let page = on.clone();
        ask(&on, SET, json!({"cookies": to_set}), move |reply| {
            if reply.is_some() { restored(&whose) } else { one_by_one(&page, whose, to_set) }
        });
    });
}

fn one_by_one(page: &ICoreWebView2, profile: String, cookies: Vec<Value>) {
    let left = Rc::new(Cell::new(cookies.len()));
    for cookie in cookies {
        let (left, whose) = (Rc::clone(&left), profile.clone());
        set(page, cookie, true, move || {
            left.set(left.get() - 1);
            if left.get() == 0 {
                restored(&whose);
            }
        });
    }
}

fn set(page: &ICoreWebView2, cookie: Value, retry: bool, done: impl FnOnce() + 'static) {
    let again = page.clone();
    let tried = cookie.clone();
    ask(page, SET, json!({"cookies": [cookie]}), move |reply| {
        match other_form(&tried).filter(|_| reply.is_none() && retry) {
            Some(other) => set(&again, other, false, done),
            None => done(),
        }
    });
}

/// Every page waiting for the cookies of `profile` may go on.
fn restored(profile: &str) {
    let waiting = turn_of(profile, |r| {
        r.busy = false;
        std::mem::take(&mut r.waiting)
    });
    for then in waiting {
        then();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn listed(domain: &str, session: bool) -> Value {
        json!({
            "name": "sid", "value": "v", "domain": domain, "path": "/deep", "expires": -1, "size": 4,
            "httpOnly": true, "secure": true, "session": session, "sameSite": "Lax", "priority": "High",
            "sameParty": false, "sourceScheme": "Secure", "sourcePort": 443,
        })
    }

    fn dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("ducky-session-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn only_cookies_without_an_end_date_are_kept() {
        assert!(kept(&listed(".news.example", true)).is_some());
        assert!(kept(&listed(".news.example", false)).is_none());
    }

    #[test]
    fn account_and_payment_pages_keep_nothing() {
        assert!(kept(&listed(".paypal.com", true)).is_none());
        assert!(kept(&listed("www.paypal.com", true)).is_none());
    }

    #[test]
    fn a_whole_domain_cookie_comes_back_by_domain() {
        let back = kept(&listed(".news.example", true)).unwrap();
        assert_eq!(back["domain"], json!(".news.example"));
        assert!(back.get("url").is_none());
        for name in ["name", "value", "path", "secure", "httpOnly", "sameSite", "priority", "sourceScheme", "sourcePort"] {
            assert_eq!(back[name], listed(".news.example", true)[name], "{name}");
        }
        assert!(back.get("expires").is_none() && back.get("size").is_none() && back.get("session").is_none());
    }

    #[test]
    fn a_one_host_cookie_comes_back_for_that_host_only() {
        let back = kept(&listed("news.example", true)).unwrap();
        assert_eq!(back["url"], json!("https://news.example/deep"));
        assert!(back.get("domain").is_none());
        let mut plain = listed("localhost", true);
        plain["secure"] = json!(false);
        plain["path"] = json!("/");
        assert_eq!(kept(&plain).unwrap()["url"], json!("http://localhost/"));
    }

    #[test]
    fn partitioned_cookies_keep_their_partition_unless_it_has_no_name() {
        let mut named = listed("news.example", true);
        named["partitionKey"] = json!({"topLevelSite": "https://top.example", "hasCrossSiteAncestor": false});
        assert_eq!(kept(&named).unwrap()["partitionKey"], named["partitionKey"]);
        named["partitionKeyOpaque"] = json!(true);
        assert!(kept(&named).is_none());
    }

    #[test]
    fn the_other_form_swaps_url_and_domain() {
        let by_url = kept(&listed("news.example", true)).unwrap();
        let by_domain = other_form(&by_url).unwrap();
        assert_eq!((by_domain["domain"].clone(), by_domain.get("url")), (json!("news.example"), None));
        let back = other_form(&kept(&listed(".news.example", true)).unwrap()).unwrap();
        assert_eq!((back["url"].clone(), back.get("domain")), (json!("https://news.example/deep"), None));
    }

    #[test]
    fn only_missing_cookies_are_set() {
        let noted = vec![kept(&listed("news.example", true)).unwrap(), kept(&listed(".news.example", true)).unwrap()];
        let there = [listed("news.example", true)];
        let left = missing(noted, &there);
        assert_eq!(left.len(), 1);
        assert_eq!(left[0]["domain"], json!(".news.example"));
    }

    #[test]
    fn a_sealed_note_opens_again_and_shows_no_value() {
        let dir = dir("seal");
        let cookies = vec![json!({"name": "sid", "value": "secret-value-123", "url": "https://news.example/"})];
        write(&dir, "", &cookies).unwrap();
        let raw = std::fs::read(dir.join(FILE)).unwrap();
        assert!(!String::from_utf8_lossy(&raw).contains("secret-value-123"));
        assert!(!dir.join("session.bin.new").exists());
        assert_eq!(read(&dir, "", SystemTime::now()), cookies);
        write(&dir, "", &[]).unwrap();
        assert!(!dir.join(FILE).exists(), "nothing to keep: no file");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_note_older_than_14_days_is_deleted_unread() {
        let dir = dir("old");
        write(&dir, "", &[json!({"name": "sid", "value": "v", "url": "https://news.example/"})]).unwrap();
        assert_eq!(read(&dir, "", SystemTime::now() + Duration::from_secs(13 * 24 * 3600)).len(), 1);
        assert!(read(&dir, "", SystemTime::now() + Duration::from_secs(15 * 24 * 3600)).is_empty());
        assert!(!dir.join(FILE).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_broken_note_is_deleted() {
        let dir = dir("broken");
        std::fs::write(dir.join(FILE), b"not sealed").unwrap();
        assert!(read(&dir, "", SystemTime::now()).is_empty());
        assert!(!dir.join(FILE).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    const WORK: &str = "ducky-work1a";

    #[test]
    fn every_profile_has_a_note_of_its_own() {
        assert_eq!((file("").as_str(), file(WORK).as_str()), (FILE, "session-ducky-work1a.bin"));
        let dir = dir("two");
        let cookie = |value: &str| vec![json!({"name": "sid", "value": value, "url": "https://news.example/"})];
        write(&dir, "", &cookie("alice")).unwrap();
        write(&dir, WORK, &cookie("bob")).unwrap();
        assert_eq!(read(&dir, "", SystemTime::now()), cookie("alice"));
        assert_eq!(read(&dir, WORK, SystemTime::now()), cookie("bob"));
        forget_in(&dir, WORK);
        assert!(read(&dir, WORK, SystemTime::now()).is_empty());
        assert_eq!(read(&dir, "", SystemTime::now()), cookie("alice"));
        write(&dir, WORK, &cookie("bob")).unwrap();
        write(&dir, "", &[]).unwrap();
        assert_eq!(read(&dir, WORK, SystemTime::now()), cookie("bob"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn with_none_to_keep_every_note_goes_and_nothing_else() {
        let dir = dir("all");
        let notes = [FILE, "session.bin.new", "session-ducky-work1a.bin", "session-ducky-work1a.bin.new"];
        let others = ["tidied.json", "profiles.gone", "session-notes.bin"];
        for name in notes.iter().chain(&others) {
            std::fs::write(dir.join(name), b"x").unwrap();
        }
        forget_all(&dir);
        assert!(notes.iter().all(|name| !dir.join(name).exists()));
        assert!(others.iter().all(|name| dir.join(name).exists()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_closed_profile_is_due_again_and_no_other() {
        let went_on = Rc::new(Cell::new(0));
        for profile in ["", WORK] {
            assert!(!is_done(profile, 7));
            let count = Rc::clone(&went_on);
            begin(profile, 7, move || count.set(count.get() + 1));
        }
        restored(WORK);
        assert_eq!(went_on.get(), 1, "the main profile's page still waits");
        restored("");
        assert_eq!(went_on.get(), 2);
        assert!(is_done("", 7) && is_done(WORK, 7));
        assert!(!is_done(WORK, 8), "another browser process");
        closed(WORK);
        assert!(is_done("", 7) && !is_done(WORK, 7));
    }
}
