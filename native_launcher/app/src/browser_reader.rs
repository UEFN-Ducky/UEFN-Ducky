//! Pages the web tools read (`tools_web/browser.rs` in the backend): a real page nobody sees, in
//! the duckies' own profile ([`profiles::DUCKS`]), so it is signed in nowhere as the person and
//! reads none of their sites. It draws under Ducky's own page like any tab an agent works in,
//! without sound, and is on no list of tabs. A page off screen gets no download, pop-up,
//! permission or dialog anyway ([`super::guard`], [`super::downloads`], [`super::popup`]).
//!
//! Every new address, also after a redirect, is looked at before the page goes there ([`holds`]).
//! The page is read once its words stand still. One that asks whether a person is there, or for a
//! login, is given back at once as what it is: nothing here clicks or waits it out. The person
//! opens it with a click ([`show_check`]), in the same profile.
//!
//! A child of `browser_pane.rs`, which holds the panes.

use std::cell::{Cell, RefCell};
use std::time::{Duration, Instant};

use backend::tools_web::browser::{wall, Wall};
use serde_json::{json, Value};
use webview2_com::Microsoft::Web::WebView2::Win32::*;
use webview2_com::{ExecuteScriptCompletedHandler, NavigationCompletedEventHandler, WebResourceRequestedEventHandler};
use windows::core::{w, Interface, HSTRING};
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::WindowsAndMessaging::{KillTimer, SetTimer};

use super::guard::is_allowed_url;
use super::{apply, draw_behind, later, lock, make_host, new_pane, owned, profiles, push, start, url_parts, window_of, with};

pub(super) const READ_TIMER: usize = 5;
/// The window of its pages, in the duckies' profile. No tab of the person's has this name.
pub(super) const WINDOW: &str = "plugin:browser:browser~duckiesread";
/// While the person's logins are locked no profile can be opened: a private page then.
const LOCKED: &str = "plugin:browser:browser~privateduckiesread";
/// `browser.rs` lets no more through; this holds whoever asks.
const MOST: usize = 3;
const TICK_MS: u32 = 250;
/// A page nobody reads goes after this.
const SLEEP: Duration = Duration::from_secs(if cfg!(test) { 2 } else { 60 });
/// The words stood still for this long. A page with few may still be filling itself.
const STILL: Duration = Duration::from_secs(1);
const STILL_EMPTY: Duration = Duration::from_secs(3);
const FEW: usize = 200;
/// A page that answers no script by then is given up.
const GRACE: Duration = Duration::from_secs(3);
/// How long the Browser's window may take to open for the person.
const SHOW_WAIT: Duration = Duration::from_secs(8);

/// What is on the page now. The page itself only when it is short enough to be a check.
const LOOK: &str = "(()=>{const t=document.body?document.body.innerText:'';let h=0;\
for(let i=0,s=Math.max(1,t.length>>12);i<t.length;i+=s)h=(h*31+t.charCodeAt(i))|0;\
return {ready:document.readyState,letters:t.trim().length,mark:t.length+':'+h,\
html:t.length<3000&&document.documentElement?document.documentElement.outerHTML.slice(0,300000):''}})()";
/// The text first: the styles, which are of no use to a reader (the ad blocker's are long), say
/// what shows.
const TAKE: &str = "(()=>{const n=3145728,d=document.documentElement,text=document.body?document.body.innerText.slice(0,n):'';\
document.querySelectorAll('style').forEach(s=>s.remove());\
return {title:document.title,text,html:d?d.outerHTML.slice(0,n):''}})()";
/// How often an address is sent again whose way there was cut off with the one held before it.
const RESENDS: u8 = 3;

struct Job {
    id: String,
    /// Who waits for it. None: it sleeps.
    call: Option<String>,
    ends: Instant,
    /// Where the page may go: (scheme, host, port).
    passed: Vec<(String, String, u16)>,
    /// Where it was held on its way to, and whether it may go there now.
    going: Option<(String, bool)>,
    /// The address held last, and whether WebView2 has ended that way: sent on before that, the
    /// new one ends with it.
    held: (String, bool),
    /// The way it is on, or was last: WebView2's number of it, and the address.
    way: (u64, String),
    resends: u8,
    /// What the site answered (`404`), 0 until then.
    status: i32,
    error: String,
    mark: String,
    since: Instant,
    /// A script's answer is on its way.
    asking: bool,
}

thread_local! {
    static JOBS: RefCell<Vec<Job>> = const { RefCell::new(Vec::new()) };
    static LAST: Cell<u64> = const { Cell::new(0) };
    /// Pages to show the person as soon as the duckies' Browser window is up, and until when.
    static TO_SHOW: RefCell<Vec<(String, Instant)>> = const { RefCell::new(Vec::new()) };
}

/// Never call WebView2 inside it.
fn jobs<R>(f: impl FnOnce(&mut Vec<Job>) -> R) -> R {
    JOBS.with(|j| f(&mut j.borrow_mut()))
}

fn job<R>(id: &str, f: impl FnOnce(&mut Job) -> R) -> Option<R> {
    jobs(|j| j.iter_mut().find(|x| x.id == id).map(f))
}

/// `id` is a page of this file: on no list, and no window hears of it.
pub(super) fn is_reader(id: &str) -> bool {
    let window = super::popup::window_part(id);
    window == WINDOW || window == LOCKED
}

fn closed(why: &str, url: &str, error: &str) -> Value {
    json!({"ok": false, "closed": why, "url": url, "error": error})
}

/// `browser_pane_command("", action, arg)` for `read_ready`, `read` and `show_check`. None:
/// answered later.
pub(super) fn command(call_id: &str, action: &str, arg: Option<&Value>) -> Option<Value> {
    let url = arg.and_then(|a| a["url"].as_str()).unwrap_or_default().trim();
    let ready = window_of("main").is_some() && with(|p| p.account.is_some());
    if !ready {
        return Some(closed("no_window", url, "no window"));
    }
    match action {
        "read_ready" => Some(json!({"ok": true})),
        _ if !is_allowed_url(url, super::super::ui_port()) || url_parts(url).is_none() => Some(closed("failed", url, "unsupported address")),
        "read" => {
            let wait = Duration::from_millis(arg.and_then(|a| a["wait_ms"].as_u64()).unwrap_or(15_000).clamp(1000, 60_000));
            read(call_id, url, wait)
        }
        _ => Some(show_check(url)),
    }
}

fn read(call_id: &str, url: &str, wait: Duration) -> Option<Value> {
    sweep();
    let window = if lock::may_start() { WINDOW } else { LOCKED };
    let now = Instant::now();
    let fresh = |id: String| Job {
        id,
        call: Some(call_id.to_string()),
        ends: now + wait,
        passed: Vec::new(),
        going: None,
        held: Default::default(),
        way: Default::default(),
        resends: 0,
        status: 0,
        error: String::new(),
        mark: String::new(),
        since: now,
        asking: false,
    };
    // One that sleeps, or a new one in the place of one that sleeps in the other window.
    let sleeping = |same: bool| jobs(|j| j.iter().find(|x| x.call.is_none() && owned(window, &x.id) == same).map(|x| x.id.clone()));
    if let Some(id) = sleeping(true) {
        job(&id, |x| *x = fresh(id.clone()));
        let page = with(|p| {
            let x = p.get(&id)?;
            x.refused.clear();
            if !x.ready {
                x.pending_url = url.to_string();
            }
            x.webview.clone().filter(|_| x.ready)
        });
        if let Some(page) = page {
            let _ = unsafe { page.Navigate(&HSTRING::from(url)) };
        }
        wake(&id, wait);
        return None;
    }
    if jobs(|j| j.len()) >= MOST {
        match sleeping(false) {
            Some(other) => drop_page(&other),
            None => return Some(closed("failed", url, "the browser is busy with other pages")),
        }
    }
    let Some(host) = window_of("main").and_then(|(parent, _)| make_host(parent)) else {
        return Some(closed("no_window", url, "no window"));
    };
    let id = format!("{window}::r{}", LAST.replace(LAST.get() + 1));
    let gen = new_pane(&id, "main", window == LOCKED, host);
    with(|p| p.live(&id, gen).map(|x| (x.pending_url, x.visible, x.take_focus) = (url.to_string(), false, false)));
    jobs(|j| j.push(fresh(id.clone())));
    start(&id);
    wake(&id, wait);
    None
}

/// It draws from now on, and [`tick`] looks at it.
fn wake(id: &str, wait: Duration) {
    draw_behind(id, (wait + GRACE).as_secs_f64());
    tick_in(id, TICK_MS);
}

fn tick_in(id: &str, ms: u32) {
    if let Some(host) = with(|p| p.get(id).map(|x| x.host)) {
        unsafe { SetTimer(Some(host), READ_TIMER, ms, None) };
    }
}

/// Jobs whose page went without them (someone else signed in to Ducky) end.
fn sweep() {
    let lost: Vec<String> = jobs(|j| j.iter().map(|x| x.id.clone()).collect::<Vec<_>>()).into_iter().filter(|id| with(|p| p.get(id).is_none())).collect();
    for id in lost {
        answer(&id, closed("failed", "", "the page was closed"));
        jobs(|j| j.retain(|x| x.id != id));
    }
}

/// The page's timer ([`super::host_proc`]).
pub(super) fn tick(id: &str) {
    let Some((reading, ends, since, asking, error)) = job(id, |x| (x.call.is_some(), x.ends, x.since, x.asking, x.error.clone())) else { return };
    let now = Instant::now();
    if !reading {
        return if now >= since + SLEEP { drop_page(id) } else { tick_in(id, TICK_MS * 4) };
    }
    let Some((failed, refused, url, page)) =
        with(|p| p.get(id).map(|x| (x.failed.clone(), x.refused.clone(), x.url.clone(), x.webview.clone().filter(|_| x.ready))))
    else {
        return;
    };
    let blank = url.is_empty() || url == "about:blank";
    if !failed.is_empty() {
        return give_up(id, &failed);
    }
    if blank && refused.starts_with("downloading") {
        return done(id, closed("failed", "", "it is a file, not a page"));
    }
    if blank && !error.is_empty() {
        return done(id, closed("failed", "", &error));
    }
    if now >= ends + GRACE || (now >= ends && blank) {
        return give_up(id, "the page did not open in time");
    }
    tick_in(id, TICK_MS);
    // Held: what is on the page now is not what it goes to.
    if let Some((to, may)) = job(id, |x| x.going.clone()).flatten() {
        let again = may && job(id, |x| x.resends < RESENDS) == Some(true);
        if again {
            job(id, |x| x.resends += 1);
            go(page, &to);
        } else if may {
            job(id, |x| x.going = None);
        }
        return;
    }
    let Some(page) = page.filter(|_| !blank && !asking) else { return };
    let key = id.to_string();
    let call = job(id, |x| {
        x.asking = true;
        x.call.clone()
    });
    run(&page, LOOK, move |seen| {
        // The same reader still waits.
        if job(&key, |x| x.call.clone()) == call {
            job(&key, |x| x.asking = false);
            looked(&key, &seen);
        }
    });
}

fn go(page: Option<ICoreWebView2>, url: &str) {
    if let Some(page) = page {
        let _ = unsafe { page.Navigate(&HSTRING::from(url)) };
    }
}

fn run(page: &ICoreWebView2, script: &str, then: impl FnOnce(Value) + 'static) {
    let mut then = Some(then);
    let handler = ExecuteScriptCompletedHandler::create(Box::new(move |res: windows::core::Result<()>, reply: String| {
        if let Some(then) = then.take() {
            then(res.ok().and_then(|()| serde_json::from_str(&reply).ok()).unwrap_or_default());
        }
        Ok(())
    }));
    let _ = unsafe { page.ExecuteScript(&HSTRING::from(script), &handler) };
}

/// Is a page with `letters` on it finished, whose words haven't changed for `quiet`?
fn stands_still(ready: &str, letters: usize, quiet: Duration) -> bool {
    matches!(ready, "interactive" | "complete") && quiet >= if letters < FEW { STILL_EMPTY } else { STILL }
}

fn looked(id: &str, seen: &Value) {
    let Some((url, page)) = with(|p| p.get(id).map(|x| (x.url.clone(), x.webview.clone()))) else { return };
    let (Some(page), Some(mark)) = (page, seen["mark"].as_str()) else { return };
    let letters = seen["letters"].as_u64().unwrap_or_default() as usize;
    match wall(&url, letters, seen["html"].as_str().unwrap_or_default()) {
        Some(Wall::Human) => return done(id, closed("human_check", &url, "the site asks for a person")),
        Some(Wall::Login) => return done(id, closed("login", &url, "the site wants a login")),
        None => {}
    }
    let Some((quiet, late, status)) = job(id, |x| {
        if x.mark != mark {
            (x.mark, x.since) = (mark.to_string(), Instant::now());
        }
        (x.since.elapsed(), Instant::now() >= x.ends, x.status)
    }) else {
        return;
    };
    if !late && !stands_still(seen["ready"].as_str().unwrap_or_default(), letters, quiet) {
        return;
    }
    if status >= 400 {
        return done(id, closed("failed", &url, &format!("http {status}")));
    }
    if letters == 0 {
        return done(id, closed("failed", &url, "the page is empty"));
    }
    let (key, call) = (id.to_string(), job(id, |x| x.call.clone()).flatten());
    job(id, |x| x.asking = true);
    run(&page, TAKE, move |got| {
        if call != job(&key, |x| x.call.clone()).flatten() {
            return;
        }
        if !got["text"].is_string() {
            return done(&key, closed("failed", &url, "the page could not be read"));
        }
        done(&key, json!({"ok": true, "url": url, "title": got["title"], "text": got["text"], "html": got["html"]}));
    });
}

fn answer(id: &str, value: Value) {
    if let Some(call) = job(id, |x| x.call.take()).flatten() {
        super::super::answer(&call, Ok(value));
    }
}

/// The answer goes out, and the page sleeps, empty and hidden.
fn done(id: &str, value: Value) {
    answer(id, value);
    let key = id.to_string();
    // This may be a reply of the page's own.
    later(move || {
        // Asked for again meanwhile.
        if job(&key, |x| x.call.is_some()) != Some(false) {
            return;
        }
        job(&key, |x| (x.since, x.passed, x.going) = (Instant::now(), Vec::new(), None));
        let page = with(|p| {
            let x = p.get(&key)?;
            x.behind_until = None;
            x.webview.clone()
        });
        if let Some(page) = page {
            let _ = unsafe { page.Navigate(w!("about:blank")) };
        }
        apply(&key);
        tick_in(&key, TICK_MS * 4);
    });
}

/// The page is of no more use: the answer goes out and it closes.
fn give_up(id: &str, why: &str) {
    answer(id, closed("failed", "", why));
    drop_page(id);
}

fn drop_page(id: &str) {
    jobs(|j| j.retain(|x| x.id != id));
    super::close(id);
}

/// A page of this file starts: silent, and what the site answers is noted.
pub(super) unsafe fn watch(id: &str, webview: &ICoreWebView2) -> windows::core::Result<()> {
    if !is_reader(id) {
        return Ok(());
    }
    webview.cast::<ICoreWebView2_8>()?.SetIsMuted(true)?;
    // WebView2 asks the site while [`holds`] still thinks: nothing leaves before the address passed.
    webview.AddWebResourceRequestedFilter(w!("*"), COREWEBVIEW2_WEB_RESOURCE_CONTEXT_DOCUMENT)?;
    let key = id.to_string();
    let requested = WebResourceRequestedEventHandler::create(Box::new(move |_, args: Option<ICoreWebView2WebResourceRequestedEventArgs>| {
        let Some(a) = args else { return Ok(()) };
        let request = a.Request()?;
        let place = url_parts(&super::read_pwstr(|p| request.Uri(p)));
        if place.is_some_and(|place| job(&key, |x| x.passed.contains(&place)) != Some(true)) {
            if let Some(env) = with(|p| p.env.clone()) {
                a.SetResponse(&env.CreateWebResourceResponse(None, 403, w!("Blocked"), w!(""))?)?;
            }
        }
        Ok(())
    }));
    webview.add_WebResourceRequested(&requested, &mut Default::default())?;
    let key = id.to_string();
    let completed = NavigationCompletedEventHandler::create(Box::new(move |_, args: Option<ICoreWebView2NavigationCompletedEventArgs>| {
        let Some(a) = args else { return Ok(()) };
        let (mut status, mut why) = (0i32, COREWEBVIEW2_WEB_ERROR_STATUS::default());
        if let Ok(a2) = a.cast::<ICoreWebView2NavigationCompletedEventArgs2>() {
            let _ = a2.HttpStatusCode(&mut status);
        }
        a.WebErrorStatus(&mut why)?;
        let mut way = 0;
        a.NavigationId(&mut way)?;
        let failed = !super::read_bool(|b| a.IsSuccess(b)) && status == 0;
        let cut_off = [COREWEBVIEW2_WEB_ERROR_STATUS_OPERATION_CANCELED, COREWEBVIEW2_WEB_ERROR_STATUS_CONNECTION_ABORTED].contains(&why);
        let on = job(&key, |x| {
            // Left for another page.
            if x.way.0 != way {
                return None;
            }
            if let Some((to, may)) = x.going.clone() {
                x.held.1 = true;
                return may.then_some(to);
            }
            if status != 0 {
                x.status = status;
            }
            if failed && cut_off && x.way.1 == x.held.0 {
                // The next tick sends it again.
                x.going = Some((x.way.1.clone(), true));
            } else if failed && !cut_off {
                x.error = format!("the site did not answer ({})", why.0);
            }
            None
        });
        if let Some(to) = on.flatten() {
            let key = key.clone();
            later(move || go(with(|p| p.get(&key).and_then(|x| x.webview.clone())), &to));
        }
        Ok(())
    }));
    webview.add_NavigationCompleted(&completed, &mut Default::default())
}

/// A page of this file is about to go to `uri`: true holds it back. It goes there by itself once
/// the address has passed the same checks as every address the web tools open. `way`: WebView2's
/// number of this navigation.
pub(super) fn holds(id: &str, gen: u64, uri: &str, way: u64) -> bool {
    if !is_reader(id) || uri == "about:blank" {
        return false;
    }
    let Some(call) = job(id, |x| x.call.clone()).flatten() else { return true };
    let Some(place) = url_parts(uri) else { return true };
    let may = job(id, |x| {
        let may = x.passed.contains(&place);
        (x.way, x.going) = ((way, uri.to_string()), (!may).then(|| (uri.to_string(), false)));
        if !may {
            x.held = (uri.to_string(), false);
        }
        may
    });
    if may == Some(true) {
        return false;
    }
    let (key, uri, wake) = (id.to_string(), uri.to_string(), super::super::wake_hwnd());
    std::thread::spawn(move || {
        let refused = refuse(&uri);
        super::super::capture::on_ui_from(wake, move || {
            if job(&key, |x| x.call.clone()).flatten().as_deref() != Some(call.as_str()) {
                return;
            }
            if let Some(why) = refused {
                return done(&key, closed("failed", &uri, &why));
            }
            let still = job(&key, |x| {
                x.passed.push(place);
                let to = x.going.as_mut().filter(|(to, _)| *to == uri);
                to.map(|(_, may)| *may = true).is_some() && x.held.1
            });
            if still == Some(true) {
                go(with(|p| p.live(&key, gen).and_then(|x| x.webview.clone())), &uri);
            }
        });
    });
    true
}

#[cfg(not(test))]
fn refuse(url: &str) -> Option<String> {
    backend::tools_web::browser::refuse(url)
}

/// A test's names all lead to its own website: one of them stands for a private address.
#[cfg(test)]
fn refuse(url: &str) -> Option<String> {
    url_parts(url).is_none_or(|(_, host, _)| host == "router.example").then(|| "blocked address".to_string())
}

// --- the person's click -------------------------------------------------------------------------

/// Open `url` in front, in the duckies' own Browser window: the person pressed the button in the
/// chat. What they answer there counts for the next [`read`], which uses the same profile.
fn show_check(url: &str) -> Value {
    let Some((_, Some(page))) = window_of("main") else { return closed("no_window", url, "no window") };
    let window = profiles::DUCKS_WINDOW.strip_prefix("plugin:browser:browser~").unwrap_or_default();
    let open = format!("window.__duckyOpenPluginUiTab&&window.__duckyOpenPluginUiTab('browser','browser',undefined,{{instance:'{window}'}})");
    run(&page, &open, |_| {});
    TO_SHOW.with(|s| s.borrow_mut().push((url.to_string(), Instant::now() + SHOW_WAIT)));
    unsafe { SetTimer(None, 0, TICK_MS, Some(show_due)) };
    json!({"ok": true})
}

unsafe extern "system" fn show_due(_: HWND, _: u32, timer: usize, _: u32) {
    // The window takes tabs once its own page is up, which its first page tells. One that shows no
    // web page never tells: it gets the address at the end of the wait.
    let up = with(|p| p.list.iter().any(|x| owned(profiles::DUCKS_WINDOW, &x.id)));
    let now = Instant::now();
    let due: Vec<_> = TO_SHOW.with(|s| {
        let (due, wait) = std::mem::take(&mut *s.borrow_mut()).into_iter().partition(|(_, until)| up || *until <= now);
        *s.borrow_mut() = wait;
        due
    });
    if TO_SHOW.with(|s| s.borrow().is_empty()) {
        let _ = KillTimer(None, timer);
    }
    for (url, _) in due {
        // Never the name of a tab the window brought back from the last run.
        let ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis());
        let tab = format!("c{ms:x}{}", LAST.replace(LAST.get() + 1));
        push("main", &json!({"type": "browser_tab_command", "pane_id": profiles::DUCKS_WINDOW, "action": "new", "url": url, "tab": tab}));
    }
}

#[cfg(test)]
pub(super) fn pages() -> usize {
    jobs(|j| j.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_page_is_read_once_its_words_stand_still() {
        let (half, one, three) = (Duration::from_millis(500), Duration::from_secs(1), Duration::from_secs(3));
        assert!(!stands_still("loading", 5000, three));
        assert!(!stands_still("complete", 5000, half));
        assert!(stands_still("complete", 5000, one));
        assert!(stands_still("interactive", 5000, one), "a picture that never comes holds nothing up");
        assert!(!stands_still("complete", 20, one), "a page that says Loading");
        assert!(stands_still("complete", 20, three));
    }

    #[test]
    fn its_pages_are_the_duckies_and_never_the_persons() {
        assert_eq!(profiles::of(&format!("{WINDOW}::r1")), profiles::DUCKS);
        assert!(!super::super::kept(&format!("{WINDOW}::r1"), "").private);
        assert!(super::super::kept(&format!("{LOCKED}::r1"), "").private);
        assert!(is_reader(&format!("{WINDOW}::r1")) && is_reader(&format!("{LOCKED}::r2")));
        for persons in ["plugin:browser:browser::t1", "plugin:browser:browser~duckies::t1", "plugin:browser:browser~private12::t1"] {
            assert!(!is_reader(persons), "{persons}");
        }
    }

    #[test]
    fn no_window_is_said_at_once() {
        for action in ["read_ready", "read", "show_check"] {
            let answer = command("t", action, Some(&json!({"url": "https://example.com/"}))).unwrap();
            assert_eq!(answer["closed"], json!("no_window"), "{action}");
        }
    }
}
