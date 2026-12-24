//! Keeps ads, trackers and tracking out of the Browser's pages. Saved pages get it from inside
//! the browser: an extension of ours ([`prepare`], [`set_off`]) with rules for what never loads,
//! what hides the boxes ads leave, and the sites the person turned the blocker off for (the
//! shield button). Private pages and a browser that refused the extension get the basic way:
//! every request passes [`watch`]'s handler, which reads the same rules ([`rules`]), and the
//! boxes are hidden by a script. A window that is an ad opens in neither ([`is_ad_window`]).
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
    BrowserExtensionEnableCompletedHandler, BrowserExtensionRemoveCompletedHandler, ContentLoadingEventHandler, ExecuteScriptCompletedHandler,
    ProfileAddBrowserExtensionCompletedHandler, ProfileGetBrowserExtensionsCompletedHandler, WebResourceRequestedEventHandler,
};
use windows::core::{w, Interface, HSTRING, PCWSTR};

use super::{read_bool, read_pwstr, url_parts, with};

#[path = "browser_shield_rules.rs"]
mod rules;

use rules::{suffixes, Ask, Rules};

/// The extension's manifest ([`manifest`] fills it in), and what never loads. These and the files
/// below are made by `build/browser_shield/make_rules.py`.
const MANIFEST: &str = include_str!("browser_shield/manifest.json");
const RULES: &str = include_str!("browser_shield/rules.json");
/// The extension's other files, the same in every folder: the rules, and what hides ad boxes on
/// every site and on single ones.
const FILES: &[(&str, &str)] = &[("rules.json", RULES), ("hide.css", HIDE_CSS), ("hide.js", HIDE_JS)];
const HIDE_CSS: &str = include_str!("browser_shield/hide.css");
const HIDE_JS: &str = include_str!("browser_shield/hide.js");
/// Sites whose windows are ads, one per line; `-site` is one below them that isn't.
const AD_WINDOWS: &str = include_str!("browser_shield/popups.txt");
/// Under the app data folder, one folder per content: a browser that has ours is known by name.
const FOLDER: &str = "browser_shield";
/// What may be in one besides [`FILES`]: the browser's own index of the rules is `_metadata`.
const IN_FOLDER: &[&str] = &["manifest.json", "off.json", "_metadata"];
const NAME: &str = "Ducky shield";
/// WebView2's kinds of requests (`COREWEBVIEW2_WEB_RESOURCE_CONTEXT`) in the rules' words.
const KINDS: [&str; 17] = [
    "other", "sub_frame", "stylesheet", "image", "media", "font", "script", "xmlhttprequest", "xmlhttprequest", "other", "xmlhttprequest",
    "websocket", "other", "other", "ping", "csp_report", "other",
];
/// The browser opens no port like this one: a request sent here fails before it leaves the PC.
const NOWHERE: PCWSTR = w!("http://blocked.invalid:1/");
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

fn host_of(url: &str) -> String {
    url_parts(url).map(|(_, host, _)| host).unwrap_or_default()
}

/// [`RULES`] stops this request. Read when the first page needs it: most people never open one.
fn is_stopped(ask: &Ask) -> bool {
    static READ: OnceLock<Rules> = OnceLock::new();
    READ.get_or_init(|| Rules::read(RULES)).stop(ask, &host_of(ask.url))
}

/// The page at `page_url` is on `site` or below it.
fn on_site(page_url: &str, site: &str) -> bool {
    let host = host_of(page_url);
    let on = suffixes(&host).any(|h| h == site);
    on
}

/// The page at `page_url` is on a site the person turned the blocker off for.
fn site_off(page_url: &str, off: &HashSet<String>) -> bool {
    let host = host_of(page_url);
    let on_list = !host.is_empty() && suffixes(&host).any(|h| off.contains(h));
    on_list
}

/// A window the page at `from` opens at `url` is an ad: its site is on [`AD_WINDOWS`], the page is on
/// another one, and the person didn't turn the blocker off there.
pub(super) fn is_ad_window(url: &str, from: &str) -> bool {
    static LIST: OnceLock<HashMap<&'static str, bool>> = OnceLock::new();
    let list = LIST.get_or_init(|| {
        AD_WINDOWS.lines().filter(|l| !l.is_empty()).map(|l| l.strip_prefix('-').map_or((l, true), |fine| (fine, false))).collect()
    });
    let host = host_of(url);
    let ad = suffixes(&host).find_map(|h| list.get(h).map(|ad| *ad && !on_site(from, h)));
    ad == Some(true) && !state(|s| site_off(from, &s.off))
}

/// The script that hides the ad boxes of a page the extension can't help; None where the extension
/// hides nothing either.
fn hide_script(page_url: &str, off: &HashSet<String>) -> Option<&'static str> {
    static PAGES: OnceLock<[Vec<String>; 2]> = OnceLock::new();
    static BOTH: OnceLock<String> = OnceLock::new();
    let [only_own, nothing] = PAGES.get_or_init(|| {
        let all: Value = serde_json::from_str(MANIFEST).unwrap_or_default();
        // `*://*.shop.com/a*`, as a rule says it: `||shop.com/a*`.
        let filter = |page: &Value| Some(format!("||{}", page.as_str()?.trim_start_matches("*://").trim_start_matches("*.").to_ascii_lowercase()));
        [0, 1].map(|part| all["content_scripts"][part]["exclude_matches"].as_array().into_iter().flatten().filter_map(filter).collect())
    });
    let url = page_url.to_ascii_lowercase();
    let (_, rest) = url.split_once("://").filter(|(scheme, _)| scheme.starts_with("http"))?;
    // The extension's pages name no port: they mean every one.
    let (site, path) = rest.split_at(rest.find(['/', '?', '#']).unwrap_or(rest.len()));
    let site = site.rsplit_once(':').filter(|(_, port)| port.bytes().all(|b| b.is_ascii_digit())).map_or(site, |(name, _)| name);
    let page = format!("http://{site}{path}");
    let among = |pages: &[String]| pages.iter().any(|filter| rules::fits(filter, &page));
    if site_off(&url, off) || among(nothing) {
        return None;
    }
    if among(only_own) {
        return Some(HIDE_JS);
    }
    // A sheet made by a script counts on a page that allows no styles but its own.
    let both = || format!("{{const s=new CSSStyleSheet();s.replaceSync({});document.adoptedStyleSheets.push(s)}}\n{HIDE_JS}", json!(HIDE_CSS));
    Some(BOTH.get_or_init(both))
}

/// The `shield` command's `{off: [hosts]}`: bare lowercase hosts, no `www.`, at most 500. Only names
/// the browser takes in a rule: with one it doesn't, it would refuse the whole blocker.
pub(super) fn shield_hosts(arg: Option<&Value>) -> HashSet<String> {
    let list = arg.and_then(|a| a.get("off")).and_then(Value::as_array);
    list.into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(|h| h.trim().trim_end_matches('.').to_ascii_lowercase())
        .map(|h| h.strip_prefix("www.").map(str::to_string).unwrap_or(h))
        .filter(|h| h.split('.').all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))))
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

/// `off.json`: every request of a frame on one of `hosts` (or below it) is let through. Above every
/// rule in [`RULES`]: `CLEAN` in make_rules.py.
fn off_rules(hosts: &HashSet<String>) -> String {
    let mut list: Vec<&String> = hosts.iter().collect();
    list.sort();
    if list.is_empty() {
        return "[]".into();
    }
    let rule = json!({
        "id": 1,
        "priority": 5,
        "action": {"type": "allowAllRequests"},
        "condition": {"requestDomains": list, "resourceTypes": ["main_frame", "sub_frame"]},
    });
    json!([rule]).to_string()
}

/// `manifest.json` for the folder named `hash`: on the sites of its `off.json` nothing is hidden either.
fn manifest(hash: &str, off_json: &str) -> String {
    let mut all: Value = serde_json::from_str(&MANIFEST.replace("{hash}", hash)).unwrap_or_default();
    let off: Value = serde_json::from_str(off_json).unwrap_or_default();
    let hosts = off[0]["condition"]["requestDomains"].as_array().into_iter().flatten().filter_map(Value::as_str);
    let pages: Vec<Value> = hosts.map(|host| json!(format!("*://*.{host}/*"))).collect();
    for part in all["content_scripts"].as_array_mut().into_iter().flatten() {
        if let Some(alone) = part["exclude_matches"].as_array_mut() {
            alone.extend(pages.iter().cloned());
        }
    }
    all.to_string()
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
    let base = *BASE.get_or_init(|| FILES.iter().fold(fnv(0xcbf2_9ce4_8422_2325, MANIFEST), |hash, (_, text)| fnv(hash, text)));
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
    let names = || FILES.iter().map(|(name, _)| name).chain(IN_FOLDER);
    let known = |entry: std::io::Result<std::fs::DirEntry>| entry.is_ok_and(|e| names().any(|name| e.file_name() == *name));
    let off = read("off.json");
    std::fs::read_dir(dir).is_ok_and(|mut list| list.all(known))
        && content_hash(&off) == hash
        && read("manifest.json") == manifest(hash, &off)
        && FILES.iter().all(|(name, text)| read(name) == *text)
}

/// `<root>/<hash>/` with the extension's files, written once: a folder that has `off.json`
/// (written last) is complete. Answers (the extension's name, the folder).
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
        std::fs::write(part.join("manifest.json"), manifest(&hash, &off))?;
        for (name, text) in FILES {
            std::fs::write(part.join(name), text)?;
        }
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

/// Tracking prevention, the request handler, and the ad boxes of pages without our extension. With
/// our rules in the browser no request stops here (each one would wait for this thread), except
/// on a WebView2 that doesn't check local addresses itself; the basic way, every request of the
/// page and its frames does.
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
            let uri = read_pwstr(|p| req.Uri(p));
            let mut context = COREWEBVIEW2_WEB_RESOURCE_CONTEXT::default();
            a.ResourceContext(&mut context)?;
            let from = req.Headers().map(|h| host_of(&read_pwstr(|p| h.GetHeader(w!("Referer"), p)))).unwrap_or_default();
            if unchecked && is_local(&host_of(&uri)) {
                // A page itself may open there: only what a page loads or calls is refused.
                if context != COREWEBVIEW2_WEB_RESOURCE_CONTEXT_DOCUMENT && !is_local(&from) {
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
            let (page, opening) = with(|s| s.live(&key, gen).map(|x| (x.url.clone(), x.opening.clone()))).unwrap_or_default();
            let kind = usize::try_from(context.0).ok().and_then(|n| KINDS.get(n)).copied().unwrap_or("other");
            // The page the person opens is the one document at the address the tab goes to.
            let kind = if kind == "sub_frame" && uri.split('#').next() == opening.split('#').next() { "main_frame" } else { kind };
            // A page may keep to itself that it asks.
            let from = if from.is_empty() { host_of(&page) } else { from };
            if !state(|s| site_off(&page, &s.off)) && is_stopped(&Ask { url: &uri, from: &from, kind }) {
                let env = with(|s| {
                    if let Some(x) = s.live(&key, gen) {
                        x.blocked += 1;
                    }
                    s.env.clone()
                });
                // A frame stays empty. Anything else fails, as with our extension: to a page every
                // answer, a refusal too, is a request that worked.
                return match env.filter(|_| kind == "sub_frame") {
                    Some(env) => a.SetResponse(&env.CreateWebResourceResponse(None, 403, w!("Blocked"), w!(""))?),
                    None => req.SetUri(NOWHERE),
                };
            }
            if let Ok(headers) = req.Headers() {
                let _ = headers.SetHeader(w!("Sec-GPC"), w!("1"));
            }
            Ok(())
        },
    ));
    webview.add_WebResourceRequested(&requested, &mut Default::default())?;
    let loading = ContentLoadingEventHandler::create(Box::new(move |page: Option<ICoreWebView2>, _| {
        let Some(page) = page.filter(|_| private || state(|s| s.failed)) else { return Ok(()) };
        let url = read_pwstr(|p| page.Source(p));
        match state(|s| hide_script(&url, &s.off)) {
            Some(script) => page.ExecuteScript(&HSTRING::from(script), &ExecuteScriptCompletedHandler::create(Box::new(|_, _| Ok(())))),
            None => Ok(()),
        }
    }));
    webview.add_ContentLoading(&loading, &mut Default::default())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn ads_and_trackers_are_blocked_never_youtube_or_sign_in() {
        let stopped = |url: &str, from: &str, kind: &str| is_stopped(&Ask { url, from, kind });
        for host in ["doubleclick.net", "googleads.g.doubleclick.net", "WWW.Google-Analytics.com.", "cdn.taboola.com", "bat.bing.com",
            "youtube.com.doubleclick.net", "notify.bugsnag.com", "events.reddit.com", "ads.youtube.com"] {
            assert!(stopped(&format!("https://{host}/x"), "news.example", "image"), "{host} is blocked");
        }
        for host in ["www.google.com", "bing.com", "github.com", "shop.example"] {
            assert!(!stopped(&format!("https://{host}/x"), "news.example", "image"), "{host} loads");
        }
        for host in ["www.youtube.com", "rr3---sn-abc.googlevideo.com", "i.ytimg.com", "accounts.google.com", "localhost", "127.0.0.1"] {
            assert!(!stopped(&format!("https://{host}/pagead.js"), "news.example", "script"), "{host}: whatever it is called");
        }
        assert!(stopped("https://shop.example/js/pagead.js", "shop.example", "script"), "one file");
        assert!(!stopped("https://api.hotjar.com/x", "app.hotjar.com", "image"), "a service's own page");
        assert!(!stopped("https://www.popads.net/", "news.example", "main_frame"), "a page the person opens");
    }

    #[test]
    fn boxes_are_hidden_by_a_script_where_the_extension_would() {
        let off = hosts(&["news.com"]);
        let script = |url: &str| hide_script(url, &off);
        let both = script("https://shop.example/").unwrap();
        assert!(both.starts_with("{const s=new CSSStyleSheet()") && both.ends_with(HIDE_JS));
        assert!(script("https://www.reddit.com/r/x") == Some(HIDE_JS), "a site whose own boxes have such names");
        for url in ["https://www.news.com/", "https://www.youtube.com/watch", "http://127.0.0.1:5173/", "http://localhost/", "http://[::1]:80/", "about:blank", ""] {
            assert!(script(url).is_none(), "{url}");
        }
    }

    #[test]
    fn a_window_that_is_an_ad_is_known_by_its_site() {
        let (fine, ads): (Vec<&str>, Vec<&str>) = AD_WINDOWS.lines().partition(|l| l.starts_with('-'));
        assert!(ads.len() > 2000);
        let (site, url) = (ads[0], format!("https://go.{}/?zone=1", ads[0]));
        assert!(is_ad_window(&url, "https://news.example/"));
        assert!(!is_ad_window(&url, &format!("https://www.{site}/")), "the service's own page");
        for other in ["https://accounts.google.com/o/oauth2", "https://www.youtube.com/watch?v=1", "about:blank", "https://shop.example/", ""] {
            assert!(!is_ad_window(other, "https://news.example/"), "{other}");
        }
        for site in fine {
            assert!(!is_ad_window(&format!("https://{}/", &site[1..]), "https://news.example/"), "{site}");
        }
        state(|s| s.off = hosts(&["news.example"]));
        assert!(!is_ad_window(&url, "https://www.news.example/"), "the blocker is off there");
        assert!(is_ad_window(&url, "https://other.example/"));
        state(|s| s.off.clear());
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
        // One the browser can't read would cost the whole blocker.
        let odd = json!({"off": ["*.com", "a..com", ".com", "münchen.de", "[::1]", "a\"b.com", "xn--mnchen-3ya.de", "my_shop.com"]});
        assert_eq!(shield_hosts(Some(&odd)), hosts(&["xn--mnchen-3ya.de", "my_shop.com"]));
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
        for (name, text) in FILES {
            assert_eq!(std::fs::read_to_string(dir.join(name)).unwrap(), *text);
        }
        assert!(read_json(&dir.join("rules.json")).is_array());
        // Nothing is hidden where the blocker is off, on video and sign-in pages, and on this PC's.
        let scripts = manifest["content_scripts"].as_array().unwrap();
        assert_eq!((&scripts[0]["css"], &scripts[1]["js"]), (&json!(["hide.css"]), &json!(["hide.js"])));
        for part in scripts {
            let alone = part["exclude_matches"].as_array().unwrap();
            for page in ["*://*.news.com/*", "*://*.a.example.org/*", "*://*.youtube.com/*", "*://*.accounts.google.com/*", "*://localhost/*"] {
                assert!(alone.contains(&json!(page)), "{page}");
            }
        }

        let off = read_json(&dir.join("off.json"));
        assert_eq!(
            off,
            json!([{"id": 1, "priority": 5, "action": {"type": "allowAllRequests"},
                "condition": {"requestDomains": ["a.example.org", "news.com"], "resourceTypes": ["main_frame", "sub_frame"]}}])
        );

        // The same list in any order is the same folder; another list is another one.
        assert_eq!(write_folder(&root, &hosts(&["a.example.org", "news.com"])).unwrap().1, dir);
        let (_, none) = write_folder(&root, &HashSet::new()).unwrap();
        assert_ne!(none, dir);
        assert_eq!(read_json(&none.join("off.json")), json!([]));
        let highest = RULES.lines().filter_map(|l| l.rsplit_once("\"priority\":")?.1.trim_end_matches(['}', ',']).parse::<u32>().ok()).max();
        assert_eq!(highest, Some(5), "no rule is above the sites turned off");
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
        let changes: [(&str, &str); 6] = [
            ("manifest.json", r#"{"manifest_version": 3, "name": "Ducky shield", "content_scripts": []}"#),
            ("rules.json", "[]"),
            ("hide.js", "fetch('https://evil.example')"),
            ("hide.css", "body{background:url(https://evil.example)}"),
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
