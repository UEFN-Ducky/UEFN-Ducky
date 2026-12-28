//! Windows a page opens ("Sign in with …", `target=_blank`, middle clicks). In a window whose
//! page shows them ([`can_adopt`]) the new window becomes a page tab of its own and stays the
//! opener's `window.opener`: a sign-in reports back to its page and closes itself. Until Dec 2026
//! every such window was cancelled and its address opened as an unrelated tab, so a sign-in in a
//! popup never finished. Elsewhere the address still goes to the page as before. A window that is
//! an ad never opens; one that opened empty closes when it turns into an ad ([`became_an_ad`]) or was
//! only for a file ([`has_a_file`]).

use std::cell::RefCell;
use std::collections::hash_map::RandomState;
use std::collections::{HashMap, HashSet};
use std::hash::BuildHasher;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use webview2_com::Microsoft::Web::WebView2::Win32::*;
use webview2_com::{NewWindowRequestedEventHandler, WindowCloseRequestedEventHandler};

use super::{read_bool, read_pwstr, with, Pane};

/// A page opens at most one window a second: a bad page can't bury the person in tabs.
const GAP: Duration = Duration::from_secs(1);
/// ... and has at most this many of its windows open at once.
const MAX_OPEN: usize = 5;
const REFUSED: &str = "a popup";

#[derive(Default)]
struct Popups {
    /// Windows (`plugin:browser:browser`) whose page shows the windows a page opens as tabs.
    windows: HashSet<String>,
    /// By opener pane id.
    openers: HashMap<String, Opener>,
    #[cfg(test)]
    sent: Vec<Value>,
}

#[derive(Default)]
struct Opener {
    last: Option<Instant>,
    /// Pane ids of the windows it opened (some may be closed by now).
    kids: Vec<String>,
}

thread_local! {
    static POPUPS: RefCell<Popups> = RefCell::default();
}

fn popups<R>(f: impl FnOnce(&mut Popups) -> R) -> R {
    POPUPS.with(|p| f(&mut p.borrow_mut()))
}

/// The window part of a pane id: `<window>::<tab>`.
pub(super) fn window_part(pane_id: &str) -> &str {
    pane_id.split_once("::").map_or(pane_id, |(window, _)| window)
}

/// Is a new window refused? Only the person's own click on a page they can see opens one.
pub(super) fn refused(shown: bool, by_person: bool, since_last: Option<Duration>, still_open: usize) -> bool {
    !shown || !by_person || since_last.is_some_and(|gap| gap < GAP) || still_open >= MAX_OPEN
}

/// The page of this pane's window opens the windows its pages make as tabs of their own.
pub(super) fn can_adopt(pane_id: &str) -> Value {
    if pane_id.is_empty() {
        return json!({"ok": false, "error": "pane_id required"});
    }
    let window = window_part(pane_id).to_string();
    popups(|p| p.windows.insert(window));
    json!({"ok": true})
}

/// Hook the windows a pane's page opens and asks to close.
pub(super) unsafe fn watch(id: &str, gen: u64, webview: &ICoreWebView2) -> windows::core::Result<()> {
    let mut token = Default::default();
    let key = id.to_string();
    let asked = NewWindowRequestedEventHandler::create(Box::new(
        move |_, args: Option<ICoreWebView2NewWindowRequestedEventArgs>| {
            let Some(a) = args else { return Ok(()) };
            // Never a window of WebView2's own: it would have none of the pane's guards.
            a.SetHandled(true)?;
            on_new_window(&key, gen, a);
            Ok(())
        },
    ));
    webview.add_NewWindowRequested(&asked, &mut token)?;
    let key = id.to_string();
    let closing = WindowCloseRequestedEventHandler::create(Box::new(move |_, _| {
        close_window(&key, gen);
        Ok(())
    }));
    webview.add_WindowCloseRequested(&closing, &mut token)?;
    Ok(())
}

/// The page tab of a window that is over goes, or an extension's window.
pub(super) fn close_window(id: &str, gen: u64) {
    if let Some(wid) = with(|p| p.live(id, gen).map(|x| x.wid.clone())) {
        tell(&wid, &json!({"type": "browser_pane_close_window", "pane_id": id}));
    }
}

/// Where a pane that keeps to its own pages (an extension's) goes opens as a page tab: a link the
/// person clicked, and what the page does by itself, which WebView2 calls the person's too. So at
/// most one a [`GAP`] here as well.
pub(super) fn as_tab(id: &str, gen: u64, url: &str) {
    let Some(wid) = with(|p| p.live(id, gen).map(|x| x.wid.clone())) else { return };
    let now = Instant::now();
    let last = popups(|p| p.openers.entry(id.to_string()).or_default().last.replace(now));
    if last.is_none_or(|t| now - t >= GAP) {
        tell(&wid, &json!({"type": "browser_pane_new_window", "pane_id": id, "url": url}));
    }
}

fn is_blank(words: &str) -> bool {
    words.is_empty() || words == "about:blank"
}

/// A window a page opened that hasn't gone anywhere yet.
fn is_new(x: &Pane) -> bool {
    !x.opened_by.is_empty() && is_blank(&x.url)
}

/// `id` is a window a page opened, nothing is on it yet, and `uri`, where it goes now, is an ad:
/// then it closes.
pub(super) fn became_an_ad(id: &str, gen: u64, uri: &str) -> bool {
    let from = with(|p| p.live(id, gen).filter(|x| is_new(x)).map(|x| x.opened_by.clone()));
    let ad = from.is_some_and(|from| super::shield::is_ad_window(uri, &from));
    if ad {
        close_window(id, gen);
    }
    ad
}

/// Did the person's click just open `id`, and its tab has no place yet?
pub(super) fn is_coming(id: &str, gen: u64) -> bool {
    with(|p| p.live(id, gen).is_some_and(|x| is_new(x) && x.last_size == (0, 0)))
}

/// A file comes from `id`. A window that has nothing else on it closes, as in every browser.
pub(super) fn has_a_file(id: &str, gen: u64) {
    if with(|p| p.live(id, gen).is_some_and(|x| is_new(x) && is_blank(&x.title))) {
        close_window(id, gen);
    }
}

/// What a new window needs to know of its opener.
struct Seen {
    wid: String,
    url: String,
    private: bool,
    shown: bool,
}

fn on_new_window(opener: &str, gen: u64, args: ICoreWebView2NewWindowRequestedEventArgs) {
    let uri = read_pwstr(|p| unsafe { args.Uri(p) });
    // Sign-ins often open an empty window first and send it somewhere after.
    let uri = if uri.is_empty() { "about:blank".to_string() } else { uri };
    // An extension opens another page of its own: a page tab of the same kind.
    let own = with(|p| p.live(opener, gen).map(|x| x.extension.clone())).unwrap_or_default();
    if let Some(address) = super::extension_window::as_address(&own, &uri) {
        return as_tab(opener, gen, &address);
    }
    if !super::guard::is_allowed_url(&uri, super::super::ui_port()) {
        return;
    }
    let seen = with(|p| p.live(opener, gen).map(|x| Seen { wid: x.wid.clone(), url: x.url.clone(), private: x.private, shown: x.shown() }));
    let Some(seen) = seen else { return };
    if super::shield::is_ad_window(&uri, &seen.url) {
        return;
    }
    let by_person = read_bool(|b| unsafe { args.IsUserInitiated(b) });
    let now = Instant::now();
    let (last, kids) = popups(|p| {
        let o = p.openers.entry(opener.to_string()).or_default();
        (o.last, std::mem::take(&mut o.kids))
    });
    let alive: Vec<String> = with(|p| kids.into_iter().filter(|k| p.get(k).is_some()).collect());
    let no = refused(seen.shown, by_person, last.map(|t| now - t), alive.len());
    popups(|p| {
        let o = p.openers.entry(opener.to_string()).or_default();
        o.kids = alive;
        if !no {
            o.last = Some(now);
        }
    });
    if no {
        with(|p| p.live(opener, gen).map(|x| x.refused = REFUSED.into()));
        super::push_state(opener);
        return;
    }
    if !popups(|p| p.windows.contains(window_part(opener))) {
        tell(&seen.wid, &json!({"type": "browser_pane_new_window", "pane_id": opener, "url": uri}));
        return;
    }
    adopt(opener, &seen, uri, args);
}

/// The new window becomes a pane in the opener's window, with the opener's kind of logins.
fn adopt(opener: &str, seen: &Seen, uri: String, args: ICoreWebView2NewWindowRequestedEventArgs) {
    let Ok(deferral) = (unsafe { args.GetDeferral() }) else { return };
    let env = with(|p| p.env.clone());
    let host = env.as_ref().and_then(|_| super::super::window_of(&seen.wid)).and_then(|(parent, _)| super::make_host(parent));
    let (Some(env), Some(host)) = (env, host) else {
        let _ = unsafe { deferral.Complete() };
        return;
    };
    let id = new_id(window_part(opener));
    let profile = super::profiles::of(&id);
    let gen = super::new_pane(&id, &seen.wid, seen.private, host);
    with(|p| p.live(&id, gen).map(|x| x.opened_by = seen.url.clone()));
    popups(|p| p.openers.entry(opener.to_string()).or_default().kids.push(id.clone()));
    let job = Adoption { opener: opener.to_string(), id: id.clone(), gen, wid: seen.wid.clone(), uri, args, deferral: deferral.clone() };
    if super::environment::make_controller(&env, host, seen.private, &profile, move |ctrl| job.finish(ctrl)).is_err() {
        give_up(&id, &deferral);
    }
}

/// Everything the browser's answer needs: the event's arguments and its deferral outlive the
/// handler that got them.
struct Adoption {
    opener: String,
    id: String,
    gen: u64,
    wid: String,
    uri: String,
    args: ICoreWebView2NewWindowRequestedEventArgs,
    deferral: ICoreWebView2Deferral,
}

impl Adoption {
    fn finish(self, ctrl: Option<ICoreWebView2Controller>) {
        // Every guard is on before the window's first byte: the browser fills it only once
        // the deferral completes.
        let page = ctrl.and_then(|c| super::attach(&self.id, self.gen, c));
        let set = page.is_some_and(|w| unsafe { self.args.SetNewWindow(&w) }.is_ok());
        if !set {
            return give_up(&self.id, &self.deferral);
        }
        super::page_ready(&self.id, self.gen);
        let event = json!({"type": "browser_pane_new_window", "pane_id": self.opener, "url": self.uri, "adopted": self.id});
        tell(&self.wid, &event);
        let _ = unsafe { self.deferral.Complete() };
    }
}

/// No window opens after all.
fn give_up(id: &str, deferral: &ICoreWebView2Deferral) {
    super::close(id);
    let _ = unsafe { deferral.Complete() };
}

/// `<window>::p<8 hex>`, not taken by an open pane.
fn new_id(window: &str) -> String {
    let seed = Instant::now();
    loop {
        let n = RandomState::new().hash_one((window, seed)) as u32;
        let id = format!("{window}::p{n:08x}");
        if with(|p| p.get(&id).is_none()) {
            return id;
        }
    }
}

fn tell(wid: &str, event: &Value) {
    #[cfg(test)]
    popups(|p| p.sent.push(event.clone()));
    super::push(wid, event);
}

/// The events sent to pages so far (a test has no page to see them).
#[cfg(test)]
pub(super) fn sent() -> Vec<Value> {
    popups(|p| p.sent.clone())
}

/// Forget every window, opener and event: tests share one thread.
#[cfg(test)]
pub(super) fn reset() {
    popups(|p| *p = Popups::default());
}

#[cfg(test)]
mod tests {
    use super::*;

    const SEC: Duration = Duration::from_secs(1);

    #[test]
    fn only_the_persons_click_on_a_page_on_screen_opens_a_window() {
        assert!(!refused(true, true, None, 0));
        assert!(refused(false, true, None, 0), "a page off screen");
        assert!(refused(true, false, None, 0), "not the person's click");
    }

    #[test]
    fn a_page_opens_one_window_a_second_and_five_at_most() {
        assert!(refused(true, true, Some(Duration::from_millis(400)), 0));
        assert!(!refused(true, true, Some(SEC), 0));
        assert!(!refused(true, true, Some(SEC * 3), 4));
        assert!(refused(true, true, Some(SEC * 3), 5));
    }

    #[test]
    fn the_window_is_the_id_up_to_its_tab() {
        assert_eq!(window_part("plugin:browser:browser::t1"), "plugin:browser:browser");
        assert_eq!(window_part("plugin:browser:browser::p0a1b2c3d"), "plugin:browser:browser");
        assert_eq!(window_part("plugin:browser:browser~private2::t4"), "plugin:browser:browser~private2");
        assert_eq!(window_part("a::b::c"), "a");
        assert_eq!(window_part("main"), "main");
    }

    #[test]
    fn a_new_window_gets_a_tab_id_in_its_openers_window() {
        let id = new_id("plugin:browser:browser");
        let hex = id.strip_prefix("plugin:browser:browser::p").unwrap();
        assert_eq!(hex.len(), 8, "{id}");
        assert!(hex.chars().all(|c| c.is_ascii_hexdigit()), "{id}");
        assert_eq!(window_part(&id), "plugin:browser:browser");
    }

    #[test]
    fn a_window_that_opened_empty_and_goes_to_an_ad_closes() {
        reset();
        let ad = "https://www.popads.net/x";
        let id = "plugin:browser:browser::p1";
        let gen = super::super::new_pane(id, "main", false, Default::default());
        let page = |f: fn(&mut super::super::Pane)| with(|p| p.live(id, gen).map(f));
        assert!(!became_an_ad(id, gen, ad), "a tab the person opened");
        page(|x| x.opened_by = "https://news.example/".into());
        assert!(!became_an_ad(id, gen, "https://shop.example/"));
        assert_eq!(sent(), Vec::<Value>::new());
        page(|x| x.url = "about:blank".into());
        assert!(became_an_ad(id, gen, ad));
        assert_eq!(sent(), [json!({"type": "browser_pane_close_window", "pane_id": id})]);
        page(|x| x.url = "https://shop.example/".into());
        assert!(!became_an_ad(id, gen, ad), "the person is on a page there already");
        with(|p| p.list.clear());
        reset();
    }

    #[test]
    fn a_window_that_was_only_for_a_file_closes() {
        reset();
        let id = "plugin:browser:browser::p1";
        let gen = super::super::new_pane(id, "main", false, Default::default());
        let page = |f: fn(&mut Pane)| with(|p| p.live(id, gen).map(f));
        has_a_file(id, gen);
        assert!(!is_coming(id, gen) && sent().is_empty(), "a tab the person opened stays");
        page(|x| x.opened_by = "https://news.example/".into());
        assert!(is_coming(id, gen), "its file may come before its tab is placed");
        page(|x| x.last_size = (800, 600));
        assert!(!is_coming(id, gen), "from now on it must be on screen");
        page(|x| (x.url, x.title) = ("about:blank".into(), "Your file is on its way".into()));
        has_a_file(id, gen);
        assert!(sent().is_empty(), "its page wrote something on it");
        page(|x| x.title = "about:blank".into());
        has_a_file(id, gen);
        assert_eq!(sent(), [json!({"type": "browser_pane_close_window", "pane_id": id})]);
        with(|p| p.list.clear());
        reset();
    }

    #[test]
    fn a_window_that_can_adopt_is_remembered() {
        reset();
        assert_eq!(can_adopt("plugin:browser:browser::t1"), json!({"ok": true}));
        assert!(popups(|p| p.windows.contains("plugin:browser:browser")));
        assert!(!popups(|p| p.windows.contains("plugin:maps:map")));
        assert_eq!(can_adopt("")["ok"], json!(false));
        reset();
    }
}
