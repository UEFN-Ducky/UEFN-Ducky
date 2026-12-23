//! Keeps ads, trackers and tracking out of the Browser's pages. Saved pages get it from rules
//! inside the browser: an extension of ours ([`prepare`], [`set_off`]) with the block list and
//! the sites the person turned the blocker off for (the shield button). Private pages and a
//! browser that refused the extension get the basic way: every request passes [`watch`]'s
//! handler ([`BLOCKLIST`], never [`NEVER_BLOCK`]).
//!
//! A child of `browser_pane.rs`, which holds the panes.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::OnceLock;

use serde_json::{json, Value};
use webview2_com::Microsoft::Web::WebView2::Win32::*;
use webview2_com::{
    BrowserExtensionEnableCompletedHandler, BrowserExtensionRemoveCompletedHandler, ProfileAddBrowserExtensionCompletedHandler,
    ProfileGetBrowserExtensionsCompletedHandler, WebResourceRequestedEventHandler,
};
use windows::core::{w, Interface, HSTRING};

use super::{read_bool, read_pwstr, url_parts, with};

/// Ad, tracker and malvertising hosts, one per line (`#` comments); subdomains are blocked too.
const BLOCKLIST: &str = include_str!("browser_blocklist.txt");
/// The extension: its manifest (`{hash}` becomes the folder's) and its block rules.
const MANIFEST: &str = include_str!("browser_shield/manifest.json");
const RULES: &str = include_str!("browser_shield/rules.json");
/// Under the app data folder, one folder per content: a browser that has ours is known by name.
const FOLDER: &str = "browser_shield";
/// What may be in one: our three files, and the browser's own index of the rules.
const IN_FOLDER: &[&str] = &["manifest.json", "rules.json", "off.json", "_metadata"];
const NAME: &str = "Ducky shield";
/// Never blocked, whatever the list says: video, sign-in and the bot checks sites need.
const NEVER_BLOCK: &[&str] = &[
    "youtube.com", "youtu.be", "youtube-nocookie.com", "googlevideo.com", "ytimg.com", "ggpht.com",
    "accounts.google.com", "gstatic.com", "recaptcha.net", "challenges.cloudflare.com", "hcaptcha.com",
];
/// Query keys that only track the click (cut from page addresses), besides every `utm_*`.
const TRACKING_PARAMS: &[&str] = &[
    "fbclid", "gclid", "dclid", "gbraid", "wbraid", "msclkid", "yclid", "twclid", "ttclid", "igshid",
    "mc_cid", "mc_eid", "_hsenc", "_hsmi", "mkt_tok", "oly_enc_id", "oly_anon_id", "vero_id",
];

/// WebView2 before this major version doesn't check websites that call programs on this PC
/// (`FLAGS` in `browser_env.rs`): the blocker refuses those requests itself.
const CHECKS_LOCAL_SINCE: u32 = 159;

/// `host` is this PC or its own network, written as an address or `localhost`.
fn is_local(host: &str) -> bool {
    match host.parse::<IpAddr>() {
        Ok(IpAddr::V4(ip)) => ip.is_loopback() || ip.is_private() || ip.is_link_local() || ip.is_unspecified(),
        Ok(IpAddr::V6(ip)) => ip.is_loopback() || ip.is_unspecified() || ip.is_unique_local() || ip.is_unicast_link_local(),
        Err(_) => host == "localhost" || host.ends_with(".localhost"),
    }
}

/// `host` and every domain above it (`a.b.com`, `b.com`, `com`).
fn suffixes(host: &str) -> impl Iterator<Item = &str> {
    std::iter::successors(Some(host), |h| h.split_once('.').map(|(_, rest)| rest))
}

/// A request to `host` is an ad or a tracker: it is on [`BLOCKLIST`] (itself or a domain
/// above it) and nothing on [`NEVER_BLOCK`] covers it.
fn blocked_host(host: &str) -> bool {
    static LIST: OnceLock<HashSet<&'static str>> = OnceLock::new();
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    if host.is_empty() || suffixes(&host).any(|h| NEVER_BLOCK.contains(&h)) {
        return false;
    }
    let list = LIST.get_or_init(|| {
        BLOCKLIST.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')).collect()
    });
    let listed = suffixes(&host).any(|h| list.contains(h));
    listed
}

/// The page at `page_url` is on a site the person turned the blocker off for.
fn site_off(page_url: &str, off: &HashSet<String>) -> bool {
    let host = url_parts(page_url).map(|(_, h, _)| h).unwrap_or_default();
    let on_list = !host.is_empty() && suffixes(&host).any(|h| off.contains(h));
    on_list
}

/// The `shield` command's `{off: [hosts]}`: bare lowercase hosts, no `www.`, at most 500.
pub(super) fn shield_hosts(arg: Option<&Value>) -> HashSet<String> {
    let list = arg.and_then(|a| a.get("off")).and_then(Value::as_array);
    list.into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(|h| h.trim().trim_end_matches('.').to_ascii_lowercase())
        .map(|h| h.strip_prefix("www.").map(str::to_string).unwrap_or(h))
        .filter(|h| !h.is_empty() && !h.contains(['/', ':', ' ']))
        .take(500)
        .collect()
}

/// `url` without its tracking parameters, or None when it has none.
pub(super) fn clean_tracking(url: &str) -> Option<String> {
    let (head, frag) = url.split_once('#').map_or((url, None), |(h, f)| (h, Some(f)));
    let (base, query) = head.split_once('?')?;
    let tracking = |kv: &&str| {
        let key = kv.split('=').next().unwrap_or("").to_ascii_lowercase();
        key.starts_with("utm_") || TRACKING_PARAMS.contains(&key.as_str())
    };
    if !query.split('&').any(|kv| tracking(&kv)) {
        return None;
    }
    let kept: Vec<&str> = query.split('&').filter(|kv| !tracking(kv)).collect();
    let mut out = base.to_string();
    if !kept.is_empty() {
        out = format!("{out}?{}", kept.join("&"));
    }
    if let Some(f) = frag {
        out = format!("{out}#{f}");
    }
    Some(out)
}

// --- What the shield does for a page, free of WebView2 --------------------------------------

/// What waits for [`in_folder`]: it gets the extension's name and folder.
type OnFolder = Box<dyn FnOnce(Result<(String, PathBuf), String>)>;

/// The window thread's view of the extension.
#[derive(Default)]
struct State {
    /// Sites the blocker is off for (the shield button), also before any page opened.
    off: HashSet<String>,
    /// Browser processes whose profile has our extension, with the rules of now.
    ready: HashSet<u32>,
    /// The browser refused the extension: every saved page is guarded the basic way.
    failed: bool,
    /// By ticket.
    waiting: HashMap<u64, OnFolder>,
    next: u64,
}

thread_local! {
    static STATE: RefCell<State> = RefCell::default();
}

fn state<R>(f: impl FnOnce(&mut State) -> R) -> R {
    STATE.with(|s| f(&mut s.borrow_mut()))
}

/// `on`, `off` (the site is on the person's list) or `basic` (every request asks [`watch`]).
fn mode_of(basic: bool, off: &HashSet<String>, page_url: &str) -> &'static str {
    match (basic, site_off(page_url, off)) {
        (true, _) => "basic",
        (false, true) => "off",
        (false, false) => "on",
    }
}

/// The page state's `shield`.
pub(super) fn mode(private: bool, page_url: &str) -> &'static str {
    state(|s| mode_of(private || s.failed, &s.off, page_url))
}

/// The browser cuts tracking parameters itself: no page has to be loaded again without them.
pub(super) fn cleans_itself(private: bool) -> bool {
    !private && !state(|s| s.failed)
}

// --- The extension's folder -------------------------------------------------------------------

/// `off.json`: every request of a frame on one of `hosts` (or below it) is let through.
fn off_rules(hosts: &HashSet<String>) -> String {
    let mut list: Vec<&String> = hosts.iter().collect();
    list.sort();
    if list.is_empty() {
        return "[]".into();
    }
    let rule = json!({
        "id": 1,
        "priority": 3,
        "action": {"type": "allowAllRequests"},
        "condition": {"requestDomains": list, "resourceTypes": ["main_frame", "sub_frame"]},
    });
    json!([rule]).to_string()
}

fn fnv(mut hash: u64, text: &str) -> u64 {
    for byte in text.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

/// The same on every run and every PC, so a profile that already has these rules is known.
fn content_hash(off_json: &str) -> String {
    static BASE: OnceLock<u64> = OnceLock::new();
    let base = *BASE.get_or_init(|| fnv(fnv(0xcbf2_9ce4_8422_2325, MANIFEST), RULES));
    format!("{:016x}", fnv(base, off_json))
}

fn extension_name(hash: &str) -> String {
    format!("{NAME} {hash}")
}

/// Where the extension's folders are.
pub(super) fn root() -> PathBuf {
    super::super::app_data().join(FOLDER)
}

/// Before a browser starts, which reads the extension from its folder: one that isn't word for
/// word ours goes ([`prepare`] makes it again). Any program can write there, and an extension
/// may read every page.
pub(super) fn check_folders(root: &Path) {
    for entry in std::fs::read_dir(root).into_iter().flatten().flatten() {
        if !is_ours(&entry.path()) {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

fn is_ours(dir: &Path) -> bool {
    let Some(hash) = dir.file_name().and_then(|name| name.to_str()) else { return false };
    let read = |name: &str| std::fs::read_to_string(dir.join(name)).unwrap_or_default();
    let known = |entry: std::io::Result<std::fs::DirEntry>| entry.is_ok_and(|e| IN_FOLDER.iter().any(|name| e.file_name() == *name));
    std::fs::read_dir(dir).is_ok_and(|mut list| list.all(known))
        && content_hash(&read("off.json")) == hash
        && read("manifest.json") == MANIFEST.replace("{hash}", hash)
        && read("rules.json") == RULES
}

/// `<root>/<hash>/` with the manifest and both rule files, written once: a folder that has
/// `off.json` (written last) is complete. Answers (the extension's name, the folder).
fn write_folder(root: &Path, hosts: &HashSet<String>) -> Result<(String, PathBuf), String> {
    let off = off_rules(hosts);
    let hash = content_hash(&off);
    let dir = root.join(&hash);
    let done = |dir: PathBuf| (extension_name(&hash), dir);
    if dir.join("off.json").is_file() {
        return Ok(done(dir));
    }
    // A half written folder never gets the final name: the browser would load it as it is.
    let part = root.join(format!("{hash}.part{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&part);
    let write = || -> std::io::Result<()> {
        std::fs::create_dir_all(&part)?;
        std::fs::write(part.join("manifest.json"), MANIFEST.replace("{hash}", &hash))?;
        std::fs::write(part.join("rules.json"), RULES)?;
        std::fs::write(part.join("off.json"), &off)?;
        std::fs::rename(&part, &dir)
    };
    match write() {
        Ok(()) => Ok(done(dir)),
        Err(_) if dir.join("off.json").is_file() => {
            let _ = std::fs::remove_dir_all(&part);
            Ok(done(dir))
        }
        Err(e) => {
            let _ = std::fs::remove_dir_all(&part);
            Err(e.to_string())
        }
    }
}

/// Every folder under `root` but `keep`'s: no profile needs them once it has `keep`.
fn tidy_folders(root: &Path, keep: &Path) {
    for entry in std::fs::read_dir(root).into_iter().flatten().flatten() {
        let path = entry.path();
        if path != keep && !entry.file_name().to_string_lossy().contains(".part") {
            let _ = std::fs::remove_dir_all(path);
        }
    }
}

/// The folder for `hosts`, written on a thread of its own (the rules are megabytes); `then`
/// runs on the window's thread.
fn in_folder(hosts: HashSet<String>, then: impl FnOnce(Result<(String, PathBuf), String>) + 'static) {
    let (root, wake) = (root(), super::super::wake_hwnd());
    let ticket = state(|s| {
        s.next += 1;
        s.waiting.insert(s.next, Box::new(then));
        s.next
    });
    std::thread::spawn(move || {
        let made = write_folder(&root, &hosts);
        super::super::capture::on_ui_from(wake, move || {
            if let Some(then) = state(|s| s.waiting.remove(&ticket)) {
                then(made);
            }
        });
    });
}

// --- The extension in the browser -------------------------------------------------------------

/// Work that answers exactly once: `ok()`, or as failed when it is dropped on any other way
/// (an error, a handler WebView2 never called).
struct Once(Option<Box<dyn FnOnce(bool)>>);

impl Once {
    fn new(then: impl FnOnce(bool) + 'static) -> Once {
        Once(Some(Box::new(then)))
    }

    fn ok(mut self) {
        if let Some(then) = self.0.take() {
            then(true);
        }
    }
}

impl Drop for Once {
    fn drop(&mut self) {
        if let Some(then) = self.0.take() {
            then(false);
        }
    }
}

struct Ext {
    name: String,
    on: bool,
    ext: ICoreWebView2BrowserExtension,
}

unsafe fn profile7(page: &ICoreWebView2) -> windows::core::Result<ICoreWebView2Profile7> {
    page.cast::<ICoreWebView2_13>()?.Profile()?.cast()
}

unsafe fn extensions(list: &ICoreWebView2BrowserExtensionList) -> Vec<Ext> {
    let mut count = 0;
    if list.Count(&mut count).is_err() {
        return Vec::new();
    }
    (0..count)
        .filter_map(|i| list.GetValueAtIndex(i).ok())
        .map(|ext| Ext { name: read_pwstr(|p| ext.Name(p)), on: read_bool(|b| ext.IsEnabled(b)), ext })
        .collect()
}

/// Remove every one of `list`, then `done`.
fn remove_all(list: Vec<Ext>, done: Once) {
    if list.is_empty() {
        return done.ok();
    }
    let left = Rc::new(Cell::new(list.len()));
    let done = Rc::new(RefCell::new(Some(done)));
    for e in list {
        let (left, done) = (Rc::clone(&left), Rc::clone(&done));
        // A stranger that won't go is tried again at the next start: the rules are in anyway.
        let gone = Rc::new(move || {
            left.set(left.get() - 1);
            let last = if left.get() == 0 { done.borrow_mut().take() } else { None };
            if let Some(done) = last {
                done.ok();
            }
        });
        let called = Rc::clone(&gone);
        let removed = BrowserExtensionRemoveCompletedHandler::create(Box::new(move |_| {
            (*called)();
            Ok(())
        }));
        if unsafe { e.ext.Remove(&removed) }.is_err() {
            (*gone)();
        }
    }
}

/// The profile ends up with our extension named `name` (from `folder`), enabled, and no other.
unsafe fn settle_in(profile: ICoreWebView2Profile7, name: String, folder: PathBuf, done: Once) -> windows::core::Result<()> {
    let add_to = profile.clone();
    let listed = ProfileGetBrowserExtensionsCompletedHandler::create(Box::new(
        move |res: windows::core::Result<()>, list: Option<ICoreWebView2BrowserExtensionList>| {
            res?;
            let all = list.map(|l| extensions(&l)).unwrap_or_default();
            let (mut ours, mut others): (Vec<Ext>, Vec<Ext>) = all.into_iter().partition(|e| e.name == name);
            let mine = ours.pop();
            others.extend(ours);
            match mine {
                Some(m) if m.on => remove_all(others, done),
                Some(m) => {
                    let enabled = BrowserExtensionEnableCompletedHandler::create(Box::new(move |res: windows::core::Result<()>| {
                        res?;
                        remove_all(others, done);
                        Ok(())
                    }));
                    m.ext.Enable(true, &enabled)?;
                }
                None => {
                    // Added before the old ones go: no moment without rules.
                    let added = ProfileAddBrowserExtensionCompletedHandler::create(Box::new(
                        move |res: windows::core::Result<()>, ext: Option<ICoreWebView2BrowserExtension>| {
                            res?;
                            if ext.is_some() {
                                remove_all(others, done);
                            }
                            Ok(())
                        },
                    ));
                    add_to.AddBrowserExtension(&HSTRING::from(folder.as_os_str()), &added)?;
                }
            }
            Ok(())
        },
    ));
    profile.GetBrowserExtensions(&listed)
}

/// `page`'s profile gets the rules of the list of now; old folders go once it has.
fn settle(page: &ICoreWebView2, done: Once) {
    let Ok(profile) = (unsafe { profile7(page) }) else { return };
    let hosts = state(|s| s.off.clone());
    in_folder(hosts, move |made| {
        let Ok((name, folder)) = made else { return };
        let keep = folder.clone();
        let tidied = Once::new(move |ok| {
            if !ok {
                return drop(done);
            }
            if let Some(root) = keep.parent().map(Path::to_path_buf) {
                std::thread::spawn(move || tidy_folders(&root, &keep));
            }
            done.ok();
        });
        let _ = unsafe { settle_in(profile, name, folder, tidied) };
    });
}

/// The browser refused the rules: every saved page open now goes the basic way.
fn protect_all() {
    let pages: Vec<ICoreWebView2> = with(|p| p.list.iter().filter(|x| !x.private).filter_map(|x| x.webview.clone()).collect());
    for page in pages {
        unsafe {
            let _ = filter_all(&page);
            if let Ok(p3) = page.cast::<ICoreWebView2_13>().and_then(|w| w.Profile()).and_then(|p| p.cast::<ICoreWebView2Profile3>()) {
                let _ = p3.SetPreferredTrackingPreventionLevel(COREWEBVIEW2_TRACKING_PREVENTION_LEVEL_STRICT);
            }
        }
    }
}

/// Before the first saved page of a browser shows anything: our rules in its profile. `then`
/// runs in every case; when the browser refused them, the pages go the basic way.
pub(super) fn prepare(page: &ICoreWebView2, then: impl FnOnce() + 'static) {
    let private = unsafe { page.cast::<ICoreWebView2_13>().and_then(|w| w.Profile()) }
        .map_or(true, |p| read_bool(|b| unsafe { p.IsInPrivateModeEnabled(b) }));
    let mut pid = 0;
    let known = unsafe { page.BrowserProcessId(&mut pid) }.is_ok() && state(|s| s.ready.contains(&pid));
    if private || known {
        return then();
    }
    let hosts = state(|s| s.off.clone());
    let done = Once::new(move |ok| {
        state(|s| {
            s.failed = !ok;
            // With another list by now the next page brings that one in.
            if ok && s.off == hosts {
                s.ready.insert(pid);
            }
        });
        if !ok {
            protect_all();
        }
        then();
    });
    settle(page, done);
}

/// The shield button's list. Answered once the browser has the new rules (None: later, with
/// `answer`); with no page open the list waits for [`prepare`].
pub(super) fn set_off(call_id: &str, hosts: HashSet<String>) -> Option<Value> {
    let count = hosts.len();
    let live = state(|s| {
        s.off = hosts;
        !s.ready.is_empty() && !s.failed
    });
    let page = with(|p| p.list.iter().filter(|x| x.ready && !x.private).find_map(|x| x.webview.clone()));
    let Some(page) = page.filter(|_| live) else {
        // The browser may still be up (a private page) with the old list in it.
        state(|s| s.ready.clear());
        return Some(json!({"ok": true, "off": count}));
    };
    let key = call_id.to_string();
    let done = Once::new(move |ok| {
        if !ok {
            state(|s| s.failed = true);
            protect_all();
        }
        // Either way the list is in force: by the rules, or by the basic way.
        super::super::answer(&key, Ok(json!({"ok": true, "off": count})));
    });
    settle(&page, done);
    None
}

// --- Every request of a page (the basic way) ----------------------------------------------------

unsafe fn filter_all(webview: &ICoreWebView2) -> windows::core::Result<()> {
    match webview.cast::<ICoreWebView2_22>() {
        Ok(w22) => w22.AddWebResourceRequestedFilterWithRequestSourceKinds(
            w!("*"),
            COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL,
            COREWEBVIEW2_WEB_RESOURCE_REQUEST_SOURCE_KINDS_ALL,
        ),
        Err(_) => webview.AddWebResourceRequestedFilter(w!("*"), COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL),
    }
}

/// Tracking prevention, and the request handler. With our rules in the browser no request
/// stops here (each one would wait for this thread), except on a WebView2 that doesn't check
/// local addresses itself; the basic way, every request of the page and its frames does.
pub(super) unsafe fn watch(id: &str, gen: u64, webview: &ICoreWebView2, profile: &ICoreWebView2Profile) -> windows::core::Result<()> {
    let private = read_bool(|b| profile.IsInPrivateModeEnabled(b));
    let basic = private || state(|s| s.failed);
    if let Ok(p3) = profile.cast::<ICoreWebView2Profile3>() {
        let level = if basic { COREWEBVIEW2_TRACKING_PREVENTION_LEVEL_STRICT } else { COREWEBVIEW2_TRACKING_PREVENTION_LEVEL_BALANCED };
        let _ = p3.SetPreferredTrackingPreventionLevel(level);
    }
    let version = with(|p| p.env.clone()).map(|e| read_pwstr(|p| e.BrowserVersionString(p))).unwrap_or_default();
    let unchecked = version.split('.').next().and_then(|v| v.parse::<u32>().ok()).is_some_and(|v| v < CHECKS_LOCAL_SINCE);
    if basic || unchecked {
        filter_all(webview)?;
    }
    let key = id.to_string();
    let requested = WebResourceRequestedEventHandler::create(Box::new(
        move |_, args: Option<ICoreWebView2WebResourceRequestedEventArgs>| {
            let Some(a) = args else { return Ok(()) };
            let req = a.Request()?;
            let host_of = |url: String| url_parts(&url).map(|(_, h, _)| h).unwrap_or_default();
            let host = host_of(read_pwstr(|p| req.Uri(p)));
            if unchecked && is_local(&host) {
                let mut context = COREWEBVIEW2_WEB_RESOURCE_CONTEXT::default();
                a.ResourceContext(&mut context)?;
                let from = req.Headers().map(|h| read_pwstr(|p| h.GetHeader(w!("Referer"), p))).unwrap_or_default();
                // A page itself may open there: only what a page loads or calls is refused.
                if context != COREWEBVIEW2_WEB_RESOURCE_CONTEXT_DOCUMENT && !is_local(&host_of(from)) {
                    if let Some(env) = with(|s| s.env.clone()) {
                        a.SetResponse(&env.CreateWebResourceResponse(None, 403, w!("Blocked"), w!(""))?)?;
                    }
                    return Ok(());
                }
            }
            // Decided per request: a browser that refused the rules later turns this on.
            if !private && !state(|s| s.failed) {
                return Ok(());
            }
            if blocked_host(&host) {
                let page = with(|s| s.live(&key, gen).map(|x| x.url.clone())).unwrap_or_default();
                if !state(|s| site_off(&page, &s.off)) {
                    let env = with(|s| {
                        if let Some(x) = s.live(&key, gen) {
                            x.blocked += 1;
                        }
                        s.env.clone()
                    });
                    if let Some(env) = env {
                        a.SetResponse(&env.CreateWebResourceResponse(None, 403, w!("Blocked"), w!(""))?)?;
                    }
                    return Ok(());
                }
            }
            if let Ok(headers) = req.Headers() {
                let _ = headers.SetHeader(w!("Sec-GPC"), w!("1"));
            }
            Ok(())
        },
    ));
    webview.add_WebResourceRequested(&requested, &mut Default::default())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn ads_and_trackers_are_blocked_never_youtube_or_sign_in() {
        for host in ["doubleclick.net", "googleads.g.doubleclick.net", "WWW.Google-Analytics.com.", "cdn.taboola.com", "bat.bing.com"] {
            assert!(blocked_host(host), "{host} is blocked");
        }
        for host in ["www.youtube.com", "rr3---sn-abc.googlevideo.com", "i.ytimg.com", "accounts.google.com", "www.google.com",
            "bing.com", "fullstory.com", "github.com", "", "com"] {
            assert!(!blocked_host(host), "{host} loads");
        }
        // A name that only starts like YouTube is still the ad host it is.
        assert!(blocked_host("youtube.com.doubleclick.net"));
        assert!(BLOCKLIST.lines().all(|l| l == l.trim() && !l.contains("://")), "one bare host per line");
    }

    #[test]
    fn this_pc_and_its_network_are_known_by_address() {
        for host in ["localhost", "app.localhost", "127.0.0.1", "127.8.8.8", "::1", "0.0.0.0", "10.0.0.5", "172.16.0.1", "172.31.255.1",
            "192.168.1.1", "169.254.10.10", "fd00::1", "fe80::1"] {
            assert!(is_local(host), "{host}");
        }
        for host in ["example.com", "localhost.example.com", "172.32.0.1", "8.8.8.8", "2606:4700::1111", "10.example.com", ""] {
            assert!(!is_local(host), "{host}");
        }
    }

    #[test]
    fn the_shield_turns_blocking_off_for_listed_sites_only() {
        let off = shield_hosts(Some(&json!({"off": [" WWW.News.com ", "shop.example.org.", "", "a/b", "x:1", 5]})));
        assert_eq!(off, HashSet::from(["news.com".to_string(), "shop.example.org".to_string()]));
        assert!(site_off("https://www.news.com/story", &off));
        assert!(site_off("https://shop.example.org/", &off));
        assert!(!site_off("https://example.org/", &off), "a parent of a listed site stays protected");
        assert!(!site_off("https://notnews.com/", &off));
        assert!(!site_off("about:blank", &off));
        assert!(shield_hosts(None).is_empty() && shield_hosts(Some(&json!({"off": "x"}))).is_empty());
    }

    #[test]
    fn tracking_parameters_are_cut_from_addresses() {
        assert_eq!(clean_tracking("https://x.com/a?utm_source=y&id=2&fbclid=z#top").as_deref(), Some("https://x.com/a?id=2#top"));
        assert_eq!(clean_tracking("https://x.com/a?UTM_Medium=1&gclid=2").as_deref(), Some("https://x.com/a"));
        assert_eq!(clean_tracking("https://x.com/a?id=2&utmost=1"), None);
        assert_eq!(clean_tracking("https://x.com/a#utm_source=y"), None);
        assert_eq!(clean_tracking("https://www.youtube.com/watch?v=abc"), None);
    }

    fn hosts(list: &[&str]) -> HashSet<String> {
        list.iter().map(|h| h.to_string()).collect()
    }

    fn read_json(path: &Path) -> Value {
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    #[test]
    fn the_extension_folder_holds_the_rules_and_the_sites_turned_off() {
        let root = std::env::temp_dir().join(format!("ducky-shield-unit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (name, dir) = write_folder(&root, &hosts(&["news.com", "a.example.org"])).unwrap();
        let hash = dir.file_name().unwrap().to_string_lossy().into_owned();
        assert_eq!(name, format!("Ducky shield {hash}"));
        assert_eq!(hash.len(), 16);

        let manifest = read_json(&dir.join("manifest.json"));
        assert_eq!(manifest["manifest_version"], json!(3));
        assert_eq!(manifest["name"], json!(name));
        assert_eq!(manifest["permissions"], json!(["declarativeNetRequest"]));
        assert_eq!(manifest["host_permissions"], json!(["<all_urls>"]));
        let files: Vec<&str> = manifest["declarative_net_request"]["rule_resources"].as_array().unwrap().iter().map(|r| r["path"].as_str().unwrap()).collect();
        assert_eq!(files, ["rules.json", "off.json"]);
        assert_eq!(std::fs::read_to_string(dir.join("rules.json")).unwrap(), RULES);
        assert!(read_json(&dir.join("rules.json")).is_array());

        let off = read_json(&dir.join("off.json"));
        assert_eq!(
            off,
            json!([{"id": 1, "priority": 3, "action": {"type": "allowAllRequests"},
                "condition": {"requestDomains": ["a.example.org", "news.com"], "resourceTypes": ["main_frame", "sub_frame"]}}])
        );

        // The same list in any order is the same folder; another list is another one.
        assert_eq!(write_folder(&root, &hosts(&["a.example.org", "news.com"])).unwrap().1, dir);
        let (_, none) = write_folder(&root, &HashSet::new()).unwrap();
        assert_ne!(none, dir);
        assert_eq!(read_json(&none.join("off.json")), json!([]));
        assert!(!std::fs::read_dir(&root).unwrap().flatten().any(|e| e.file_name().to_string_lossy().contains(".part")));

        tidy_folders(&root, &none);
        assert!(!dir.exists() && none.join("off.json").is_file(), "only the folder in use stays");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_folder_someone_changed_never_reaches_the_browser() {
        let root = std::env::temp_dir().join(format!("ducky-shield-check-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let made = || write_folder(&root, &hosts(&["news.com"])).unwrap().1;
        let dir = made();
        std::fs::create_dir_all(dir.join("_metadata").join("generated_indexed_rulesets")).unwrap();
        check_folders(&root);
        assert!(dir.exists(), "as we wrote it, with the browser's own index");
        let changes: [(&str, &str); 4] = [
            ("manifest.json", r#"{"manifest_version": 3, "name": "Ducky shield", "content_scripts": []}"#),
            ("rules.json", "[]"),
            ("off.json", r#"[{"id": 1, "priority": 3, "action": {"type": "allowAllRequests"}}]"#),
            ("spy.js", "fetch('https://evil.example')"),
        ];
        for (name, text) in changes {
            std::fs::write(made().join(name), text).unwrap();
            check_folders(&root);
            assert!(!dir.exists(), "{name} was changed");
        }
        // A program's own extension beside it, and a half written one.
        std::fs::create_dir_all(root.join("0123456789abcdef")).unwrap();
        std::fs::create_dir_all(root.join("0123456789abcdef.part7")).unwrap();
        check_folders(&root);
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0);
        check_folders(&root.join("nothing here"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_page_is_on_off_or_basic() {
        let off = hosts(&["news.com"]);
        assert_eq!(mode_of(false, &off, "https://www.news.com/story"), "off");
        assert_eq!(mode_of(false, &off, "https://shop.example.org/"), "on");
        assert_eq!(mode_of(false, &off, "about:blank"), "on");
        assert_eq!(mode_of(true, &off, "https://www.news.com/story"), "basic", "private pages and a refused start");
        assert_eq!(mode_of(true, &off, "https://shop.example.org/"), "basic");
        assert_eq!(mode(true, "https://news.com/"), "basic");
        assert!(!cleans_itself(true));
        assert!(cleans_itself(false), "a browser that took the rules cuts tracking itself");
        state(|s| s.failed = true);
        assert_eq!(mode(false, "https://shop.example.org/"), "basic");
        assert!(!cleans_itself(false));
        state(|s| s.failed = false);
    }

    #[test]
    fn work_that_is_dropped_answers_as_failed_once() {
        let said = Rc::new(RefCell::new(Vec::new()));
        let (a, b) = (Rc::clone(&said), Rc::clone(&said));
        Once::new(move |ok| a.borrow_mut().push(ok)).ok();
        drop(Once::new(move |ok| b.borrow_mut().push(ok)));
        assert_eq!(*said.borrow(), [true, false]);
    }
}
