//! Keeps ads, trackers and tracking out of the Browser's pages. Saved pages get it from inside
//! the browser: an extension of ours ([`prepare`], [`set_off`]) with rules for what never loads,
//! what hides the boxes ads leave, and the sites the person turned the blocker off for (the
//! shield button). Private pages and a browser that refused the extension get the basic way:
//! every request passes [`watch`]'s handler, which reads the same rules ([`rules`]), and the
//! boxes are hidden by a script. A window that is an ad opens in neither ([`is_ad_window`]).
//!
//! A child of `browser_pane.rs`, which holds the panes.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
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

use super::{profiles, read_bool, read_pwstr, url_parts, with};

#[path = "browser_shield_rules.rs"]
mod rules;

use super::extensions::Wanted;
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

/// The running browser's version; "" when there is none.
pub(super) fn engine() -> String {
    with(|p| p.env.clone()).map(|e| read_pwstr(|p| unsafe { e.BrowserVersionString(p) })).unwrap_or_default()
}

/// This version checks local addresses itself. A version nobody can read counts as a new one.
pub(super) fn checks_local(version: &str) -> bool {
    version.split('.').next().and_then(|v| v.parse::<u32>().ok()).is_none_or(|v| v >= CHECKS_LOCAL_SINCE)
}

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
/// What waits for its [`Turn`].
type Job = Box<dyn FnOnce(Turn)>;
/// What waits for the end of a [`Round`]: the ids the browser has now, and those it refused with its
/// words.
type OnRound = Box<dyn FnOnce(Vec<String>, Vec<(String, String)>)>;

/// The window thread's view of the extension.
#[derive(Default)]
struct State {
    /// Sites the blocker is off for (the shield button), also before any page opened.
    off: HashSet<String>,
    /// (browser process, profile) that has our extension, with the rules of now.
    ready: HashSet<(u32, String)>,
    /// Open profiles whose browser refused the extension. With one, every saved page is guarded the
    /// basic way.
    failed: HashSet<String>,
    /// What waits while a profile is being settled ([`in_turn`]); None while none is.
    turn: Option<VecDeque<Job>>,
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

/// A profile refused the extension.
fn refused() -> bool {
    state(|s| !s.failed.is_empty())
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
    state(|s| mode_of(private || !s.failed.is_empty(), &s.off, page_url))
}

/// The browser cuts tracking parameters itself: no page has to be loaded again without them.
pub(super) fn cleans_itself(private: bool) -> bool {
    !private && !refused()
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

/// The turn to settle a profile; the next one begins when this goes. One at a time, whatever the
/// profile: two of the same would each remove what the other one added, and of two profiles that add
/// an extension from one folder at once, where the browser writes its index of the rules, one is left
/// without.
struct Turn;

impl Drop for Turn {
    fn drop(&mut self) {
        let next = state(|s| {
            let next = s.turn.as_mut().and_then(VecDeque::pop_front);
            if next.is_none() {
                s.turn = None;
            }
            next
        });
        if let Some(job) = next {
            job(Turn);
        }
    }
}

/// `job` once nothing else is being settled: now, or after those before it.
fn in_turn(job: impl FnOnce(Turn) + 'static) {
    let now = state(|s| match &mut s.turn {
        Some(waiting) => {
            waiting.push_back(Box::new(job));
            None
        }
        None => {
            s.turn = Some(VecDeque::new());
            Some(job)
        }
    });
    if let Some(job) = now {
        job(Turn);
    }
}

struct Ext {
    id: String,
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
        .map(|ext| Ext { id: read_pwstr(|p| ext.Id(p)), name: read_pwstr(|p| ext.Name(p)), on: read_bool(|b| ext.IsEnabled(b)), ext })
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

/// What is to be done with one of the person's extensions.
#[derive(Debug, PartialEq)]
enum Todo {
    /// It is there: on or off.
    Switch { id: String, on: bool },
    /// Added from its folder, over the version that is there: removed first, its data would go.
    Add { id: String, folder: PathBuf },
}

/// `there`: (id, on) of what the profile has.
fn todo(there: &[(String, bool)], wanted: &[Wanted]) -> Vec<Todo> {
    let step = |w: &Wanted| {
        let is_on = there.iter().find(|(id, _)| *id == w.id).map(|(_, on)| *on);
        match is_on {
            Some(on) if !w.fresh || !w.on => (on != w.on).then(|| Todo::Switch { id: w.id.clone(), on: w.on }),
            _ => w.on.then(|| Todo::Add { id: w.id.clone(), folder: w.folder.clone() }),
        }
    };
    wanted.iter().filter_map(step).collect()
}

/// What the browser did with the person's extensions; `end` gets it when the last answer is in
/// (each handler holds one of these, also one WebView2 never calls).
struct Round {
    added: RefCell<Vec<String>>,
    refused: RefCell<Vec<(String, String)>>,
    end: Option<OnRound>,
}

impl Round {
    fn new(end: impl FnOnce(Vec<String>, Vec<(String, String)>) + 'static) -> Rc<Round> {
        Rc::new(Round { added: RefCell::default(), refused: RefCell::default(), end: Some(Box::new(end)) })
    }

    fn has(&self, id: &str) {
        self.added.borrow_mut().push(id.to_string());
    }

    fn refuse(&self, id: &str, why: &windows::core::Error) {
        self.refused.borrow_mut().push((id.to_string(), why.message().to_string()));
    }
}

impl Drop for Round {
    fn drop(&mut self) {
        if let Some(end) = self.end.take() {
            end(self.added.take(), self.refused.take());
        }
    }
}

/// On or off; `added`: it was just added, and counts as such once it is.
unsafe fn switch(ext: &ICoreWebView2BrowserExtension, id: &str, on: bool, added: bool, round: &Rc<Round>) {
    let (whose, answers) = (id.to_string(), Rc::clone(round));
    let done = BrowserExtensionEnableCompletedHandler::create(Box::new(move |res: windows::core::Result<()>| {
        match res {
            Ok(()) if added => answers.has(&whose),
            Ok(()) => {}
            Err(e) => answers.refuse(&whose, &e),
        }
        Ok(())
    }));
    if let Err(e) = ext.Enable(on, &done) {
        round.refuse(id, &e);
    }
}

unsafe fn add(profile: &ICoreWebView2Profile7, id: &str, folder: &Path, round: &Rc<Round>) {
    let (whose, answers) = (id.to_string(), Rc::clone(round));
    let done = ProfileAddBrowserExtensionCompletedHandler::create(Box::new(
        move |res: windows::core::Result<()>, ext: Option<ICoreWebView2BrowserExtension>| {
            match (res, ext) {
                (Ok(()), Some(ext)) if read_bool(|b| ext.IsEnabled(b)) => answers.has(&whose),
                (Ok(()), Some(ext)) => switch(&ext, &whose, true, true, &answers),
                (Ok(()), None) => answers.refused.borrow_mut().push((whose, "The browser didn't add it.".into())),
                (Err(e), _) => answers.refuse(&whose, &e),
            }
            Ok(())
        },
    ));
    if let Err(e) = profile.AddBrowserExtension(&HSTRING::from(folder.as_os_str()), &done) {
        round.refuse(id, &e);
    }
}

/// Our extension is in: of `others` in the profile named `whose` the person's stay as they want
/// them, and the rest goes. One the browser refuses is told, and never fails the blocker.
unsafe fn settle_own(profile: &ICoreWebView2Profile7, whose: String, others: Vec<Ext>, wanted: Vec<Wanted>, done: Once) {
    let steps = todo(&others.iter().map(|e| (e.id.clone(), e.on)).collect::<Vec<_>>(), &wanted);
    let (theirs, strangers): (Vec<Ext>, Vec<Ext>) = others.into_iter().partition(|e| wanted.iter().any(|w| w.id == e.id));
    let round = Round::new(move |added, refused| {
        super::extensions::settled(&whose, &added, &refused);
        remove_all(strangers, done);
    });
    for step in steps {
        match step {
            Todo::Switch { id, on } => {
                if let Some(e) = theirs.iter().find(|e| e.id == id) {
                    switch(&e.ext, &id, on, false, &round);
                }
            }
            Todo::Add { id, folder } => add(profile, &id, &folder, &round),
        }
    }
}

/// The profile named `whose` ends up with our extension named `name` (from `folder`), enabled, the
/// person's `wanted` ones, and no other.
unsafe fn settle_in(
    profile: ICoreWebView2Profile7, whose: String, name: String, folder: PathBuf, wanted: Vec<Wanted>, done: Once,
) -> windows::core::Result<()> {
    let add_to = profile.clone();
    let listed = ProfileGetBrowserExtensionsCompletedHandler::create(Box::new(
        move |res: windows::core::Result<()>, list: Option<ICoreWebView2BrowserExtensionList>| {
            res?;
            let all = list.map(|l| extensions(&l)).unwrap_or_default();
            // One of the person's may call itself what it likes: it is known by its id.
            let is_ours = |e: &Ext| e.name == name && !wanted.iter().any(|w| w.id == e.id);
            let (mut ours, mut others): (Vec<Ext>, Vec<Ext>) = all.into_iter().partition(is_ours);
            let mine = ours.pop();
            others.extend(ours);
            let own_to = add_to.clone();
            let rest = move || settle_own(&own_to, whose, others, wanted, done);
            match mine {
                Some(m) if m.on => rest(),
                Some(m) => {
                    let enabled = BrowserExtensionEnableCompletedHandler::create(Box::new(move |res: windows::core::Result<()>| {
                        res?;
                        rest();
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
                                rest();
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

/// The profiles of the saved pages that have a control, also those not ready yet.
fn up() -> HashSet<String> {
    with(|p| p.list.iter().filter(|x| !x.private && x.webview.is_some()).map(|x| x.profile.clone()).collect())
}

/// The profile `whose` of `page` gets the rules of the list of now and the person's extensions; old
/// folders go once the last profile has the new one. Refused, every page goes the basic way.
fn settle(page: &ICoreWebView2, whose: String, turn: Turn, done: Once) {
    let mut pid = 0;
    let _ = unsafe { page.BrowserProcessId(&mut pid) };
    let hosts = state(|s| s.off.clone());
    let (listed, name_of) = (hosts.clone(), whose.clone());
    let settled = Once::new(move |ok| {
        let open = up();
        // With its pages closed meanwhile nobody refused anything: its next page tries again.
        let refused = !ok && open.contains(&name_of);
        state(|s| {
            s.failed.retain(|name| *name != name_of && open.contains(name));
            if refused {
                s.failed.insert(name_of.clone());
            }
            // With another list by now the next page brings that one in.
            let mark = (pid, name_of);
            if ok && s.off == listed {
                s.ready.insert(mark);
            } else {
                s.ready.remove(&mark);
            }
        });
        if refused {
            protect_all();
        }
        if ok {
            done.ok();
        } else {
            drop(done);
        }
        drop(turn);
    });
    let Ok(profile) = (unsafe { profile7(page) }) else { return };
    in_folder(hosts.clone(), move |made| {
        let Ok((name, folder)) = made else { return };
        let keep = folder.clone();
        let tidied = Once::new(move |ok| {
            if !ok {
                return drop(settled);
            }
            // Its own turn is the only one left: no other profile still has an older folder.
            let last = state(|s| s.off == hosts && s.turn.as_ref().is_some_and(VecDeque::is_empty));
            if let Some(root) = keep.parent().map(Path::to_path_buf).filter(|_| last) {
                std::thread::spawn(move || tidy_folders(&root, &keep));
            }
            settled.ok();
        });
        let wanted = super::extensions::wanted(&whose);
        let _ = unsafe { settle_in(profile, whose, name, folder, wanted, tidied) };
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

/// Before the first saved page of `profile` in a browser shows anything: our rules in it. `then`
/// runs in every case; when the browser refused them, the pages go the basic way.
pub(super) fn prepare(page: &ICoreWebView2, profile: &str, then: impl FnOnce() + 'static) {
    let private = unsafe { page.cast::<ICoreWebView2_13>().and_then(|w| w.Profile()) }
        .map_or(true, |p| read_bool(|b| unsafe { p.IsInPrivateModeEnabled(b) }));
    let mut pid = 0;
    let has_pid = unsafe { page.BrowserProcessId(&mut pid) }.is_ok();
    let mark = (pid, profile.to_string());
    let known = move || has_pid && state(|s| s.ready.contains(&mark));
    if private || known() {
        return then();
    }
    let (page, whose) = (page.clone(), profile.to_string());
    in_turn(move |turn| {
        // Another page of the profile may have brought them in while this one waited.
        if known() {
            return then();
        }
        settle(&page, whose, turn, Once::new(move |_| then()));
    });
}

/// The person changed their extensions of `profile`: its browser gets them now, `then` hears whether
/// our rules are still in it. With no page of it open its next one brings them in.
pub(super) fn settle_extensions(profile: &str, then: impl FnOnce(bool) + 'static) {
    let page = profiles::open_ones().into_iter().find_map(|(name, page)| (name == profile).then_some(page));
    let whose = profile.to_string();
    in_turn(move |turn| match page {
        Some(page) => settle(&page, whose, turn, Once::new(then)),
        None => {
            state(|s| s.ready.retain(|(_, name)| *name != whose));
            then(true);
        }
    });
}

/// The shield button's list, for every profile. Answered once the last open one has the new rules
/// (None: later, with `answer`); one with no page open gets them from [`prepare`].
pub(super) fn set_off(call_id: &str, hosts: HashSet<String>) -> Option<Value> {
    let count = hosts.len();
    let pages = profiles::open_ones();
    let live = state(|s| {
        s.off = hosts;
        // The browser may still have a profile without a page, with the old list in it.
        s.ready.retain(|(_, name)| pages.iter().any(|(open, _)| open == name));
        !s.ready.is_empty()
    });
    if !live {
        return Some(json!({"ok": true, "off": count}));
    }
    let key = call_id.to_string();
    // Held by every profile's turn: it answers when the last one lets go. Settled or refused, the list
    // is in force: by the rules, or by the basic way.
    let all = Rc::new(Once::new(move |_| super::super::answer(&key, Ok(json!({"ok": true, "off": count})))));
    for (name, page) in pages {
        let all = Rc::clone(&all);
        in_turn(move |turn| settle(&page, name, turn, Once::new(move |_| drop(all))));
    }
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
    let basic = private || refused();
    if let Ok(p3) = profile.cast::<ICoreWebView2Profile3>() {
        let level = if basic { COREWEBVIEW2_TRACKING_PREVENTION_LEVEL_STRICT } else { COREWEBVIEW2_TRACKING_PREVENTION_LEVEL_BALANCED };
        let _ = p3.SetPreferredTrackingPreventionLevel(level);
    }
    let unchecked = !checks_local(&engine());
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
            if !private && !refused() {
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
        let Some(page) = page.filter(|_| private || refused()) else { return Ok(()) };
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
    fn an_older_engine_leaves_local_addresses_to_us() {
        assert!(!checks_local("158.0.4300.1") && !checks_local("99.0.1.2 beta"));
        assert!(checks_local("159.0.4402.55") && checks_local("160.0.1.1 dev") && checks_local(""));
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
        state(|s| s.failed.insert("ducky-work1a".into()));
        assert_eq!(mode(false, "https://shop.example.org/"), "basic", "one profile's refusal counts for all");
        assert!(!cleans_itself(false));
        state(|s| s.failed.clear());
    }

    #[test]
    fn profiles_are_settled_one_after_the_other() {
        let said = Rc::new(RefCell::new(Vec::new()));
        let held = Rc::new(RefCell::new(None));
        let keep = Rc::clone(&held);
        in_turn(move |turn| *keep.borrow_mut() = Some(turn));
        for word in ["second", "third"] {
            let said = Rc::clone(&said);
            in_turn(move |_turn| said.borrow_mut().push(word));
        }
        assert!(said.borrow().is_empty());
        let first = held.borrow_mut().take();
        drop(first);
        assert_eq!(*said.borrow(), ["second", "third"]);
        assert!(state(|s| s.turn.is_none()));
    }

    #[test]
    fn a_change_with_no_page_open_waits_for_the_next_page() {
        let work = || (7, "ducky-work1a".to_string());
        state(|s| s.ready.extend([(7, String::new()), work()]));
        let said = Rc::new(Cell::new(None));
        let heard = Rc::clone(&said);
        settle_extensions("ducky-work1a", move |ok| heard.set(Some(ok)));
        assert_eq!(said.get(), Some(true));
        assert!(state(|s| s.ready.contains(&(7, String::new())) && !s.ready.contains(&work())));
        // The shield button too: every profile gets the list from its next page.
        assert_eq!(set_off("none", hosts(&["news.com"])), Some(json!({"ok": true, "off": 1})));
        assert!(state(|s| s.ready.is_empty()));
        state(|s| s.off.clear());
    }

    #[test]
    fn the_person_s_extensions_end_up_as_they_want_them() {
        let want = |on: bool, fresh: bool| [Wanted { id: "bit".into(), folder: "new".into(), on, fresh }];
        let there = |on: bool| [("stranger".to_string(), true), ("bit".to_string(), on)];
        let switch = |on: bool| vec![Todo::Switch { id: "bit".into(), on }];
        let add = || vec![Todo::Add { id: "bit".into(), folder: "new".into() }];
        assert_eq!(todo(&there(true), &want(true, false)), []);
        assert_eq!(todo(&there(false), &want(false, false)), []);
        assert_eq!(todo(&there(false), &want(true, false)), switch(true));
        assert_eq!(todo(&there(true), &want(false, false)), switch(false));
        assert_eq!(todo(&there(true), &want(true, true)), add(), "a new version, over the old one");
        assert_eq!(todo(&there(false), &want(true, true)), add());
        assert_eq!(todo(&there(true), &want(false, true)), switch(false), "off now, the new version when it is on again");
        assert_eq!(todo(&there(false), &want(false, true)), []);
        for fresh in [false, true] {
            assert_eq!(todo(&[], &want(true, fresh)), add(), "missing");
            assert_eq!(todo(&[], &want(false, fresh)), [], "missing and off");
        }
        assert_eq!(todo(&there(true), &[]), [], "strangers are not the person's");
    }

    #[test]
    fn a_round_ends_once_with_what_the_browser_said() {
        let said = Rc::new(RefCell::new(Vec::new()));
        let heard = Rc::clone(&said);
        let round = Round::new(move |added, refused| heard.borrow_mut().push((added, refused)));
        let (one, never) = (Rc::clone(&round), Rc::clone(&round));
        round.refused.borrow_mut().push(("b".into(), "no".into()));
        drop(round);
        one.has("a");
        drop(one);
        assert!(said.borrow().is_empty());
        drop(never);
        assert_eq!(*said.borrow(), [(vec!["a".to_string()], vec![("b".to_string(), "no".to_string())])]);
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
