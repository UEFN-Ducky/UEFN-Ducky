//! Cookies without an end date, kept across restarts. Every browser drops them when it closes,
//! so a site without "remember me" signed people out at each Ducky start; Chrome's "Continue
//! where you left off" keeps them, and its flag does nothing in WebView2.
//!
//! They are noted, sealed for this Windows user, in `session.bin` beside the profile a moment
//! after a page changed ([`changed`]), and set again before the first page of the next browser
//! shows ([`before_first_page`]). Never those of account and payment pages, never a private
//! page's, and none at all when the person chose `lasting`.
//!
//! A child of `browser_pane.rs`, which holds the panes.

use std::cell::{Cell, RefCell};
use std::collections::HashSet;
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
use super::{later, with, Pane};

pub(super) const FILE: &str = "session.bin";
const TEMP: &str = "session.bin.new";
/// The second secret of the seal: no other sealed Ducky file opens as this one.
const ENTROPY: &[u8] = b"browser-session";
/// A sign-in nobody used for this long is not brought back.
const MAX_AGE: Duration = Duration::from_secs(14 * 24 * 3600);
/// Pages change cookies in bursts (a sign-in sets several): one note after the last.
const NOTE_AFTER_MS: u32 = if cfg!(test) { 300 } else { 10_000 };
/// What a cookie to set again keeps of the cookie as the browser listed it.
const FIELDS: &[&str] = &["name", "value", "path", "secure", "httpOnly", "sameSite", "priority", "sourceScheme", "sourcePort", "partitionKey"];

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

/// A cookie of `Storage.getCookies` as `Storage.setCookies` takes it again, when it is one to
/// keep: no end date, not in a partition nobody can name, not of an account or payment page.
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

/// Note `cookies` in `dir`, sealed; none: no file.
fn write(dir: &Path, cookies: &[Value]) -> std::io::Result<()> {
    if cookies.is_empty() {
        return remove(dir);
    }
    let body = json!({"noted": unix(SystemTime::now()), "cookies": cookies}).to_string();
    let sealed = seal::protect(body.as_bytes(), Some(ENTROPY)).map_err(|_| std::io::Error::other("sealing failed"))?;
    // Never half a file: a Ducky killed while writing, or a power cut, leaves the last whole one.
    let mut file = std::fs::File::create(dir.join(TEMP))?;
    file.write_all(&sealed)?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(dir.join(TEMP), dir.join(FILE))
}

fn remove(dir: &Path) -> std::io::Result<()> {
    let _ = std::fs::remove_file(dir.join(TEMP));
    match std::fs::remove_file(dir.join(FILE)) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// The cookies noted in `dir`, as of `now`. A file too old goes unread.
fn read(dir: &Path, now: SystemTime) -> Vec<Value> {
    let path = dir.join(FILE);
    let Ok(changed) = std::fs::metadata(&path).and_then(|m| m.modified()) else { return Vec::new() };
    let old = |at: SystemTime| now.duration_since(at).is_ok_and(|age| age > MAX_AGE);
    if old(changed) {
        let _ = remove(dir);
        return Vec::new();
    }
    let opened = std::fs::read(&path).ok().and_then(|raw| seal::unprotect(&raw, Some(ENTROPY)).ok());
    let Some(body) = opened.and_then(|b| serde_json::from_slice::<Value>(&b).ok()) else {
        let _ = remove(dir); // another user's, or broken: of no use to anybody
        return Vec::new();
    };
    let noted = UNIX_EPOCH + Duration::from_secs(body["noted"].as_u64().unwrap_or(0));
    if old(noted) {
        let _ = remove(dir);
        return Vec::new();
    }
    body["cookies"].as_array().cloned().unwrap_or_default()
}

/// The saved logins are gone: their session cookies too.
pub(super) fn forget() {
    if let Some(dir) = profile_dir() {
        forget_in(&dir);
    }
}

/// [`forget`] for the profile in `dir`.
pub(super) fn forget_in(dir: &Path) {
    let _ = remove(dir);
}

thread_local! {
    /// The one timer of [`changed`], while it runs.
    static TIMER: Cell<usize> = const { Cell::new(0) };
    static RESTORE: RefCell<Restore> = RefCell::default();
}

/// [`before_first_page`] of the browser running now.
#[derive(Default)]
struct Restore {
    /// The browser process it was done for.
    done_for: Option<u32>,
    busy: bool,
    /// What waits for it to end.
    waiting: Vec<Box<dyn FnOnce()>>,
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

/// Note the cookies to keep, then `then`. With no saved page open there is nothing new: what was
/// noted stays, also when Ducky ends without the Browser having been opened. A page whose window
/// is gone answers nothing any more.
pub(super) fn note_then(then: impl FnOnce() + 'static) {
    let answers = |x: &Pane| x.ready && !x.private && unsafe { IsWindow(Some(x.host)) }.as_bool();
    match with(|p| p.list.iter().find(|x| answers(x)).and_then(|x| x.webview.clone())) {
        Some(page) => note_through(&page, then),
        None => then(),
    }
}

/// [`note_then`] through `page`, a saved one: the last page while it closes. `then` may close it:
/// it never runs inside the page's own reply.
pub(super) fn note_through(page: &ICoreWebView2, then: impl FnOnce() + 'static) {
    note(page, move || later(then));
}

fn note(page: &ICoreWebView2, then: impl FnOnce() + 'static) {
    if !with(|p| p.keep_session) {
        forget();
        return then();
    }
    // Noted while the last ones are still being set, half of them would be lost.
    if RESTORE.with(|r| r.borrow().busy) {
        let page = page.clone();
        return RESTORE.with(|r| r.borrow_mut().waiting.push(Box::new(move || note(&page, then))));
    }
    let Some(dir) = profile_dir() else { return then() };
    ask(page, "Storage.getCookies", json!({}), move |reply| {
        if let Some(list) = reply.as_ref().and_then(|r| r["cookies"].as_array()) {
            let keep: Vec<Value> = list.iter().filter_map(kept).collect();
            if write(&dir, &keep).is_err() {
                eprintln!("[browser] could not note the session cookies");
            }
        }
        then();
    });
}

/// Set the noted cookies the browser of `page` doesn't have yet, then `then`. Once per browser
/// process: a later call only waits for the first.
pub(super) fn before_first_page(page: &ICoreWebView2, then: impl FnOnce() + 'static) {
    let mut pid = 0u32;
    let _ = unsafe { page.BrowserProcessId(&mut pid) };
    let (done, busy) = RESTORE.with(|r| {
        let r = r.borrow();
        (r.done_for == Some(pid), r.busy)
    });
    if done && !busy {
        return then();
    }
    RESTORE.with(|r| {
        let mut r = r.borrow_mut();
        r.waiting.push(Box::new(then));
        (r.done_for, r.busy) = (Some(pid), true);
    });
    if !busy {
        restore(page);
    }
}

fn restore(page: &ICoreWebView2) {
    let keep = with(|p| p.keep_session);
    let dir = profile_dir();
    let noted = match (&dir, keep) {
        (Some(dir), true) => read(dir, SystemTime::now()),
        _ => {
            forget();
            Vec::new()
        }
    };
    if noted.is_empty() {
        return restored();
    }
    let on = page.clone();
    ask(page, "Storage.getCookies", json!({}), move |reply| {
        let Some(there) = reply.as_ref().and_then(|r| r["cookies"].as_array()).cloned() else { return restored() };
        let to_set = missing(noted, &there);
        if to_set.is_empty() {
            return restored();
        }
        // All in one call: the first page waits for this. One the browser refuses refuses the
        // whole list; then each goes alone.
        let page = on.clone();
        ask(&on, "Storage.setCookies", json!({"cookies": to_set}), move |reply| {
            if reply.is_some() { restored() } else { one_by_one(&page, to_set) }
        });
    });
}

fn one_by_one(page: &ICoreWebView2, cookies: Vec<Value>) {
    let left = Rc::new(Cell::new(cookies.len()));
    for cookie in cookies {
        let left = Rc::clone(&left);
        set(page, cookie, true, move || {
            left.set(left.get() - 1);
            if left.get() == 0 {
                restored();
            }
        });
    }
}

fn set(page: &ICoreWebView2, cookie: Value, retry: bool, done: impl FnOnce() + 'static) {
    let again = page.clone();
    let tried = cookie.clone();
    ask(page, "Storage.setCookies", json!({"cookies": [cookie]}), move |reply| {
        match other_form(&tried).filter(|_| reply.is_none() && retry) {
            Some(other) => set(&again, other, false, done),
            None => done(),
        }
    });
}

/// Every page waiting for the cookies may go on.
fn restored() {
    let waiting = RESTORE.with(|r| {
        let mut r = r.borrow_mut();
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
        write(&dir, &cookies).unwrap();
        let raw = std::fs::read(dir.join(FILE)).unwrap();
        assert!(!String::from_utf8_lossy(&raw).contains("secret-value-123"));
        assert!(!dir.join(TEMP).exists());
        assert_eq!(read(&dir, SystemTime::now()), cookies);
        write(&dir, &[]).unwrap();
        assert!(!dir.join(FILE).exists(), "nothing to keep: no file");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_note_older_than_14_days_is_deleted_unread() {
        let dir = dir("old");
        write(&dir, &[json!({"name": "sid", "value": "v", "url": "https://news.example/"})]).unwrap();
        assert_eq!(read(&dir, SystemTime::now() + Duration::from_secs(13 * 24 * 3600)).len(), 1);
        assert!(read(&dir, SystemTime::now() + Duration::from_secs(15 * 24 * 3600)).is_empty());
        assert!(!dir.join(FILE).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_broken_note_is_deleted() {
        let dir = dir("broken");
        std::fs::write(dir.join(FILE), b"not sealed").unwrap();
        assert!(read(&dir, SystemTime::now()).is_empty());
        assert!(!dir.join(FILE).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
